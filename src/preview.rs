use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc::Sender, Arc};

use crate::compress::{ffmpeg_cmd, run_encoder, verify_output};
use crate::error::FlowError;
use crate::messages::UiMessage;
use crate::probe::{ffprobe_video_info, OutputKind, INPUT_OPTIONS};
use crate::process::check_cancel;
use crate::storage::{self, Source};
use crate::utils::{self, TINY_TAG};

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
    check_cancel(cancel)?;
    storage::validate_output(output_dir)?;
    let mut files = utils::iter_files(source_dir, utils::Scan::Compress, &[output_dir], cancel)?;
    files.retain(|path| {
        !path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .ends_with(TINY_TAG)
    });
    let mut planned = HashSet::new();
    for file in &files {
        check_cancel(cancel)?;
        let dest = utils::tiny_companion_path(file, output_dir);
        if !planned.insert(dest.clone()) {
            return Err(FlowError::Other(format!(
                "multiple inputs share preview path: {}",
                dest.display()
            )));
        }
    }
    crate::pipeline::run_batch(
        "preview",
        files,
        dry_run,
        tx,
        cancel,
        |path, current, total| {
            preview_file(
                path, output_dir, device, dry_run, current, total, tx, cancel,
            )
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn preview_file(
    file_path: &Path,
    output_dir: &Path,
    device: &str,
    dry_run: bool,
    file_index: u32,
    file_total: u32,
    tx: &Sender<UiMessage>,
    cancel: &AtomicBool,
) -> Result<bool, FlowError> {
    let output_path = utils::tiny_companion_path(file_path, output_dir);
    if utils::existing_output(&output_path)? {
        let _ = tx.send(UiMessage::Log(format!(
            "skipped: {} (preview exists: {})",
            file_path.display(),
            output_path.display()
        )));
        return Ok(false);
    }
    let source = Source::open(file_path)?;
    let input = source.child_path();
    let info = ffprobe_video_info(&input, cancel)?;
    let (out_w, out_h) = if info.video.height > info.video.width {
        (1080, 1920)
    } else {
        (1920, 1080)
    };
    let bitrate = info
        .bit_rate
        .ok_or_else(|| FlowError::Other("cannot read bitrate".into()))?;
    let target_bitrate = (bitrate / TARGET_DIVISOR).max(MIN_TARGET_BITRATE);
    let max_bitrate = (bitrate / MAX_DIVISOR).max(target_bitrate);
    source.check()?;
    check_cancel(cancel)?;
    let _ = tx.send(UiMessage::Log(format!(
        "{}: {} -> {} ({out_w}x{out_h}, target {}k, max {}k)",
        if dry_run {
            "would preview"
        } else {
            "previewing"
        },
        file_path.display(),
        output_path.display(),
        target_bitrate / 1000,
        max_bitrate / 1000
    )));
    if dry_run {
        return Ok(true);
    }

    storage::ensure_dir(output_dir)?;
    let temp = storage::temp_file(output_dir, ".mp4")?;
    let mut cmd = ffmpeg_cmd(None)?;
    cmd.arg("-init_hw_device")
        .arg(format!("vaapi=va:{device}"))
        .args([
            "-filter_hw_device",
            "va",
            "-hwaccel",
            "vaapi",
            "-hwaccel_device",
            "va",
            "-hwaccel_output_format",
            "vaapi",
        ])
        .args(INPUT_OPTIONS)
        .arg("-i")
        .arg(&input)
        .args(["-map", "0:v:0", "-map", "0:a?", "-vf"])
        .arg(format!("scale_vaapi=w={out_w}:h={out_h}:format=p010"))
        .args([
            "-c:v",
            "hevc_vaapi",
            "-profile:v",
            "main10",
            "-rc_mode",
            "VBR",
            "-b:v",
        ])
        .arg(target_bitrate.to_string())
        .arg("-maxrate")
        .arg(max_bitrate.to_string())
        .args([
            "-g",
            "240",
            "-quality",
            "1",
            "-c:a",
            "copy",
            "-map_metadata",
            "0",
            "-map_chapters",
            "0",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(&temp);
    run_encoder(
        &mut cmd,
        file_path,
        info.duration,
        file_index,
        file_total,
        tx,
        cancel,
    )?;
    let size = verify_output(&temp, &info, OutputKind::Preview(out_w, out_h), cancel)?;
    temp.restore_timestamps(source.metadata())?;
    source.check()?;
    check_cancel(cancel)?;
    storage::publish(temp, &output_path)?;
    let _ = tx.send(UiMessage::Log(format!(
        "previewed: {} -> {} ({}B -> {size}B)",
        file_path.display(),
        output_path.display(),
        source.metadata().len()
    )));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    /// Run explicitly with the VAAPI integration suite on supported hardware.
    #[test]
    #[ignore = "requires /dev/dri/renderD128 and FFmpeg with VAAPI"]
    fn preview_all_encodes_landscape_and_portrait() {
        let device = "/dev/dri/renderD128";
        assert!(Path::new(device).exists());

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
            assert!(status.unwrap().success());
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let n = preview_all(&src, &out, device, false, &tx, &cancel).expect("preview_all failed");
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

        let li = ffprobe_video_info(&landscape, &cancel).unwrap();
        assert_eq!(li.video.width, 1920);
        assert_eq!(li.video.height, 1080);
        assert_eq!(li.video.codec_name, "hevc");

        let pi = ffprobe_video_info(&portrait, &cancel).unwrap();
        assert_eq!(pi.video.width, 1080);
        assert_eq!(pi.video.height, 1920);
        assert_eq!(pi.video.codec_name, "hevc");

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
    fn preview_rejects_flattened_name_collisions_before_creating_output() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("output");
        for sub in ["one", "two"] {
            let nested = dir.path().join(sub);
            fs::create_dir(&nested).unwrap();
            fs::write(nested.join("same.mp4"), b"sample").unwrap();
        }
        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        for dry_run in [true, false] {
            let err = preview_all(
                dir.path(),
                &out,
                "/dev/dri/renderD128",
                dry_run,
                &tx,
                &cancel,
            )
            .unwrap_err();
            assert!(err.to_string().contains("multiple inputs"));
            assert!(!out.exists());
        }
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
        let result = preview_all(&src, &out, "/dev/dri/renderD128", true, &tx, &cancel);
        assert!(matches!(result, Err(FlowError::Other(_))));
        assert!(!out.exists());
    }
}
