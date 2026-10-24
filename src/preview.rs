use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::messages::UiMessage;
use crate::probe::{ffprobe_bit_rate, ffprobe_video_info};
use crate::utils::{self, sorted_dirs, TINY_TAG};

/// Floor for the VBR target bitrate (bits/s), mirroring the reference script.
const MIN_TARGET_BITRATE: u64 = 300_000;
/// Target bitrate = source bitrate / TARGET_DIVISOR.
const TARGET_DIVISOR: u64 = 20;
/// Max bitrate = source bitrate / MAX_DIVISOR.
const MAX_DIVISOR: u64 = 6;

/// Scan `source_dir` recursively for MP4 files and generate a tiny 1080p
/// HEVC preview (`{stem}_tiny.mp4`) for each of them into `output_dir`.
pub fn preview_all(
    source_dir: &Path,
    output_dir: &Path,
    device: &str,
    dry_run: bool,
    tx: &std::sync::mpsc::Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<u32, crate::error::FlowError> {
    if !source_dir.exists() {
        let _ = tx.send(UiMessage::Log(format!(
            "missing folder: {}",
            source_dir.display()
        )));
        return Ok(0);
    }

    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(source_dir).sort_by_file_name() {
        let Ok(entry) = entry else {
            continue;
        };

        let path = entry.path();

        if !path.is_file() {
            continue;
        }

        let ext = path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();

        if ext != "mp4" {
            continue;
        }

        let stem = path.file_stem().unwrap_or_default().to_string_lossy();

        // Skip temporary encoding files and our own preview outputs, so an
        // output directory inside the source tree is never re-processed.
        if stem.contains("_temp_") || stem.ends_with(TINY_TAG) {
            continue;
        }

        // Skip LOW_QUALITY directory
        if path
            .components()
            .any(|c| c.as_os_str().to_string_lossy() == sorted_dirs::LOW)
        {
            continue;
        }

        files.push(path.to_path_buf());
    }

    let total = files.len() as u32;
    let mut count: u32 = 0;

    for (idx, file_path) in files.iter().enumerate() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::error::FlowError::Cancelled);
        }

        match preview_file(
            file_path,
            output_dir,
            device,
            dry_run,
            idx as u32 + 1,
            total,
            tx,
            cancel,
        ) {
            Ok(true) => {
                count += 1;
            }
            Ok(false) => {}
            Err(crate::error::FlowError::Cancelled) => {
                return Err(crate::error::FlowError::Cancelled);
            }
            Err(e) => {
                let _ = tx.send(UiMessage::Log(format!(
                    "preview error: {} ({})",
                    file_path.display(),
                    e
                )));
            }
        }

        let _ = tx.send(UiMessage::Progress {
            current: idx as u32 + 1,
            total,
            detail: file_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
        });
    }

    Ok(count)
}

