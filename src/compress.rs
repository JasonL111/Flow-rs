use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
#[cfg(test)]
use std::sync::Arc;

use crate::error::FlowError;
use crate::messages::UiMessage;
use crate::probe::{ffprobe_video_info, OutputKind, VideoInfo, INPUT_OPTIONS};
use crate::process::{self, check_cancel, Profile};
use crate::storage::{self, Source, Staged};
use crate::utils::{
    self, compressed_companion_path, oth_companion_path, qtfail_companion_path, reserve_destination,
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

    fn options(&self) -> (bool, f64) {
        match self {
            Self::Vaapi {
                mp4_faststart,
                size_keep_ratio,
                ..
            }
            | Self::SvtAv1 {
                mp4_faststart,
                size_keep_ratio,
                ..
            } => (*mp4_faststart, *size_keep_ratio),
        }
    }
}

pub(crate) fn ffmpeg_cmd(cpu_limit: Option<u32>) -> Result<Command, FlowError> {
    let mut cmd = match cpu_limit {
        Some(0) => return Err(FlowError::Other("invalid CPU limit".into())),
        Some(n) => {
            // Respect non-contiguous masks on containers and shared hosts.
            let mask = rustix::thread::sched_getaffinity(None)?;
            let cpus: Vec<_> = (0..rustix::thread::CpuSet::MAX_CPU)
                .filter(|&i| mask.is_set(i))
                .take(n as usize)
                .map(|i| i.to_string())
                .collect();
            if cpus.len() != n as usize {
                return Err(FlowError::Other(
                    "CPU limit exceeds allowed affinity".into(),
                ));
            }
            let mut taskset = Command::new("/usr/bin/taskset");
            taskset
                .arg("-c")
                .arg(cpus.join(","))
                .arg(utils::ffmpeg_bin());
            taskset
        }
        None => Command::new(utils::ffmpeg_bin()),
    };
    cmd.args([
        "-y",
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-xerror",
        "-loglevel",
        "error",
        "-progress",
        "pipe:1",
    ]);
    Ok(cmd)
}

fn build_compress_cmd(
    input: &Path,
    encoder: &EncoderConfig,
    info: &VideoInfo,
    output: &Path,
    faststart: bool,
) -> Result<Command, FlowError> {
    let cpu_limit = match encoder {
        EncoderConfig::SvtAv1 { cpu_limit, .. } => *cpu_limit,
        EncoderConfig::Vaapi { .. } => None,
    };
    let mut cmd = ffmpeg_cmd(cpu_limit)?;
    if let EncoderConfig::Vaapi { device, .. } = encoder {
        cmd.arg("-vaapi_device").arg(device);
    }
    cmd.args(INPUT_OPTIONS)
        .arg("-i")
        .arg(input)
        .args(["-map", "0:v:0", "-map", "0:a?", "-map", "0:s?"]);
    let video = &info.video;
    match encoder {
        EncoderConfig::Vaapi {
            target_bitrate,
            max_bitrate,
            ..
        } => {
            let filter = if video.av1_uses_10bit() {
                "format=p010,hwupload"
            } else {
                "format=nv12,hwupload"
            };
            cmd.args([
                "-vf",
                filter,
                "-c:v",
                "av1_vaapi",
                "-rc_mode",
                "VBR",
                "-b:v",
            ])
            .arg(format!("{target_bitrate}M"))
            .arg("-maxrate")
            .arg(format!("{max_bitrate}M"))
            .args(["-quality", "1"]);
        }
        EncoderConfig::SvtAv1 { preset, crf, .. } => {
            let format = if video.av1_uses_10bit() {
                "yuv420p10le"
            } else {
                "yuv420p"
            };
            cmd.arg("-vf")
                .arg(format!("format={format}"))
                .args(["-c:v", "libsvtav1", "-preset"])
                .arg(preset.to_string())
                .arg("-crf")
                .arg(crf.to_string())
                .args(["-pix_fmt", format]);
        }
    }
    cmd.args([
        "-g",
        "240",
        "-c:a",
        "copy",
        "-c:s",
        "copy",
        "-map_metadata",
        "0",
        "-map_chapters",
        "0",
        "-movflags",
        if faststart {
            "+faststart+use_metadata_tags"
        } else {
            "use_metadata_tags"
        },
    ]);
    for (flag, value) in [
        ("-color_primaries", &video.color_primaries),
        ("-color_trc", &video.color_transfer),
        ("-colorspace", &video.color_space),
        ("-color_range", &video.color_range),
    ] {
        if let Some(v) = value {
            if !matches!(v.as_str(), "" | "unknown" | "unspecified" | "reserved") {
                cmd.arg(flag).arg(v);
            }
        }
    }
    cmd.args(["-f", "mp4"]).arg(output);
    Ok(cmd)
}

