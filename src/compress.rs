use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::messages::UiMessage;
use crate::probe::{ffprobe_container_ok, ffprobe_duration, ffprobe_video_info, VideoInfo};
use crate::utils::{
    compressed_companion_path, oth_companion_path, qtfail_companion_path, sanitize_cli_path,
    unique_destination, verify_same_file,
};

pub enum EncoderConfig {
    Vaapi {
        device: String,
        target_bitrate: f64,
        max_bitrate: f64,
        mp4_faststart: bool,
        size_keep_ratio: f64,
    },
    SvtAv1 {
        preset: u32,
        crf: u32,
        cpu_limit: Option<u32>,
        mp4_faststart: bool,
        size_keep_ratio: f64,
    },
}

impl EncoderConfig {
    pub fn from_request(req: &crate::messages::ActionRequest) -> Self {
        let ratio = req.size_keep_ratio.clamp(0.0, 0.99);
        match req.encoder {
            crate::messages::EncoderType::Vaapi => EncoderConfig::Vaapi {
                device: req.device.clone(),
                target_bitrate: req.vaapi_target_bitrate,
                max_bitrate: req.vaapi_max_bitrate,
                mp4_faststart: req.mp4_faststart,
                size_keep_ratio: ratio,
            },
            crate::messages::EncoderType::SvtAv1 => EncoderConfig::SvtAv1 {
                preset: req.svt_preset,
                crf: req.svt_crf,
                cpu_limit: req.cpu_limit,
                mp4_faststart: req.mp4_faststart,
                size_keep_ratio: ratio,
            },
        }
    }
}

pub fn should_compress_codec(codec: Option<&str>, codec_mode: &str) -> (bool, String) {
    let Some(codec) = codec else {
        return (false, "unknown codec".into());
    };
    match codec_mode {
        "hevc_only" => {
            if codec == "hevc" || codec == "h265" {
                return (true, String::new());
            }
            if codec == "av1" {
                return (false, "already av1".into());
            }
            (false, format!("skip codec={}", codec))
        }
        "non_av1" => {
            if codec == "av1" {
                return (false, "already av1".into());
            }
            (true, String::new())
        }
        _ => (false, format!("unknown codec mode={}", codec_mode)),
    }
}

