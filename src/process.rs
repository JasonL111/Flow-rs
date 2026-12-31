//! Supervise workers independently of whether they produce a progress line.
use crate::error::FlowError;
use rustix::{
    fs::{fcntl_getfl, fcntl_setfl, OFlags},
    process::{self, Pid, Resource, Rlimit, Signal},
};
use std::{
    io::{self, Read},
    os::{fd::AsFd, unix::process::CommandExt},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub fn check_cancel(cancel: &AtomicBool) -> Result<(), FlowError> {
    if cancel.load(Ordering::Relaxed) {
        Err(FlowError::Cancelled)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum Profile {
    Probe,
    Remux,
    Hash,
}

#[derive(Clone, Copy)]
struct Limits {
    timeout: Duration,
    idle: Duration,
    max_stdout: usize,
    memory_gib: u64,
}

pub fn run(cmd: &mut Command, cancel: &AtomicBool, profile: Profile) -> Result<Output, FlowError> {
    // Both hashing and remuxing can be silent for the entire file.
    let (secs, max_stdout, memory_gib) = match profile {
        Profile::Probe => (60, 4 * 1024 * 1024, 4),
        Profile::Remux => (3600, 256 * 1024, 16),
        Profile::Hash => (3600, 256, 4),
    };
    if !matches!(profile, Profile::Hash) {
        cmd.stdin(Stdio::null());
    }
    let timeout = Duration::from_secs(secs);
    supervise(
        cmd,
        cancel,
        Limits {
            timeout,
            idle: timeout,
            max_stdout,
            memory_gib,
        },
        None,
    )
}

pub fn run_ffmpeg(
    cmd: &mut Command,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&str),
) -> Result<Output, FlowError> {
    cmd.stdin(Stdio::null());
    supervise(
        cmd,
        cancel,
        Limits {
            timeout: Duration::from_secs(24 * 3600),
            idle: Duration::from_secs(300),
            max_stdout: 64 * 1024 * 1024,
            memory_gib: 32,
        },
        Some(&mut progress),
    )
}

fn nonblocking(pipe: &impl AsFd) -> Result<(), FlowError> {
    fcntl_setfl(pipe, fcntl_getfl(pipe)? | OFlags::NONBLOCK)?;
    Ok(())
}

// Read one chunk per pipe per iteration. A busy pipe must not starve the
// other pipe, cancellation or the deadline. EOF is distinct from EAGAIN.
fn read_pipe(
    pipe: &mut impl Read,
    bytes: &mut Vec<u8>,
    remaining: &mut usize,
) -> Result<Option<usize>, FlowError> {
    let mut buf = [0; 16384];
    match pipe.read(&mut buf) {
        Ok(n) => {
            *remaining = remaining
                .checked_sub(n)
                .ok_or_else(|| FlowError::Other("child output limit exceeded".into()))?;
            bytes.extend_from_slice(&buf[..n]);
            Ok(Some(n))
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

fn set_limits(child: &Child, limits: Limits) -> Result<(), FlowError> {
    let pid = Pid::from_child(child);
    // CPU time is summed across threads. An encode using all available
    // CPUs must not lose most of its wall-clock budget.
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
    let cpu_seconds = limits.timeout.as_secs().max(60).saturating_mul(cpus);
    for (resource, cap) in [
        (Resource::Core, 0),
        (Resource::As, limits.memory_gib << 30),
        (Resource::Cpu, cpu_seconds),
        (Resource::Fsize, 1 << 40),
    ] {
        // Do not raise a tighter limit inherited from the service account.
        let inherited = process::getrlimit(resource);
        let limit = Rlimit {
            current: Some(cap.min(inherited.current.unwrap_or(cap))),
            maximum: Some(cap.min(inherited.maximum.unwrap_or(cap))),
        };
        match process::prlimit(Some(pid), resource, limit) {
            Ok(_) => (),
            Err(rustix::io::Errno::SRCH) => break, // a short-lived command already exited
            Err(e) => {
                return Err(FlowError::Other(format!(
                    "child resource limits failed: {e}"
                )))
            }
        }
    }
    Ok(())
}

fn supervise(
    cmd: &mut Command,
    cancel: &AtomicBool,
    limits: Limits,
    mut progress: Option<&mut dyn FnMut(&str)>,
) -> Result<Output, FlowError> {
    check_cancel(cancel)?;
    // Irreversible for this worker thread and inherited across exec. In
    // particular, media utilities cannot gain privileges via set-ID bits.
    rustix::thread::set_no_new_privs(true)?;
    let label = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .env_clear()
        .env("PATH", "/usr/bin:/usr/local/bin")
        .env("LC_ALL", "C")
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| FlowError::Other(format!("start {label}: {e}")))?;
    let started = Instant::now();
    let result = (|| {
        set_limits(&child, limits)?;
        let mut out = child.stdout.take().expect("piped stdout");
        let mut err = child.stderr.take().expect("piped stderr");
        nonblocking(&out)?;
        nonblocking(&err)?;
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let (mut out_left, mut err_left) = (limits.max_stdout, 256 * 1024);
        let mut last = started;
        loop {
            check_cancel(cancel)?;
            if started.elapsed() >= limits.timeout || last.elapsed() >= limits.idle {
                return Err(FlowError::Other(format!("{label} timed out")));
            }
            let a = read_pipe(&mut out, &mut stdout, &mut out_left)?;
            let b = read_pipe(&mut err, &mut stderr, &mut err_left)?;
            if let Some(cb) = progress.as_mut() {
                if let Some(n) = stdout.iter().rposition(|&c| c == b'\n') {
                    for line in String::from_utf8_lossy(&stdout[..=n]).lines() {
                        cb(line);
                    }
                    stdout.drain(..=n);
                }
                if stdout.len() > 16 * 1024 {
                    return Err(FlowError::Other("ffmpeg progress line too long".into()));
                }
            }
            if a == Some(0) && b == Some(0) {
                if let Some(status) = child.try_wait()? {
                    return Ok(Output {
                        status,
                        stdout,
                        stderr,
                    });
                }
            }
            if a.unwrap_or(0) + b.unwrap_or(0) > 0 {
                last = Instant::now();
            } else {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    })();
    if result.is_err() {
        // The group leader hasn't been reaped, so its PID cannot be reused.
        let _ = process::kill_process_group(Pid::from_child(&child), Signal::KILL);
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_cannot_gain_privileges_and_inherits_only_expected_environment() {
        let output = run(
            Command::new("/usr/bin/env").env("FLOW_TEST_TOKEN", "private"),
            &AtomicBool::new(false),
            Profile::Probe,
        )
        .unwrap();
        assert!(output.status.success());
        assert!(rustix::thread::no_new_privs().unwrap());
        let vars = String::from_utf8(output.stdout).unwrap();
        assert_eq!(vars.lines().count(), 2);
        assert!(vars.contains("PATH=/usr/bin:/usr/local/bin") && vars.contains("LC_ALL=C"));
    }

    #[test]
    fn silent_child_times_out_without_a_line() {
        let mut cmd = Command::new("/usr/bin/sleep");
        cmd.arg("30");
        let before = Instant::now();
        let limits = Limits {
            timeout: Duration::from_secs(10),
            idle: Duration::from_millis(100),
            max_stdout: 10,
            memory_gib: 1,
        };
        let err = supervise(&mut cmd, &AtomicBool::new(false), limits, None).unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(before.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn cancel_silent_worker_and_bound_output() {
        let cancel = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            assert!(matches!(
                run_ffmpeg(Command::new("/usr/bin/sleep").arg("30"), &cancel, |_| {}),
                Err(FlowError::Cancelled)
            ));
        });
        let err = run(
            Command::new("/usr/bin/printf").arg("x".repeat(300)),
            &AtomicBool::new(false),
            Profile::Hash,
        )
        .unwrap_err();
        assert!(err.to_string().contains("limit exceeded"));
    }
}