pub(crate) fn run_encoder(
    cmd: &mut Command,
    file_path: &Path,
    duration: f64,
    file_index: u32,
    file_total: u32,
    tx: &Sender<UiMessage>,
    cancel: &AtomicBool,
) -> Result<(), FlowError> {
    let total_us = (duration * 1_000_000.0) as u64;
    let filename = file_path.file_name().unwrap_or_default().to_string_lossy();
    let progress = |ts_us| {
        let _ = tx.send(UiMessage::FileProgress {
            file_idx: file_index,
            file_total,
            ts_us,
            total_us,
            filename: filename.to_string(),
        });
    };
    let mut last = 0;
    let interval = (total_us / 200).max(50_000);
    progress(0);
    let result = process::run_ffmpeg(cmd, cancel, |line| {
        if let Some(ts) = line
            .trim()
            .strip_prefix("out_time_us=")
            .and_then(|v| v.parse::<u64>().ok())
        {
            if ts.saturating_sub(last) >= interval {
                last = ts;
                progress(ts.min(total_us));
            }
        }
    })?;
    if !result.status.success() {
        return Err(FlowError::Other(format!(
            "ffmpeg failed ({}): {}",
            result.status,
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    progress(total_us);
    Ok(())
}

pub(crate) fn verify_output(
    path: &Path,
    info: &VideoInfo,
    kind: OutputKind,
    cancel: &AtomicBool,
) -> Result<u64, FlowError> {
    let len = fs::metadata(path)
        .map_err(|e| FlowError::Other(format!("read output metadata failed: {e}")))?
        .len();
    if len == 0 {
        return Err(FlowError::Other("empty media output".into()));
    }
    let output = ffprobe_video_info(path, cancel)?;
    info.verify_output(&output, kind)?;
    Ok(len)
}

fn remux(
    src: &Source,
    output_dir: &Path,
    info: &VideoInfo,
    cancel: &AtomicBool,
) -> Result<Staged, FlowError> {
    let temp = storage::temp_file(output_dir, ".mp4")?;
    let mut cmd = Command::new(utils::qt_faststart_bin());
    cmd.arg(src.child_path()).arg(&temp);
    let out = process::run(&mut cmd, cancel, Profile::Remux)?;
    if !out.status.success() {
        return Err(FlowError::Other(format!(
            "qt-faststart failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    verify_output(&temp, info, OutputKind::Remux, cancel)?;
    Ok(temp)
}

// Verify the source again at the commit boundary. A staged file is published
// only after all metadata updates are complete. A failed publication must leave
// the source intact, and a failed source removal must not be reported as success.
fn commit_output(
    temp: Staged,
    source: &Source,
    dest: &Path,
    replace_source: bool,
    keep_original: bool,
    cancel: &AtomicBool,
) -> Result<(), FlowError> {
    temp.restore_timestamps(source.metadata())?;
    source.check()?;
    check_cancel(cancel)?;
    if replace_source {
        storage::replace(temp, source)?;
    } else {
        storage::publish(temp, dest)?;
        if !keep_original {
            check_cancel(cancel)?;
            source.archive()?;
        }
    }
    Ok(())
}

// Check only top-level MP4 box headers. A byte search would also match
// compressed data containing "moov". Accept both standard and extended sizes.
fn already_faststart(source: &Source, cancel: &AtomicBool) -> Result<bool, FlowError> {
    let input = source.reader()?;
    let len = source.metadata().len();
    let mut offset = 0;
    while len - offset >= 8 {
        check_cancel(cancel)?;
        let mut header = [0; 8];
        input.read_exact_at(&mut header, offset)?;
        let size = u32::from_be_bytes(header[..4].try_into().unwrap());
        let (size, minimum) = match size {
            0 => (len - offset, 8),
            1 if len - offset >= 16 => {
                let mut extended = [0; 8];
                input.read_exact_at(&mut extended, offset + 8)?;
                (u64::from_be_bytes(extended), 16)
            }
            n => (u64::from(n), 8),
        };
        if size < minimum || size > len - offset {
            return Ok(false);
        }
        match &header[4..] {
            b"moov" => return Ok(true),
            b"mdat" => return Ok(false),
            _ => offset += size,
        }
    }
    Ok(false)
}

pub(crate) fn reserve_fixed(path: &Path, names: &mut HashSet<PathBuf>) -> Result<(), FlowError> {
    if !names.insert(path.to_owned()) {
        return Err(FlowError::Other(format!(
            "multiple inputs share output path: {}",
            path.display()
        )));
    }
    Ok(())
}

/// The probe determines the effective retention policy. Reserve all branches
/// of the size gate before the first file is encoded, including remux failure.
pub(crate) struct CompressionPlan {
    info: VideoInfo,
    keep: bool,
    replace: bool,
    encoded: PathBuf,
    fallback: PathBuf,
    qtfail: PathBuf,
}

impl CompressionPlan {
    pub(crate) fn new(
        path: &Path,
        dir: &Path,
        info: VideoInfo,
        keep_original: bool,
        encoder: &EncoderConfig,
        names: &mut HashSet<PathBuf>,
    ) -> Result<Self, FlowError> {
        let keep = keep_original || info.requires_original();
        let replace = !keep && path.parent() == Some(dir);
        let faststart = encoder.options().0;
        let encoded = if keep {
            let dest = compressed_companion_path(path, dir);
            reserve_fixed(&dest, names)?;
            dest
        } else if replace {
            reserve_fixed(path, names)?;
            path.to_owned()
        } else {
            reserve_destination(dir, path, names)?
        };
        let fallback = if keep || (replace && faststart) {
            let dest = oth_companion_path(path, dir);
            reserve_fixed(&dest, names)?;
            dest
        } else {
            encoded.clone()
        };
        let qtfail = qtfail_companion_path(path, dir);
        if faststart {
            reserve_fixed(&qtfail, names)?;
        }
        Ok(Self {
            info,
            keep,
            replace,
            encoded,
            fallback,
            qtfail,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run(
        &self,
        source: &Source,
        file_path: &Path,
        encoder: &EncoderConfig,
        dry_run: bool,
        file_index: u32,
        file_total: u32,
        tx: &Sender<UiMessage>,
        cancel: &AtomicBool,
    ) -> Result<bool, FlowError> {
        check_cancel(cancel)?;
        let original_size = source.metadata().len();
        let input = source.child_path();
        let info = &self.info;
        let log = |line| {
            let _ = tx.send(UiMessage::Log(line));
        };
        if info.requires_original() {
            log(format!(
                "warning: {} has extra video, data or attachment tracks; original will be retained",
                file_path.display()
            ));
        }
        let keep_original = self.keep;
        let replace_source = self.replace;
        let dest = &self.encoded;
        let (faststart, ratio) = encoder.options();
        let mut matched = None;
        for (companion, kind) in [
            keep_original.then_some((dest, OutputKind::Compress)),
            (keep_original || (replace_source && faststart))
                .then_some((&self.fallback, OutputKind::Remux)),
            faststart.then_some((&self.qtfail, OutputKind::Remux)),
        ]
        .into_iter()
        .flatten()
        {
            if utils::existing_output(companion)? {
                info.verify_existing(source, companion, kind, cancel)?;
                matched.get_or_insert(companion);
            }
        }
        if let Some(companion) = matched {
            log(format!(
                "skipped: {} (companion metadata matched: {})",
                file_path.display(),
                companion.display()
            ));
            return Ok(false);
        }
        if dry_run {
            log(format!("would compress: {} -> {} (keep original: {}, final name depends on output size and Fast Start)",
            file_path.display(), dest.display(), keep_original));
            return Ok(true);
        }

        check_cancel(cancel)?;
        // Stage beside the preflighted destination, even in nested folders.
        let output_dir = dest
            .parent()
            .ok_or_else(|| FlowError::Other("missing output directory".into()))?;
        storage::ensure_dir(output_dir)?;
        let temp = storage::temp_file(output_dir, ".mp4")?;
        let mut cmd = build_compress_cmd(&input, encoder, info, &temp, faststart)?;
        run_encoder(
            &mut cmd,
            file_path,
            info.duration,
            file_index,
            file_total,
            tx,
            cancel,
        )?;
        let size = verify_output(&temp, info, OutputKind::Compress, cancel)?;
        if size < (original_size as f64 * ratio) as u64 {
            commit_output(temp, source, dest, replace_source, keep_original, cancel)?;
            log(format!(
                "compressed: {} -> {} ({}B -> {}B)",
                file_path.display(),
                dest.display(),
                original_size,
                size
            ));
            return Ok(true);
        }

        drop(temp);
        source.check()?;
        check_cancel(cancel)?;
        log(format!(
            "output not smaller: {size}B >= {original_size}B * {ratio:.2}, keeping original"
        ));
        let needs_remux = faststart && !already_faststart(source, cancel)?;
        if faststart && !needs_remux {
            log(format!("already faststart: {}", file_path.display()));
        }
        if !needs_remux && replace_source {
            // No content change. In particular do not rewrite the original timestamps.
            return Ok(false);
        }
        let mut fallback = &self.fallback;
        if needs_remux {
            match remux(source, output_dir, info, cancel) {
                Ok(remuxed) => {
                    commit_output(remuxed, source, fallback, false, keep_original, cancel)?;
                    log(format!(
                        "faststart: {} -> {} (lossless remux)",
                        file_path.display(),
                        fallback.display()
                    ));
                    return Ok(true);
                }
                Err(FlowError::Cancelled) => return Err(FlowError::Cancelled),
                Err(e) => {
                    log(format!(
                        "warning: faststart failed for {} ({e}), preserving unmodified content",
                        file_path.display()
                    ));
                    fallback = &self.qtfail;
                }
            }
        }
        source.check()?;
        check_cancel(cancel)?;
        if keep_original {
            storage::copy(source, fallback, cancel)?;
        } else {
            storage::rename(source, fallback)?;
        }
        log(format!(
            "kept original: {} -> {} ({}B)",
            file_path.display(),
            fallback.display(),
            original_size
        ));
        Ok(true)
    }
}

// Single-file entry point for the media integration tests.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn compress_opened_mp4(
    source: &Source,
    file_path: &Path,
    encoder: &EncoderConfig,
    dry_run: bool,
    output_dir: &Path,
    keep_original: bool,
    file_index: u32,
    file_total: u32,
    tx: &Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<bool, FlowError> {
    let info = ffprobe_video_info(&source.child_path(), cancel)?;
    source.check()?;
    CompressionPlan::new(
        file_path,
        output_dir,
        info,
        keep_original,
        encoder,
        &mut HashSet::new(),
    )?
    .run(
        source, file_path, encoder, dry_run, file_index, file_total, tx, cancel,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, UNIX_EPOCH};

    fn staged(dir: &Path) -> Staged {
        let mut temp = storage::temp_file(dir, ".mp4").unwrap();
        temp.writer().write_all(b"derived output").unwrap();
        temp
    }

    #[test]
    fn faststart_detection_respects_top_level_and_extended_box_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.mp4");
        let check = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            already_faststart(&Source::open(&path).unwrap(), &AtomicBool::default()).unwrap()
        };
        assert!(check(
            b"\x00\x00\x00\x08ftyp\x00\x00\x00\x08moov\x00\x00\x00\x08mdat"
        ));
        assert!(!check(b"\x00\x00\x00\x0cfreemoov\x00\x00\x00\x08mdat"));
        assert!(!check(b"\x00\x00\x00\x04moov"));
        let mut extended = b"\x00\x00\x00\x01moov".to_vec();
        extended.extend_from_slice(&16u64.to_be_bytes());
        assert!(check(&extended));
    }

    #[test]
    fn commit_preserves_full_timestamps_and_never_overwrites_companion() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.mp4");
        let dst = dir.path().join("result.mp4");
        fs::write(&src, b"original").unwrap();
        let accessed = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
        let modified = UNIX_EPOCH + Duration::new(1_690_000_000, 654_321_987);
        fs::File::open(&src)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_accessed(accessed)
                    .set_modified(modified),
            )
            .unwrap();
        let source = Source::open(&src).unwrap();
        let cancel = AtomicBool::new(false);
        commit_output(staged(dir.path()), &source, &dst, false, true, &cancel).unwrap();
        let meta = fs::metadata(&dst).unwrap();
        assert_eq!(meta.accessed().unwrap(), accessed);
        assert_eq!(meta.modified().unwrap(), modified);
        fs::write(&dst, b"existing").unwrap();
        assert!(commit_output(staged(dir.path()), &source, &dst, false, false, &cancel).is_err());
        assert_eq!(fs::read(src).unwrap(), b"original");
        assert_eq!(fs::read(dst).unwrap(), b"existing");
    }

    #[test]
    fn cancellation_or_source_change_prevents_commit() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.mp4");
        fs::write(&src, b"original").unwrap();
        let source = Source::open(&src).unwrap();
        let cancel = AtomicBool::new(true);
        assert!(matches!(
            commit_output(staged(dir.path()), &source, &src, true, false, &cancel),
            Err(FlowError::Cancelled)
        ));
        fs::write(&src, b"updated during encoding").unwrap();
        let cancel = AtomicBool::new(false);
        assert!(commit_output(staged(dir.path()), &source, &src, true, false, &cancel).is_err());
        assert_eq!(fs::read(src).unwrap(), b"updated during encoding");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    #[ignore = "requires FFmpeg with libopenjpeg, libsvtav1 and FFprobe"]
    fn high_depth_mp4_uses_p010_and_encodes_to_ten_bit_av1() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, _rx) = std::sync::mpsc::channel();
        let hw = EncoderConfig::Vaapi {
            device: "/dev/dri/renderD128".into(),
            target_bitrate: 5.0,
            max_bitrate: 10.0,
            mp4_faststart: false,
            size_keep_ratio: 0.9,
        };
        let sw = EncoderConfig::SvtAv1 {
            preset: 8,
            crf: 30,
            cpu_limit: Some(1),
            mp4_faststart: false,
            size_keep_ratio: 0.9,
        };
        for pix in ["yuv420p12le", "yuv444p16le"] {
            let src = dir.path().join(format!("{pix}.mp4"));
            let dst = compressed_companion_path(&src, dir.path());
            // JPEG 2000 can carry both source depths in real MP4 files.
            assert!(Command::new(utils::ffmpeg_bin())
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=320x240:rate=12:duration=1",
                    "-pix_fmt",
                    pix,
                    "-c:v",
                    "libopenjpeg"
                ])
                .arg(&src)
                .status()
                .unwrap()
                .success());
            let info = ffprobe_video_info(&src, &cancel).unwrap();
            assert_eq!(info.video.pix_fmt, pix);
            let cmd = build_compress_cmd(&src, &hw, &info, &dst, false).unwrap();
            assert!(cmd.get_args().any(|arg| arg == "format=p010,hwupload"));
            assert!(compress_opened_mp4(
                &Source::open(&src).unwrap(),
                &src,
                &sw,
                false,
                dir.path(),
                true,
                1,
                1,
                &tx,
                &cancel
            )
            .unwrap());
            let output = ffprobe_video_info(&dst, &cancel).unwrap();
            assert_eq!(output.video.codec_name, "av1");
            assert_eq!(output.video.pix_fmt, "yuv420p10le");
        }
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264, libsvtav1 and FFprobe"]
    fn software_encode_verifies_media_and_retains_unmapped_streams() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let encoder = |ratio| EncoderConfig::SvtAv1 {
            preset: 8,
            crf: 30,
            cpu_limit: Some(1),
            mp4_faststart: false,
            size_keep_ratio: ratio,
        };
        for dual in [false, true] {
            let src = dir
                .path()
                .join(if dual { "dual.mp4" } else { "single.mp4" });
            let mut cmd = Command::new(utils::ffmpeg_bin());
            cmd.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=12:duration=4",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=duration=4",
                "-map",
                "0:v:0",
            ]);
            if dual {
                cmd.args(["-map", "0:v:0"]);
            }
            let result = cmd
                .args([
                    "-map", "1:a:0", "-c:v", "libx264", "-crf", "15", "-c:a", "aac",
                ])
                .arg(&src)
                .status()
                .unwrap();
            assert!(result.success());
            let original = fs::read(&src).unwrap();
            let modified = UNIX_EPOCH + Duration::new(1_700_000_000, 789_123_456);
            fs::File::open(&src)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            if Path::new(utils::qt_faststart_bin()).is_file() {
                let handle = Source::open(&src).unwrap();
                let info = ffprobe_video_info(&handle.child_path(), &cancel).unwrap();
                let remuxed = remux(&handle, dir.path(), &info, &cancel).unwrap();
                let dst = dir.path().join(if dual {
                    "dual-remux.mp4"
                } else {
                    "single-remux.mp4"
                });
                commit_output(remuxed, &handle, &dst, false, true, &cancel).unwrap();
                let meta = fs::metadata(&dst).unwrap();
                assert_eq!(meta.modified().unwrap(), modified);
            }
            if !dual {
                let written = compress_opened_mp4(
                    &Source::open(&src).unwrap(),
                    &src,
                    &encoder(0.0),
                    false,
                    dir.path(),
                    false,
                    1,
                    1,
                    &tx,
                    &cancel,
                )
                .unwrap();
                assert!(!written);
                assert_eq!(fs::metadata(&src).unwrap().modified().unwrap(), modified);
                assert_eq!(fs::read(&src).unwrap(), original);
            }
            assert!(compress_opened_mp4(
                &Source::open(&src).unwrap(),
                &src,
                &encoder(0.9),
                false,
                &out,
                false,
                1,
                1,
                &tx,
                &cancel
            )
            .unwrap());
            let dst = if dual {
                assert_eq!(fs::read(&src).unwrap(), original);
                out.join("dual_av1.mp4")
            } else {
                assert!(!src.exists());
                out.join("single.mp4")
            };
            assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), modified);
            let info = ffprobe_video_info(&dst, &cancel).unwrap();
            assert_eq!(info.video.codec_name, "av1");
            assert!(utils::verify_duration(4.0, info.duration));
        }
    }
}