fn build_compress_cmd(
    file_path: &Path,
    device: &str,
    target_bitrate: f64,
    max_bitrate: f64,
    info: &VideoInfo,
    output_path: &Path,
    mp4_faststart: bool,
) -> Vec<String> {
    let fmt_filter = if info.is_10bit() {
        "format=p010,hwupload"
    } else {
        "format=nv12,hwupload"
    };

    let mut cmd = vec![
        crate::utils::ffmpeg_bin().to_string(),
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-nostats".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-progress".to_string(),
        "pipe:1".to_string(),
        "-vaapi_device".to_string(),
        device.to_string(),
        "-i".to_string(),
        file_path.to_string_lossy().to_string(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "0:a?".to_string(),
        "-map".to_string(),
        "0:s?".to_string(),
        "-vf".to_string(),
        fmt_filter.to_string(),
        "-c:v".to_string(),
        "av1_vaapi".to_string(),
        "-rc_mode".to_string(),
        "VBR".to_string(),
        "-b:v".to_string(),
        format!("{}M", target_bitrate),
        "-maxrate".to_string(),
        format!("{}M", max_bitrate),
        "-g".to_string(),
        "240".to_string(),
        "-quality".to_string(),
        "1".to_string(),
        "-c:a".to_string(),
        "copy".to_string(),
        "-c:s".to_string(),
        "copy".to_string(),
        "-map_metadata".to_string(),
        "0".to_string(),
        "-map_chapters".to_string(),
        "0".to_string(),
        "-movflags".to_string(),
        if mp4_faststart {
            "+faststart+use_metadata_tags".to_string()
        } else {
            "use_metadata_tags".to_string()
        },
    ];

    for (flag, value) in [
        ("color_primaries", &info.color_primaries),
        ("color_trc", &info.color_transfer),
        ("colorspace", &info.color_space),
        ("color_range", &info.color_range),
    ] {
        if let Some(v) = value {
            let lowered = v.to_lowercase();
            if lowered != "unknown" && lowered != "unspecified" && lowered != "reserved" {
                cmd.push(format!("-{}", flag));
                cmd.push(v.clone());
            }
        }
    }

    cmd.push(sanitize_cli_path(output_path).to_string_lossy().to_string());
    cmd
}

#[allow(clippy::too_many_arguments)]
fn build_compress_cmd_svt_av1(
    file_path: &Path,
    info: &VideoInfo,
    output_path: &Path,
    preset: u32,
    crf: u32,
    mp4_faststart: bool,
) -> Vec<String> {
    let (vfilter, pix_fmt) = if info.is_10bit() {
        ("format=yuv420p10le", "yuv420p10le")
    } else {
        ("format=yuv420p", "yuv420p")
    };

    let mut cmd = vec![
        crate::utils::ffmpeg_bin().to_string(),
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-nostats".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-progress".to_string(),
        "pipe:1".to_string(),
        "-i".to_string(),
        file_path.to_string_lossy().to_string(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "0:a?".to_string(),
        "-map".to_string(),
        "0:s?".to_string(),
        "-vf".to_string(),
        vfilter.to_string(),
        "-c:v".to_string(),
        "libsvtav1".to_string(),
        "-preset".to_string(),
        preset.to_string(),
        "-crf".to_string(),
        crf.to_string(),
        "-g".to_string(),
        "240".to_string(),
        "-pix_fmt".to_string(),
        pix_fmt.to_string(),
    ];

    cmd.extend_from_slice(&[
        "-c:a".to_string(),
        "copy".to_string(),
        "-c:s".to_string(),
        "copy".to_string(),
        "-map_metadata".to_string(),
        "0".to_string(),
        "-map_chapters".to_string(),
        "0".to_string(),
        "-movflags".to_string(),
        if mp4_faststart {
            "+faststart+use_metadata_tags".to_string()
        } else {
            "use_metadata_tags".to_string()
        },
    ]);

    for (flag, value) in [
        ("color_primaries", &info.color_primaries),
        ("color_trc", &info.color_transfer),
        ("colorspace", &info.color_space),
        ("color_range", &info.color_range),
    ] {
        if let Some(v) = value {
            let lowered = v.to_lowercase();
            if lowered != "unknown" && lowered != "unspecified" && lowered != "reserved" {
                cmd.push(format!("-{}", flag));
                cmd.push(v.clone());
            }
        }
    }

    cmd.push(sanitize_cli_path(output_path).to_string_lossy().to_string());
    cmd
}

fn verify_duration(src_duration: Option<f64>, dst: &Path) -> (bool, Option<f64>) {
    let Some(src_dur) = src_duration else {
        return (true, None);
    };
    if src_dur <= 0.0 {
        return (true, None);
    }

    let Some(dst_dur) = ffprobe_duration(dst) else {
        return (false, None);
    };
    if dst_dur <= 0.0 {
        return (false, None);
    }

    let drift = (src_dur - dst_dur).abs();
    let allowed = 2.0f64.max(src_dur * 0.02);
    (drift <= allowed, Some(dst_dur))
}

fn ffmpeg_total_us(duration: Option<f64>) -> u64 {
    if let Some(d) = duration {
        if d > 0.0 {
            return (d * 1_000_000.0) as u64;
        }
    }
    0
}

/// Run `qt-faststart <src> <tmp>` and return (exit_ok, last stderr lines).
///
/// qt-faststart is a one-shot remux tool (no progress pipe), so we simply
/// wait for completion and capture stderr. The last 50 lines are kept to
/// surface a useful failure message in the UI log.
fn run_qt_faststart(src: &Path, tmp: &Path) -> (bool, Vec<String>) {
    let output = Command::new(crate::utils::qt_faststart_bin())
        .arg(crate::utils::sanitize_cli_path(src))
        .arg(crate::utils::sanitize_cli_path(tmp))
        .output();

    match output {
        Ok(o) => {
            let mut lines = Vec::new();
            for line in String::from_utf8_lossy(&o.stderr).lines() {
                let t = line.trim();
                if !t.is_empty() {
                    lines.push(t.to_string());
                }
            }
            if lines.len() > 50 {
                lines.drain(0..lines.len() - 50);
            }
            (o.status.success(), lines)
        }
        Err(_) => (false, Vec::new()),
    }
}

fn restore_timestamps(path: &Path, atime_ns: i64, mtime_ns: i64) {
    let atime = filetime::FileTime::from_unix_time(
        atime_ns / 1_000_000_000,
        (atime_ns % 1_000_000_000) as u32,
    );
    let mtime = filetime::FileTime::from_unix_time(
        mtime_ns / 1_000_000_000,
        (mtime_ns % 1_000_000_000) as u32,
    );
    filetime::set_file_times(path, atime, mtime).ok();
}

#[allow(clippy::too_many_arguments)]
pub fn compress_mp4(
    file_path: &Path,
    encoder: &EncoderConfig,
    dry_run: bool,
    output_dir: &Path,
    keep_original: bool,
    file_index: u32,
    file_total: u32,
    tx: &std::sync::mpsc::Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<bool, crate::error::FlowError> {
    if dry_run {
        let final_path = if keep_original {
            compressed_companion_path(file_path, output_dir)
        } else if output_dir != file_path.parent().unwrap_or(Path::new(".")) {
            crate::utils::unique_destination(output_dir, file_path, false)
        } else {
            file_path.to_path_buf()
        };
        let _ = tx.send(UiMessage::Log(format!(
            "would compress: {} -> {}",
            file_path.display(),
            final_path.display()
        )));
        return Ok(true);
    }

    let original_stat = match fs::metadata(file_path) {
        Ok(m) => m,
        Err(e) => {
            let _ = tx.send(UiMessage::Log(format!(
                "failed: {} ({})",
                file_path.display(),
                e
            )));
            return Ok(false);
        }
    };
    let original_size = original_stat.len();

    use std::os::unix::fs::MetadataExt;
    let original_dev = original_stat.dev();
    let original_ino = original_stat.ino();
    let atime_ns = original_stat.atime_nsec();
    let mtime_ns = original_stat.mtime_nsec();

    let info = ffprobe_video_info(file_path);

    if !info.probed_ok {
        let _ = tx.send(UiMessage::Log(format!(
            "skipped: {} (ffprobe failed, cannot determine video info)",
            file_path.display()
        )));
        return Ok(false);
    }

    // Verify file was not replaced between ffprobe and ffmpeg start
    if let Ok(current_stat) = fs::metadata(file_path) {
        if current_stat.dev() != original_dev
            || current_stat.ino() != original_ino
            || current_stat.len() != original_size
        {
            let _ = tx.send(UiMessage::Log(format!(
                "skipped: {} (file changed during processing)",
                file_path.display()
            )));
            return Ok(false);
        }
    } else {
        let _ = tx.send(UiMessage::Log(format!(
            "skipped: {} (file disappeared)",
            file_path.display()
        )));
        return Ok(false);
    }

    fs::create_dir_all(output_dir)
        .map_err(|e| crate::error::FlowError::Other(format!("mkdir failed: {}", e)))?;

    // Create temp file
    let suffix = file_path.extension().unwrap_or_default().to_string_lossy();
    let prefix = format!(
        "{}_temp_",
        file_path.file_stem().unwrap_or_default().to_string_lossy()
    );

    let temp_suffix = format!(".{}", suffix);
    let temp_path = {
        let mut builder = tempfile::Builder::new();
        builder.prefix(&prefix).suffix(&temp_suffix);
        builder
            .tempfile_in(output_dir)
            .map_err(|e| crate::error::FlowError::Other(format!("tempfile failed: {}", e)))?
            .into_temp_path()
    };

    let mp4_faststart = match encoder {
        EncoderConfig::Vaapi { mp4_faststart, .. } => *mp4_faststart,
        EncoderConfig::SvtAv1 { mp4_faststart, .. } => *mp4_faststart,
    };
    let size_keep_ratio = match encoder {
        EncoderConfig::Vaapi {
            size_keep_ratio, ..
        } => *size_keep_ratio,
        EncoderConfig::SvtAv1 {
            size_keep_ratio, ..
        } => *size_keep_ratio,
    };

    let cmd = match encoder {
        EncoderConfig::Vaapi {
            device,
            target_bitrate,
            max_bitrate,
            mp4_faststart,
            size_keep_ratio: _,
        } => build_compress_cmd(
            file_path,
            device,
            *target_bitrate,
            *max_bitrate,
            &info,
            &temp_path,
            *mp4_faststart,
        ),
        EncoderConfig::SvtAv1 {
            preset,
            crf,
            cpu_limit: _,
            mp4_faststart,
            size_keep_ratio: _,
        } => build_compress_cmd_svt_av1(
            file_path,
            &info,
            &temp_path,
            *preset,
            *crf,
            *mp4_faststart,
        ),
    };
    let total_us = ffmpeg_total_us(info.duration);

    // CPU affinity via taskset (Linux only). When cpu_limit is None,
    // ffmpeg is launched directly, preserving existing behavior.
    let cpu_limit = match encoder {
        EncoderConfig::SvtAv1 { cpu_limit, .. } => *cpu_limit,
        EncoderConfig::Vaapi { .. } => None,
    };

    let _ = match cpu_limit {
        Some(n) => tx.send(UiMessage::Log(format!("CPU limit: {} logical CPUs", n))),
        None => tx.send(UiMessage::Log("CPU limit: unlimited".to_string())),
    };

    if total_us > 0 {
        let _ = tx.send(UiMessage::FileProgress {
            file_idx: file_index,
            file_total,
            ts_us: 0,
            total_us,
            filename: file_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
        });
    }

    let mut child = if let Some(limit) = cpu_limit {
        // Validate that taskset is available before launching. If the user
        // explicitly requested a CPU limit and taskset is missing, fail loudly
        // rather than silently running unrestricted.
        if Command::new("taskset")
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return Err(crate::error::FlowError::Other(
                "CPU limit requested, but taskset is not available".to_string(),
            ));
        }

        Command::new("taskset")
            .arg("-c")
            .arg(format!("0-{}", limit - 1))
            .arg(&cmd[0])
            .args(&cmd[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                crate::error::FlowError::Other(format!("ffmpeg spawn failed: {}", e))
            })?
    } else {
        Command::new(&cmd[0])
            .args(&cmd[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                crate::error::FlowError::Other(format!("ffmpeg spawn failed: {}", e))
            })?
    };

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

    let mut last_progress_ts: u64 = 0;
    let reader = BufReader::new(stdout);

    for line in reader.lines() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&temp_path);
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
                        filename: file_path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string(),
                    });
                }
            }
        } else if trimmed == "progress=end" && total_us > 0 {
            let _ = tx.send(UiMessage::FileProgress {
                file_idx: file_index,
                file_total,
                ts_us: total_us,
                total_us,
                filename: file_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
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
            filename: file_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
        });
    }

    if status.success() && temp_path.exists() {
        let temp_size = fs::metadata(&temp_path).map(|m| m.len()).unwrap_or(0);

        if temp_size == 0 {
            let _ = fs::remove_file(&temp_path);
            let _ = tx.send(UiMessage::Log(format!(
                "failed: {} (zero-size output)",
                file_path.display()
            )));
            return Ok(false);
        }

        let (ok, dst_dur) = verify_duration(info.duration, &temp_path);
        if !ok {
            let _ = fs::remove_file(&temp_path);
            let _ = tx.send(UiMessage::Log(format!(
                "failed: {} (duration mismatch: src={:.3}s out={:?})",
                file_path.display(),
                info.duration.unwrap_or(0.0),
                dst_dur
            )));
            return Ok(false);
        }

        if temp_size >= (original_size as f64 * size_keep_ratio) as u64 {
            let _ = fs::remove_file(&temp_path);

            let _ = tx.send(UiMessage::Log(format!(
                "output not smaller: {}B >= {}B * {:.2}, keeping original",
                temp_size, original_size, size_keep_ratio
            )));

            if !verify_same_file(file_path, original_dev, original_ino) {
                let _ = tx.send(UiMessage::Log(format!(
                    "failed: {} (file replaced during compression)",
                    file_path.display()
                )));
                return Ok(false);
            }

            // --------------------------------------------------------
            // "not smaller" handling. Two modes:
            //
            // 1) mp4_faststart == false  ->  plain copy/move of the
            //    original, exactly like pre-faststart Flow.
            // 2) mp4_faststart == true   ->  lossless qt-faststart
            //    remux so the final output is still a faststart MP4.
            //    If qt-faststart fails, fall back to a plain copy
            //    tagged with `_qtfail` so the non-faststart file is
            //    distinguishable from real outputs.
            //
            // For keep_original == false (including the in-place case,
            // i.e. output_dir == source dir), the original is deleted
            // once a companion/_qtfail file has been produced.
            // --------------------------------------------------------

            let src_parent = file_path.parent().unwrap_or(Path::new("."));
            let in_place = output_dir == src_parent;

            // ----- mp4_faststart == false: legacy behavior -----
            if !mp4_faststart {
                let final_path = if keep_original {
                    oth_companion_path(file_path, output_dir)
                } else if !in_place {
                    unique_destination(output_dir, file_path, false)
                } else {
                    file_path.to_path_buf()
                };

                if keep_original {
                    if final_path.exists() {
                        let _ = tx.send(UiMessage::Log(format!(
                            "skipped: {} (companion exists: {})",
                            file_path.display(),
                            final_path.file_name().unwrap_or_default().to_string_lossy()
                        )));
                        return Ok(false);
                    }
                    fs::copy(file_path, &final_path).map_err(|e| {
                        crate::error::FlowError::Other(format!("copy failed: {}", e))
                    })?;
                } else if !in_place {
                    crate::utils::rename_no_overwrite(file_path, &final_path).map_err(|e| {
                        crate::error::FlowError::Other(format!("rename failed: {}", e))
                    })?;
                }

                restore_timestamps(&final_path, atime_ns, mtime_ns);

                let _ = tx.send(UiMessage::Log(format!(
                    "kept original: {} -> {} ({}B)",
                    file_path.display(),
                    final_path.display(),
                    original_size
                )));
                return Ok(true);
            }

            // ----- mp4_faststart == true: lossless qt-faststart remux -----
            //
            // `success_dst` is where the faststart remux lands on success.
            // `fail_dst`    is where a plain copy lands on qt-faststart failure.
            //
            //   keep_original == true                   -> _oth / _qtfail companion
            //   keep_original == false, !in_place       -> unique destination (renamed away from source)
            //   keep_original == false, in_place        -> _oth / _qtfail companion next to source,
            //                                             then delete the original `xxx.mp4`
            let success_dst = if keep_original {
                oth_companion_path(file_path, output_dir)
            } else if !in_place {
                unique_destination(output_dir, file_path, false)
            } else {
                oth_companion_path(file_path, output_dir)
            };
            let fail_dst = if keep_original {
                qtfail_companion_path(file_path, output_dir)
            } else if !in_place {
                let stem = file_path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                let ext = file_path
                    .extension()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                let cand =
                    output_dir.join(format!("{}{}.{}", stem, crate::utils::QTF_FAIL_TAG, ext));
                if cand.exists() {
                    unique_destination(output_dir, file_path, false)
                } else {
                    cand
                }
            } else {
                qtfail_companion_path(file_path, output_dir)
            };

            if success_dst.exists() {
                let _ = tx.send(UiMessage::Log(format!(
                    "skipped: {} (companion exists: {})",
                    file_path.display(),
                    success_dst
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                )));
                return Ok(false);
            }

            // Create qt-faststart temp output in output_dir.
            let qt_prefix = format!(
                "{}_qt_",
                file_path.file_stem().unwrap_or_default().to_string_lossy()
            );
            let qt_tmp = {
                let mut builder = tempfile::Builder::new();
                builder.prefix(&qt_prefix).suffix(".mp4");
                builder
                    .tempfile_in(output_dir)
                    .map_err(|e| crate::error::FlowError::Other(format!("tempfile failed: {}", e)))?
                    .into_temp_path()
            };

            let (qt_ok, qt_stderr) = run_qt_faststart(file_path, &qt_tmp);

            let qt_valid = qt_ok
                && qt_tmp.exists()
                && fs::metadata(&qt_tmp).map(|m| m.len() > 0).unwrap_or(false)
                && ffprobe_container_ok(&qt_tmp);

            if qt_valid {
                qt_tmp.persist(&success_dst).map_err(|e| {
                    crate::error::FlowError::Other(format!("persist failed: {}", e))
                })?;
                restore_timestamps(&success_dst, atime_ns, mtime_ns);

                // For keep_original == false, remove the original once
                // the faststart companion/destination is in place.
                if !keep_original
                    && file_path.exists()
                    && verify_same_file(file_path, original_dev, original_ino)
                {
                    fs::remove_file(file_path).ok();
                }

                let _ = tx.send(UiMessage::Log(format!(
                    "faststart: {} -> {} ({}B, lossless remux)",
                    file_path.display(),
                    success_dst.display(),
                    original_size
                )));
                return Ok(true);
            }

            // ----- qt-faststart failed: fall back to plain copy/move -----
            let _ = fs::remove_file(&qt_tmp);

            let _ = tx.send(UiMessage::Log(format!(
                "qtfail: {} (qt-faststart remux failed, falling back to plain copy)",
                file_path.display()
            )));
            for line in qt_stderr.iter().take(10) {
                let _ = tx.send(UiMessage::Log(line.clone()));
            }

            if fail_dst.exists() {
                let _ = tx.send(UiMessage::Log(format!(
                    "skipped: {} (qtfail companion exists: {})",
                    file_path.display(),
                    fail_dst.file_name().unwrap_or_default().to_string_lossy()
                )));
                return Ok(false);
            }

            if keep_original {
                fs::copy(file_path, &fail_dst)
                    .map_err(|e| crate::error::FlowError::Other(format!("copy failed: {}", e)))?;
            } else {
                crate::utils::rename_no_overwrite(file_path, &fail_dst)
                    .map_err(|e| crate::error::FlowError::Other(format!("rename failed: {}", e)))?;
            }

            restore_timestamps(&fail_dst, atime_ns, mtime_ns);

            let _ = tx.send(UiMessage::Log(format!(
                "qtfail: {} -> {} ({}B, non-faststart)",
                file_path.display(),
                fail_dst.display(),
                original_size
            )));
            return Ok(true);
        }

        // Compression succeeded and file is smaller
        if keep_original {
            let final_path = compressed_companion_path(file_path, output_dir);
            if final_path.exists() {
                let _ = fs::remove_file(&temp_path);
                let _ = tx.send(UiMessage::Log(format!(
                    "skipped: {} (companion exists: {})",
                    file_path.display(),
                    final_path.file_name().unwrap_or_default().to_string_lossy()
                )));
                return Ok(false);
            }
            temp_path
                .persist(&final_path)
                .map_err(|e| crate::error::FlowError::Other(format!("persist failed: {}", e)))?;
            restore_timestamps(&final_path, atime_ns, mtime_ns);

            let _ = tx.send(UiMessage::Log(format!(
                "compressed: {} -> {} ({}B -> {}B)",
                file_path.display(),
                final_path.display(),
                original_size,
                temp_size
            )));
        } else if output_dir != file_path.parent().unwrap_or(Path::new(".")) {
            let final_path = crate::utils::unique_destination(output_dir, file_path, false);
            temp_path
                .persist(&final_path)
                .map_err(|e| crate::error::FlowError::Other(format!("persist failed: {}", e)))?;
            restore_timestamps(&final_path, atime_ns, mtime_ns);

            if file_path.exists() && verify_same_file(file_path, original_dev, original_ino) {
                fs::remove_file(file_path).ok();
            }

            let _ = tx.send(UiMessage::Log(format!(
                "compressed: {} -> {} ({}B -> {}B)",
                file_path.display(),
                final_path.display(),
                original_size,
                temp_size
            )));
        } else {
            let final_path = file_path;

            if !verify_same_file(file_path, original_dev, original_ino) {
                let _ = fs::remove_file(&temp_path);
                let _ = tx.send(UiMessage::Log(format!(
                    "failed: {} (file replaced during compression)",
                    file_path.display()
                )));
                return Ok(false);
            }

            temp_path
                .persist(final_path)
                .map_err(|e| crate::error::FlowError::Other(format!("persist failed: {}", e)))?;
            restore_timestamps(final_path, atime_ns, mtime_ns);

            let _ = tx.send(UiMessage::Log(format!(
                "compressed: {} ({}B -> {}B)",
                file_path.display(),
                original_size,
                temp_size
            )));
        }

        return Ok(true);
    }

    let _ = fs::remove_file(&temp_path);

    if let Ok(lines) = stderr_lines.lock() {
        if lines.is_empty() {
            let _ = tx.send(UiMessage::Log(format!(
                "failed: {} (exit code: {})",
                file_path.display(),
                status.code().map_or("N/A".into(), |c| c.to_string())
            )));
        } else {
            let _ = tx.send(UiMessage::Log(format!("failed: {}", file_path.display())));
            for line in lines.iter() {
                let _ = tx.send(UiMessage::Log(line.clone()));
            }
        }
    } else {
        let _ = tx.send(UiMessage::Log(format!("failed: {}", file_path.display())));
    }

    Ok(false)
}