fn build_preview_cmd(
    file_path: &Path,
    device: &str,
    out_w: u32,
    out_h: u32,
    target_bitrate: u64,
    max_bitrate: u64,
    output_path: &Path,
) -> Vec<String> {
    vec![
        utils::ffmpeg_bin().to_string(),
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-nostats".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-progress".to_string(),
        "pipe:1".to_string(),
        // Full hardware pipeline: VAAPI decode + scale + HEVC encode.
        "-init_hw_device".to_string(),
        format!("vaapi=va:{}", device),
        "-filter_hw_device".to_string(),
        "va".to_string(),
        "-hwaccel".to_string(),
        "vaapi".to_string(),
        "-hwaccel_device".to_string(),
        "va".to_string(),
        "-hwaccel_output_format".to_string(),
        "vaapi".to_string(),
        "-i".to_string(),
        file_path.to_string_lossy().to_string(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "0:a?".to_string(),
        "-vf".to_string(),
        format!("scale_vaapi=w={}:h={}:format=p010", out_w, out_h),
        "-c:v".to_string(),
        "hevc_vaapi".to_string(),
        "-profile:v".to_string(),
        "main10".to_string(),
        "-rc_mode".to_string(),
        "VBR".to_string(),
        "-b:v".to_string(),
        target_bitrate.to_string(),
        "-maxrate".to_string(),
        max_bitrate.to_string(),
        "-g".to_string(),
        "240".to_string(),
        "-quality".to_string(),
        "1".to_string(),
        "-c:a".to_string(),
        "copy".to_string(),
        "-map_metadata".to_string(),
        "0".to_string(),
        "-map_chapters".to_string(),
        "0".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        utils::sanitize_cli_path(output_path)
            .to_string_lossy()
            .to_string(),
    ]
}

/// Spawn ffmpeg, forward encode progress to the UI and capture the stderr
/// tail for failure logs. Returns Ok(true) iff ffmpeg exited successfully.
#[allow(clippy::too_many_arguments)]
fn run_ffmpeg(
    cmd: &[String],
    temp_path: &Path,
    total_us: u64,
    file_index: u32,
    file_total: u32,
    filename: &str,
    tx: &std::sync::mpsc::Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<bool, crate::error::FlowError> {
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| crate::error::FlowError::Other(format!("ffmpeg spawn failed: {}", e)))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| crate::error::FlowError::Other("could not capture stdout".into()))?;
    let stderr = child.stderr.take();

    // Read stderr in background, keeping only last 50 lines
    const STDERR_MAX_LINES: usize = 50;
    let stderr_lines: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let stderr_lines_clone = stderr_lines.clone();
    if let Some(stderr) = stderr {
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim().to_string();
                if !trimmed.is_empty() {
                    let mut buf = match stderr_lines_clone.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    buf.push(trimmed);
                    if buf.len() > STDERR_MAX_LINES {
                        let excess = buf.len() - STDERR_MAX_LINES;
                        buf.drain(0..excess);
                    }
                }
            }
        });
    }

    if total_us > 0 {
        let _ = tx.send(UiMessage::FileProgress {
            file_idx: file_index,
            file_total,
            ts_us: 0,
            total_us,
            filename: filename.to_string(),
        });
    }

    let mut last_progress_ts: u64 = 0;
    let reader = BufReader::new(stdout);

    for line in reader.lines() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(temp_path);
            return Err(crate::error::FlowError::Cancelled);
        }

        let line = line.unwrap_or_default();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(ts_str) = trimmed.strip_prefix("out_time_us=") {
            let ts: u64 = ts_str.parse().unwrap_or(0);
            if total_us > 0 {
                let min_interval = (total_us / 200).max(50_000);
                if ts - last_progress_ts >= min_interval {
                    last_progress_ts = ts;
                    let _ = tx.send(UiMessage::FileProgress {
                        file_idx: file_index,
                        file_total,
                        ts_us: ts,
                        total_us,
                        filename: filename.to_string(),
                    });
                }
            }
        } else if trimmed == "progress=end" && total_us > 0 {
            let _ = tx.send(UiMessage::FileProgress {
                file_idx: file_index,
                file_total,
                ts_us: total_us,
                total_us,
                filename: filename.to_string(),
            });
        }
    }

    let status = child
        .wait()
        .map_err(|e| crate::error::FlowError::Other(format!("ffmpeg wait failed: {}", e)))?;

    if total_us > 0 {
        let _ = tx.send(UiMessage::FileProgress {
            file_idx: file_index,
            file_total,
            ts_us: total_us,
            total_us,
            filename: filename.to_string(),
        });
    }

    if status.success() {
        return Ok(true);
    }

    if let Ok(lines) = stderr_lines.lock() {
        if lines.is_empty() {
            let _ = tx.send(UiMessage::Log(format!(
                "ffmpeg failed (exit code: {})",
                status.code().map_or("N/A".into(), |c| c.to_string())
            )));
        } else {
            for line in lines.iter() {
                let _ = tx.send(UiMessage::Log(line.clone()));
            }
        }
    }

    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn preview_file(
    file_path: &Path,
    output_dir: &Path,
    device: &str,
    dry_run: bool,
    file_index: u32,
    file_total: u32,
    tx: &std::sync::mpsc::Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<bool, crate::error::FlowError> {
    let output_path = utils::tiny_companion_path(file_path, output_dir);

    // Skip early if a finished preview already exists in the destination
    // directory. This runs before any ffprobe call so a re-scan over an
    // already-previewed tree is cheap, and it also makes Dry Run reflect
    // what a real run would actually do.
    if output_path.exists() {
        let _ = tx.send(UiMessage::Log(format!(
            "skipped: {} (preview exists: {})",
            file_path.display(),
            output_path.file_name().unwrap_or_default().to_string_lossy()
        )));
        return Ok(false);
    }

    let info = ffprobe_video_info(file_path);

    if !info.probed_ok {
        let _ = tx.send(UiMessage::Log(format!(
            "skipped: {} (ffprobe failed, cannot determine video info)",
            file_path.display()
        )));
        return Ok(false);
    }

    // Landscape -> 1920x1080, portrait -> 1080x1920. Square and unknown
    // dimensions are treated as landscape.
    let (out_w, out_h) = match (info.width, info.height) {
        (Some(w), Some(h)) if h > w => (1080u32, 1920u32),
        _ => (1920u32, 1080u32),
    };

    let Some(bitrate) = ffprobe_bit_rate(file_path) else {
        let _ = tx.send(UiMessage::Log(format!(
            "skipped: {} (cannot read bitrate)",
            file_path.display()
        )));
        return Ok(false);
    };

    let target_bitrate = (bitrate / TARGET_DIVISOR).max(MIN_TARGET_BITRATE);
    let max_bitrate = (bitrate / MAX_DIVISOR).max(target_bitrate);

    let filename = file_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    if dry_run {
        let _ = tx.send(UiMessage::Log(format!(
            "would preview: {} -> {} ({}x{}, target {}k, max {}k)",
            file_path.display(),
            output_path.display(),
            out_w,
            out_h,
            target_bitrate / 1000,
            max_bitrate / 1000
        )));
        return Ok(true);
    }

    let (original_size, atime_ns, mtime_ns) = match fs::metadata(file_path) {
        Ok(m) => {
            use std::os::unix::fs::MetadataExt;
            (m.len(), m.atime_nsec(), m.mtime_nsec())
        }
        Err(e) => {
            let _ = tx.send(UiMessage::Log(format!(
                "failed: {} ({})",
                file_path.display(),
                e
            )));
            return Ok(false);
        }
    };

    fs::create_dir_all(output_dir)
        .map_err(|e| crate::error::FlowError::Other(format!("mkdir failed: {}", e)))?;

    // Create temp file
    let prefix = format!(
        "{}_temp_",
        file_path.file_stem().unwrap_or_default().to_string_lossy()
    );
    let temp_path = {
        let mut builder = tempfile::Builder::new();
        builder.prefix(&prefix).suffix(".mp4");
        builder
            .tempfile_in(output_dir)
            .map_err(|e| crate::error::FlowError::Other(format!("tempfile failed: {}", e)))?
            .into_temp_path()
    };

    let cmd = build_preview_cmd(
        file_path,
        device,
        out_w,
        out_h,
        target_bitrate,
        max_bitrate,
        &temp_path,
    );
    let total_us = utils::ffmpeg_total_us(info.duration);

    let _ = tx.send(UiMessage::Log(format!(
        "previewing: {} ({}x{}, src {} kbps, target {}k, max {}k)",
        file_path.display(),
        out_w,
        out_h,
        bitrate / 1000,
        target_bitrate / 1000,
        max_bitrate / 1000
    )));

    let ok = run_ffmpeg(
        &cmd,
        &temp_path,
        total_us,
        file_index,
        file_total,
        &filename,
        tx,
        cancel,
    )?;

    if !ok {
        let _ = fs::remove_file(&temp_path);
        let _ = tx.send(UiMessage::Log(format!("failed: {}", file_path.display())));
        return Ok(false);
    }

    let temp_size = fs::metadata(&temp_path).map(|m| m.len()).unwrap_or(0);

    if temp_size == 0 {
        let _ = fs::remove_file(&temp_path);
        let _ = tx.send(UiMessage::Log(format!(
            "failed: {} (zero-size output)",
            file_path.display()
        )));
        return Ok(false);
    }

    let (dur_ok, dst_dur) = utils::verify_duration(info.duration, &temp_path);
    if !dur_ok {
        let _ = fs::remove_file(&temp_path);
        let _ = tx.send(UiMessage::Log(format!(
            "failed: {} (duration mismatch: src={:.3}s out={:?})",
            file_path.display(),
            info.duration.unwrap_or(0.0),
            dst_dur
        )));
        return Ok(false);
    }

    temp_path
        .persist(&output_path)
        .map_err(|e| crate::error::FlowError::Other(format!("persist failed: {}", e)))?;
    utils::restore_timestamps(&output_path, atime_ns, mtime_ns);

    let _ = tx.send(UiMessage::Log(format!(
        "previewed: {} -> {} ({}B -> {}B)",
        file_path.display(),
        output_path.display(),
        original_size,
        temp_size
    )));

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end encode test. Skipped silently unless a VAAPI device and
    /// ffmpeg are both available on the host.
    #[test]
    fn preview_all_encodes_landscape_and_portrait() {
        let device = "/dev/dri/renderD128";
        if !Path::new(device).exists() {
            return;
        }

        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&base).unwrap();
        let dir = tempfile::tempdir_in(base).unwrap();
        let src = dir.path().join("src");
        let out = dir.path().join("out");
        fs::create_dir_all(&src).unwrap();

        // Generate one landscape and one portrait clip.
        for (name, size) in [("landscape", "1280x720"), ("portrait", "720x1280")] {
            let status = Command::new(utils::ffmpeg_bin())
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=size={}:rate=30:duration=2", size),
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=2",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "fast",
                    "-b:v",
                    "8M",
                    "-c:a",
                    "aac",
                ])
                .arg(src.join(format!("{}.mp4", name)))
                .status();
            match status {
                Ok(s) if s.success() => {}
                _ => return, // ffmpeg/libx264 unavailable: skip
            }
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let n = preview_all(&src, &out, device, false, &tx, &cancel)
            .expect("preview_all failed");
        drop(tx);
        let logs: Vec<String> = rx
            .iter()
            .filter_map(|m| match m {
                UiMessage::Log(l) => Some(l),
                _ => None,
            })
            .collect();
        assert_eq!(n, 2, "logs: {:?}", logs);

        let landscape = out.join("landscape_tiny.mp4");
        let portrait = out.join("portrait_tiny.mp4");
        assert!(landscape.exists(), "logs: {:?}", logs);
        assert!(portrait.exists(), "logs: {:?}", logs);

        let li = ffprobe_video_info(&landscape);
        assert_eq!(li.width, Some(1920));
        assert_eq!(li.height, Some(1080));
        assert_eq!(li.video_codec.as_deref(), Some("hevc"));

        let pi = ffprobe_video_info(&portrait);
        assert_eq!(pi.width, Some(1080));
        assert_eq!(pi.height, Some(1920));
        assert_eq!(pi.video_codec.as_deref(), Some("hevc"));

        // Re-run must be idempotent: existing previews are skipped.
        let (tx2, _rx2) = std::sync::mpsc::channel();
        let n2 = preview_all(&src, &out, device, false, &tx2, &cancel).unwrap();
        assert_eq!(n2, 0);

        // Dry Run over an already-previewed tree must also skip (it should
        // reflect what a real run would do, not log "would preview" again).
        let (tx3, rx3) = std::sync::mpsc::channel();
        let n3 = preview_all(&src, &out, device, true, &tx3, &cancel).unwrap();
        drop(tx3);
        let dry_logs: Vec<String> = rx3
            .iter()
            .filter_map(|m| match m {
                UiMessage::Log(l) => Some(l),
                _ => None,
            })
            .collect();
        assert_eq!(n3, 0, "dry-run logs: {:?}", dry_logs);
        assert!(
            !dry_logs.iter().any(|l| l.contains("would preview")),
            "dry-run should not re-preview existing outputs: {:?}",
            dry_logs
        );
    }

    #[test]
    fn preview_all_dry_run_writes_nothing() {
        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&base).unwrap();
        let dir = tempfile::tempdir_in(base).unwrap();
        let src = dir.path().join("src");
        let out = dir.path().join("out");
        fs::create_dir_all(&src).unwrap();

        // A fake mp4 is enough: dry-run still probes, but must not create
        // the output directory or any files.
        fs::write(src.join("clip.mp4"), b"not a real video").unwrap();

        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let n = preview_all(&src, &out, "/dev/dri/renderD128", true, &tx, &cancel).unwrap();
        assert_eq!(n, 0);
        assert!(!out.exists());
    }
}
