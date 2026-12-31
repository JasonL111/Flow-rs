use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc::Sender, Arc};

use crate::compress::{ffmpeg_cmd, run_encoder, verify_output};
use crate::error::FlowError;
use crate::messages::UiMessage;
use crate::probe::{ffprobe_video_info, OutputKind, Stream, INPUT_OPTIONS};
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

/// Use the displayed orientation rather than the encoded frame dimensions.
/// VAAPI frames do not consistently receive FFmpeg's software autorotation.
fn preview_layout(video: &Stream) -> Result<(u32, u32, Option<&'static str>), FlowError> {
    let (w, h) = video.display_aspect_ratio();
    let (width, height, transpose) = match video.display_axes()? {
        [1, 0, 0, 1] => (w, h, None),
        [-1, 0, 0, 1] => (w, h, Some("hflip")),
        [1, 0, 0, -1] => (w, h, Some("vflip")),
        [-1, 0, 0, -1] => (w, h, Some("reversal")),
        [0, -1, 1, 0] => (h, w, Some("cclock")),
        [0, 1, -1, 0] => (h, w, Some("clock")),
        [0, 1, 1, 0] => (h, w, Some("cclock_flip")),
        [0, -1, -1, 0] => (h, w, Some("clock_flip")),
        _ => {
            return Err(FlowError::Other(
                "non-orthogonal preview display matrix".into(),
            ))
        }
    };
    if height > width {
        Ok((1080, 1920, transpose))
    } else {
        Ok((1920, 1080, transpose))
    }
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
    let source = Source::open(file_path)?;
    let input = source.child_path();
    let info = ffprobe_video_info(&input, cancel)?;
    let (out_w, out_h, transpose) = preview_layout(&info.video)?;
    if utils::existing_output(&output_path)? {
        info.verify_existing(
            &source,
            &output_path,
            OutputKind::Preview(out_w, out_h),
            cancel,
        )?;
        let _ = tx.send(UiMessage::Log(format!(
            "skipped: {} (preview metadata matched: {})",
            file_path.display(),
            output_path.display()
        )));
        return Ok(false);
    }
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
        .args(INPUT_OPTIONS);
    let scale = format!("scale_vaapi=w={out_w}:h={out_h}:format=p010");
    let filter = if let Some(direction) = transpose {
        // Apply the matrix exactly once, and write upright pixels without a
        // second rotation instruction for the player.
        cmd.args(["-display_rotation:v:0", "0", "-noautorotate"]);
        format!("transpose_vaapi=dir={direction},{scale}")
    } else {
        scale
    };
    cmd.arg("-i")
        .arg(&input)
        .args(["-map", "0:v:0", "-map", "0:a?", "-vf"])
        .arg(filter)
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
    use serde_json::json;
    use std::fs;
    use std::process::Command;

    #[test]
    fn preview_uses_display_rotation_before_scaling_without_a_gpu() {
        for (degrees, expected) in [
            (0, (1920, 1080, None)),
            (90, (1080, 1920, Some("cclock"))),
            (180, (1920, 1080, Some("reversal"))),
            (270, (1080, 1920, Some("clock"))),
            (-90, (1080, 1920, Some("clock"))),
            (-270, (1080, 1920, Some("cclock"))),
        ] {
            let video: Stream = serde_json::from_value(json!({
                "width": 320, "height": 240, "tags": {"rotate":degrees.to_string()}
            }))
            .unwrap();
            assert_eq!(preview_layout(&video).unwrap(), expected);
        }
        let vertical: Stream = serde_json::from_value(json!({
            "width":240, "height":320, "tags":{"rotate":"90"}
        }))
        .unwrap();
        assert_eq!(
            preview_layout(&vertical).unwrap(),
            (1920, 1080, Some("cclock"))
        );
        let invalid: Stream = serde_json::from_value(json!({
            "width":240, "height":320, "tags":{"rotate":"45"}
        }))
        .unwrap();
        assert!(preview_layout(&invalid).is_err());
    }

    #[test]
    fn preview_accounts_for_pixel_shape_before_rotation() {
        for (sar, expected) in [
            ("2:1", (1920, 1080)),
            ("4:3", (1920, 1080)), // square display uses landscape
            ("1:2", (1080, 1920)),
            ("0:1", (1080, 1920)),
            ("1:0", (1080, 1920)),
            ("N/A", (1080, 1920)),
            ("4294967295:1", (1920, 1080)),
            ("4294967296:1", (1080, 1920)),
        ] {
            let video: Stream = serde_json::from_value(json!({
                "width":240, "height":320, "sample_aspect_ratio":sar
            }))
            .unwrap();
            let (width, height, _) = preview_layout(&video).unwrap();
            assert_eq!((width, height), expected, "{sar}");
        }
        let rotated: Stream = serde_json::from_value(json!({
            "width":240, "height":320, "sample_aspect_ratio":"2:1", "tags":{"rotate":"90"}
        }))
        .unwrap();
        assert_eq!(
            preview_layout(&rotated).unwrap(),
            (1080, 1920, Some("cclock"))
        );
    }

    #[test]
    fn preview_rejects_ambiguous_matrices_and_honors_translation() {
        let video = |text: &str| -> Stream {
            serde_json::from_value(json!({
                "width":320, "height":240, "tags":{"rotate":"90"},
                "side_data_list":[{"side_data_type":"Display Matrix", "rotation":-180, "displaymatrix":text}]
            })).unwrap()
        };
        let flipped = "00000000: -65536 0 0\n00000001: 0 65536 0\n00000002: 20971520 0 1073741824";
        assert_eq!(
            preview_layout(&video(flipped)).unwrap(),
            (1920, 1080, Some("hflip"))
        );
        for matrix in [
            "",
            "00000000: -65536 0 0",
            "00000000: 65536 65536 0\n00000001: 0 65536 0\n00000002: 0 0 1073741824",
            "00000000: 65536 0 1\n00000001: 0 65536 0\n00000002: 0 0 1073741824",
            "00000000: 46340 -46340 0\n00000001: 46340 46340 0\n00000002: 0 0 1073741824",
        ] {
            assert!(preview_layout(&video(matrix)).is_err(), "{matrix}");
        }
    }

    #[test]
    #[ignore = "requires FFmpeg with -display_rotation and FFprobe, no GPU"]
    fn rotated_mp4_preview_plan_reads_the_display_matrix() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp4");
        let input = dir.path().join("clips");
        let out = dir.path().join("output");
        fs::create_dir(&input).unwrap();
        assert!(Command::new(utils::ffmpeg_bin())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=320x240:rate=2:duration=2",
                "-c:v",
                "mpeg4"
            ])
            .arg(&source)
            .status()
            .unwrap()
            .success());
        for degrees in ["90", "270"] {
            assert!(Command::new(utils::ffmpeg_bin())
                .args(["-v", "error", "-display_rotation:v:0", degrees, "-i"])
                .arg(&source)
                .args(["-c", "copy"])
                .arg(input.join(format!("turn-{degrees}.mp4")))
                .status()
                .unwrap()
                .success());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let count = preview_all(&input, &out, "", true, &tx, &Arc::default()).unwrap();
        assert_eq!(count, 2);
        assert_eq!(rx.try_iter().filter(|m| matches!(m,UiMessage::Log(s) if s.starts_with("would preview:") && s.contains("(1080x1920,"))).count(), 2);
        assert!(!out.exists());
    }

    #[test]
    #[ignore = "requires FFmpeg display transform options and FFprobe, no GPU"]
    fn anamorphic_previews_distinguish_mirrors_from_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("clips");
        let out = dir.path().join("previews");
        fs::create_dir(&input).unwrap();
        let source = input.join("wide.mp4");
        assert!(Command::new(utils::ffmpeg_bin())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=240x320:rate=2:duration=2",
                "-vf",
                "setsar=2/1",
                "-c:v",
                "mpeg4"
            ])
            .arg(&source)
            .status()
            .unwrap()
            .success());
        let cancel = Arc::new(AtomicBool::default());
        for (name, degrees, flags, expected) in [
            ("horizontal", "0", &["-display_hflip"][..], "hflip"),
            ("vertical", "0", &["-display_vflip"][..], "vflip"),
            ("upside", "180", &[][..], "reversal"),
            ("portrait", "90", &[][..], "cclock"),
            ("right", "90", &["-display_hflip"][..], "clock_flip"),
            ("left", "90", &["-display_vflip"][..], "cclock_flip"),
        ] {
            let path = input.join(format!("{name}.mp4"));
            assert!(Command::new(utils::ffmpeg_bin())
                .args(["-v", "error", "-display_rotation:v:0", degrees])
                .args(flags)
                .arg("-i")
                .arg(&source)
                .args(["-c", "copy"])
                .arg(&path)
                .status()
                .unwrap()
                .success());
            let info = ffprobe_video_info(&path, &cancel).unwrap();
            let (width, height, operation) = preview_layout(&info.video).unwrap();
            assert_eq!(operation, Some(expected), "{name}");
            assert_eq!(
                (width, height),
                if degrees == "90" {
                    (1080, 1920)
                } else {
                    (1920, 1080)
                }
            );
        }
        let (tx, rx) = std::sync::mpsc::channel();
        assert_eq!(
            preview_all(&input, &out, "", true, &tx, &cancel).unwrap(),
            7
        );
        let logs: Vec<_> = rx
            .try_iter()
            .filter_map(|m| match m {
                UiMessage::Log(s) if s.starts_with("would preview:") => Some(s),
                _ => None,
            })
            .collect();
        assert!(logs.iter().any(|s| s.contains("wide_tiny.mp4 (1920x1080,")));
        assert!(logs
            .iter()
            .any(|s| s.contains("portrait_tiny.mp4 (1080x1920,")));
        assert!(!out.exists());
    }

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
