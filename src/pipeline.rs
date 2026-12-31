use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc::Sender, Arc};

use crate::compress::{reserve_fixed, CompressionPlan, EncoderConfig};
use crate::error::FlowError;
use crate::index::{sync_blake3_index, validate_target_for_scan};
use crate::messages::UiMessage;
use crate::probe::{ffprobe_duration, ffprobe_video_info, OutputKind, VideoInfo};
use crate::process::check_cancel;
use crate::storage::{self, Source};
use crate::utils::{
    self, compressed_companion_path, existing_output, is_compressed_output, occupied,
    reserve_destination, sorted_dirs, Scan, VIDEO_EXTS,
};

fn log(tx: &Sender<UiMessage>, line: impl Into<String>) {
    let _ = tx.send(UiMessage::Log(line.into()));
}

fn batch_size(files: &[PathBuf]) -> Result<u32, FlowError> {
    u32::try_from(files.len()).map_err(|_| FlowError::Other("too many files in batch".into()))
}

/// Individual operations return true only for successful work (or planned
/// work in Dry Run). Skips and failures must not inflate the success count.
/// Finish independent files, but never run the next stage on a failed batch.
pub(crate) fn run_batch(
    stage: &str,
    files: Vec<PathBuf>,
    dry_run: bool,
    tx: &Sender<UiMessage>,
    cancel: &AtomicBool,
    mut process: impl FnMut(&Path, u32, u32) -> Result<bool, FlowError>,
) -> Result<u32, FlowError> {
    let total = batch_size(&files)?;
    // Clear the previous stage's counts before the first long-running job.
    let _ = tx.send(UiMessage::Progress {
        current: 0,
        total,
        detail: stage.into(),
    });
    let (mut done, mut skipped, mut failed) = (0_u32, 0_u32, 0_u32);
    let label = if dry_run { "planned" } else { "completed" };
    let mut first_failure = None;
    let mut cancelled = false;
    for (i, path) in files.iter().enumerate() {
        if check_cancel(cancel).is_err() {
            cancelled = true;
            break;
        }
        let current = i as u32 + 1;
        match process(path, current, total) {
            Ok(true) => done += 1,
            Ok(false) => skipped += 1,
            Err(FlowError::Cancelled) => {
                cancelled = true;
                break;
            }
            Err(e) => {
                failed += 1;
                let detail = format!("{} ({e})", path.display());
                log(tx, format!("{stage} failed: {detail}"));
                first_failure.get_or_insert(detail);
            }
        }
        let _ = tx.send(UiMessage::Progress {
            current,
            total,
            detail: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        });
    }
    let summary = format!("{stage}: {label}={done}, skipped={skipped}, failed={failed}");
    if cancelled || check_cancel(cancel).is_err() {
        log(tx, format!("{summary}, cancelled"));
        return Err(FlowError::Cancelled);
    }
    if let Some(detail) = first_failure {
        // Preserve one actionable error even if the UI has rotated its log.
        return Err(FlowError::Other(format!(
            "{summary}, first failure: {detail}"
        )));
    }
    log(tx, summary);
    Ok(done)
}

/// Reserve the same destinations in Dry Run and Live. Every collision keeps
/// both files, even if their bytes match. Actual publication is no-clobber.
struct Transfers<'a> {
    dry_run: bool,
    tx: &'a Sender<UiMessage>,
    cancel: &'a AtomicBool,
    reserved: HashSet<PathBuf>,
}

impl<'a> Transfers<'a> {
    fn new(dry_run: bool, tx: &'a Sender<UiMessage>, cancel: &'a AtomicBool) -> Self {
        Self {
            dry_run,
            tx,
            cancel,
            reserved: HashSet::new(),
        }
    }

    fn move_into(&mut self, source: &Source, path: &Path, dir: &Path) -> Result<bool, FlowError> {
        storage::validate_output(dir)?;
        let dest = reserve_destination(dir, path, &mut self.reserved)?;
        self.transfer(source, path, &dest, false)
    }

    fn transfer(
        &self,
        source: &Source,
        path: &Path,
        dest: &Path,
        copy: bool,
    ) -> Result<bool, FlowError> {
        check_cancel(self.cancel)?;
        source.check()?;
        let action = if self.dry_run {
            if copy {
                "would copy"
            } else {
                "would move"
            }
        } else {
            let parent = dest
                .parent()
                .ok_or_else(|| FlowError::Other("invalid destination".into()))?;
            storage::ensure_dir(parent)?;
            check_cancel(self.cancel)?;
            if copy {
                storage::copy(source, dest, self.cancel)?;
                "copied"
            } else {
                storage::rename(source, dest)?;
                "moved"
            }
        };
        log(
            self.tx,
            format!("{action}: {} -> {}", path.display(), dest.display()),
        );
        Ok(true)
    }
}

pub fn sort_by_extension(
    root: &Path,
    dry_run: bool,
    tx: &Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<u32, FlowError> {
    sort_excluding(root, &[], dry_run, tx, cancel).map(|(total, _)| total)
}

fn sort_excluding(
    root: &Path,
    excluded: &[&Path],
    dry_run: bool,
    tx: &Sender<UiMessage>,
    cancel: &AtomicBool,
) -> Result<(u32, u32), FlowError> {
    let files = utils::iter_files(root, Scan::Sort, excluded, cancel)?;
    let mut mp4 = 0;
    let mut moves = Transfers::new(dry_run, tx, cancel);
    let count = run_batch("sort", files, dry_run, tx, cancel, |path, _, _| {
        let ext = path.extension().unwrap_or_default();
        let folder = if ext.eq_ignore_ascii_case("mp4") {
            sorted_dirs::MP4
        } else if ext.eq_ignore_ascii_case("lrf") {
            sorted_dirs::LRF
        } else {
            sorted_dirs::OTHER
        };
        let moved = moves.move_into(&Source::open(path)?, path, &root.join(folder))?;
        if moved && folder == sorted_dirs::MP4 {
            mp4 += 1;
        }
        Ok(moved)
    })?;
    Ok((count, mp4))
}

pub fn filter_low_quality_videos(
    root: &Path,
    dry_run: bool,
    threshold: f64,
    tx: &Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<u32, FlowError> {
    let files = utils::iter_files(root, Scan::Filter, &[], cancel)?;
    filter_files(root, files, dry_run, threshold, tx, cancel)
}

fn filter_files(
    root: &Path,
    mut files: Vec<PathBuf>,
    dry_run: bool,
    threshold: f64,
    tx: &Sender<UiMessage>,
    cancel: &AtomicBool,
) -> Result<u32, FlowError> {
    files.retain(|path| {
        let ext = path.extension().unwrap_or_default();
        VIDEO_EXTS
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e.trim_start_matches('.')))
    });
    let mut moves = Transfers::new(dry_run, tx, cancel);
    let dir = root.join(sorted_dirs::LOW);
    run_batch("filter", files, dry_run, tx, cancel, |path, _, _| {
        let source = Source::open(path)?;
        let duration = ffprobe_duration(&source.child_path(), cancel)?;
        if !duration.is_finite() || duration <= 0.0 {
            return Err(FlowError::Other("invalid video duration".into()));
        }
        if duration > threshold {
            return Ok(false);
        }
        log(
            tx,
            format!("short video ({duration:.3}s): {}", path.display()),
        );
        moves.move_into(&source, path, &dir)
    })
}

enum CompressionAction {
    Skip(String),
    Transfer(PathBuf),
    CheckCopy(PathBuf, Option<Box<VideoInfo>>),
    Encode(Box<CompressionPlan>),
}

fn inspect_input(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<(std::fs::Metadata, Option<VideoInfo>), FlowError> {
    let source = Source::open(path)?;
    if source.metadata().len() == 0 {
        return Err(FlowError::Other("empty input file".into()));
    }
    // Tagged files are already processed. Only the general mode transfers
    // them as-is; a codec-specific job must never relocate them.
    let info = if is_compressed_output(path) {
        None
    } else {
        Some(ffprobe_video_info(&source.child_path(), cancel)?)
    };
    source.check()?;
    Ok((source.metadata().clone(), info))
}

fn plan_compression(
    path: &Path,
    output_dir: &Path,
    info: Option<VideoInfo>,
    encoder: &EncoderConfig,
    keep_original: bool,
    codec_mode: &str,
    reserved: &mut HashSet<PathBuf>,
) -> Result<CompressionAction, FlowError> {
    use CompressionAction::*;
    let tagged = info.is_none();
    let mut inspected = None;
    if let Some(input) = info {
        let codec = input.video.codec_name.as_str();
        if codec_mode == "hevc_only" && !matches!(codec, "hevc" | "h265") {
            return Ok(Skip(format!("codec={codec}")));
        }
        if codec != "av1" {
            let plan =
                CompressionPlan::new(path, output_dir, input, keep_original, encoder, reserved)?;
            return Ok(Encode(Box::new(plan)));
        }
        inspected = Some(input);
    } else if codec_mode == "hevc_only" {
        return Ok(Skip("already tagged".into()));
    }

    if path.parent() == Some(output_dir) && (tagged || !keep_original) {
        return Ok(Skip("already at destination".into()));
    }
    let dest = if tagged {
        output_dir.join(path.file_name().unwrap_or_default())
    } else {
        compressed_companion_path(path, output_dir)
    };
    if existing_output(&dest)? {
        if !tagged && !keep_original {
            return Ok(Transfer(reserve_destination(output_dir, path, reserved)?));
        }
        reserve_fixed(&dest, reserved)?;
        return Ok(CheckCopy(dest, inspected.map(Box::new)));
    }
    reserve_fixed(&dest, reserved)?;
    Ok(Transfer(dest))
}

#[allow(clippy::too_many_arguments)]
pub fn compress_all_mp4(
    source_dir: &Path,
    output_dir: &Path,
    encoder: &EncoderConfig,
    dry_run: bool,
    keep_original: bool,
    codec_mode: &str,
    tx: &Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<u32, FlowError> {
    check_cancel(cancel)?;
    storage::validate_output(output_dir)?;
    let files = utils::iter_files(source_dir, Scan::Compress, &[output_dir], cancel)?;
    if !matches!(codec_mode, "hevc_only" | "non_av1") {
        return Err(FlowError::Other(format!(
            "unknown codec mode: {codec_mode}"
        )));
    }
    let mut transfers = Transfers::new(dry_run, tx, cancel);
    // Preflight the actual destination names, not just the input basenames.
    // Keep the probe results but release descriptors between files. Verify
    // the reopened input still matches the probe before doing any work.
    let total = batch_size(&files)?;
    let mut jobs = Vec::with_capacity(files.len());
    for (i, path) in files.iter().enumerate() {
        check_cancel(cancel)?;
        let _ = tx.send(UiMessage::Progress {
            current: i as u32,
            total,
            detail: format!(
                "Inspecting {}",
                path.file_name().unwrap_or_default().to_string_lossy()
            ),
        });
        match inspect_input(path, cancel) {
            Ok((metadata, info)) => {
                // In-place applies to each input, including nested folders.
                // Only a separately selected output flattens the source tree.
                let target_dir = if source_dir == output_dir {
                    path.parent()
                        .ok_or_else(|| FlowError::Other("missing source directory".into()))?
                } else {
                    output_dir
                };
                let action = plan_compression(
                    path,
                    target_dir,
                    info,
                    encoder,
                    keep_original,
                    codec_mode,
                    &mut transfers.reserved,
                )?;
                jobs.push(Ok((metadata, action)));
            }
            Err(FlowError::Cancelled) => return Err(FlowError::Cancelled),
            Err(e) => jobs.push(Err(e)),
        }
    }
    let mut jobs = jobs.into_iter();
    run_batch(
        "compress",
        files,
        dry_run,
        tx,
        cancel,
        |path, current, total| {
            let (before, action) = jobs.next().expect("one plan per input")?;
            let source = Source::open(path)?;
            if !storage::current(&before, source.metadata()) {
                return Err(FlowError::Other("input changed since inspection".into()));
            }
            match action {
                CompressionAction::Skip(reason) => {
                    log(tx, format!("skipped: {} ({reason})", path.display()));
                    Ok(false)
                }
                CompressionAction::CheckCopy(dest, info) => {
                    // Tagged inputs have no preflight probe. Read them only
                    // when a separate destination would otherwise be skipped.
                    let info = match info {
                        Some(info) => info,
                        None => Box::new(ffprobe_video_info(&source.child_path(), cancel)?),
                    };
                    info.verify_existing(&source, &dest, OutputKind::Remux, cancel)?;
                    log(
                        tx,
                        format!(
                            "skipped: {} (copy metadata matched: {})",
                            path.display(),
                            dest.display()
                        ),
                    );
                    Ok(false)
                }
                CompressionAction::Transfer(dest) => {
                    transfers.transfer(&source, path, &dest, keep_original)
                }
                CompressionAction::Encode(plan) => {
                    plan.run(&source, path, encoder, dry_run, current, total, tx, cancel)
                }
            }
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn full_pipeline(
    root: &Path,
    encoder: &EncoderConfig,
    dry_run: bool,
    keep_original: bool,
    codec_mode: &str,
    compress_source: Option<&Path>,
    compress_output: Option<&Path>,
    index_scan_root: Option<&Path>,
    index_path: Option<PathBuf>,
    tx: &Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), FlowError> {
    check_cancel(cancel)?;
    let mp4_dir = root.join(sorted_dirs::MP4);
    let src_dir = compress_source.unwrap_or(&mp4_dir);
    let out_dir = compress_output.unwrap_or(src_dir);
    let scan = index_scan_root.unwrap_or(root);
    // A separate destination at Root would feed its own outputs into Sort
    // on the next run. There is no way to distinguish them from new imports.
    if out_dir == root && src_dir != root {
        return Err(FlowError::Other(
            "Full Pipeline cannot use the sorting root as a separate compression output; choose a subfolder or use in-place compression".into(),
        ));
    }
    // Validate explicitly configured paths before the first file is moved.
    // The default source and destination may be created by earlier stages.
    storage::validate_output(&mp4_dir)?;
    storage::validate_output(out_dir)?;
    if src_dir != mp4_dir {
        storage::validate_dir(src_dir)?;
    }
    if scan != out_dir && scan != mp4_dir {
        storage::validate_dir(scan)?;
    }
    let mut excluded = vec![src_dir, out_dir, scan];
    if let Some(p) = index_path.as_deref() {
        validate_target_for_scan(p, scan, cancel)?;
        excluded.push(p);
    }
    log(tx, "step 1: sort by extension");
    let (sorted, new_mp4) = sort_excluding(root, &excluded, dry_run, tx, cancel)?;
    check_cancel(cancel)?;

    log(tx, "step 2: filter low-quality videos in MP4 folder");
    // The real files in a preview still occupy their original locations.
    // Don't pretend we probed or encoded paths that only exist in the plan.
    let awaiting_sort = dry_run && new_mp4 > 0;
    if awaiting_sort {
        log(
            tx,
            "filter of newly sorted MP4 files deferred until the planned moves complete",
        );
    }
    let filtered = if occupied(&mp4_dir)? {
        // Exclude a separate export tree, but keep the compression input
        // eligible for Filter, including when it lives inside that tree.
        let output = (src_dir != out_dir).then_some(out_dir);
        let mut files = utils::iter_files(&mp4_dir, Scan::Filter, output.as_slice(), cancel)?;
        if out_dir != mp4_dir
            && out_dir.starts_with(&mp4_dir)
            && src_dir.starts_with(out_dir)
            && src_dir != out_dir
        {
            files.extend(utils::iter_files(src_dir, Scan::Filter, &[], cancel)?);
        }
        filter_files(&mp4_dir, files, dry_run, 3.0, tx, cancel)?
    } else {
        log(tx, "no existing MP4 folder to filter");
        0
    };
    check_cancel(cancel)?;

    log(
        tx,
        format!("step 3: compress mp4 (keep_original={keep_original})"),
    );
    let overlaps_mp4 = src_dir.starts_with(&mp4_dir) || mp4_dir.starts_with(src_dir);
    let deferred = dry_run && overlaps_mp4 && (awaiting_sort || filtered > 0);
    let processed = if deferred {
        log(
            tx,
            format!(
                "compression deferred until sorting and filtering complete: {} -> {}",
                src_dir.display(),
                out_dir.display()
            ),
        );
        None
    } else if occupied(src_dir)? {
        Some(compress_all_mp4(
            src_dir,
            out_dir,
            encoder,
            dry_run,
            keep_original,
            codec_mode,
            tx,
            cancel,
        )?)
    } else {
        log(tx, "no MP4 source files to compress");
        Some(0)
    };
    check_cancel(cancel)?;

    log(
        tx,
        format!("step 4: sync blake3 index on {}", scan.display()),
    );
    let indexed = if dry_run && (sorted > 0 || filtered > 0 || processed != Some(0)) {
        log(
            tx,
            "index of the resulting tree deferred until the planned operations complete",
        );
        None
    } else if occupied(scan)? {
        Some(sync_blake3_index(
            root,
            dry_run,
            index_path,
            index_scan_root.map(Path::to_path_buf),
            tx,
            cancel,
        )?)
    } else {
        log(tx, "no output directory produced, skipping index");
        Some(0)
    };
    check_cancel(cancel)?;
    let label = if dry_run { "plan" } else { "summary" };
    let filtered = if awaiting_sort {
        format!("{filtered} (+{new_mp4} pending inspection)")
    } else {
        filtered.to_string()
    };
    let processed = processed.map_or_else(|| "deferred".into(), |n| n.to_string());
    let indexed = indexed.map_or_else(|| "deferred".into(), |n| n.to_string());
    log(tx, format!("pipeline {label}: sorted={sorted} quarantined={filtered} processed={processed} indexed={indexed}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::{fs, os::unix::fs::symlink, sync::mpsc};

    fn directory() -> tempfile::TempDir {
        tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap()
    }

    fn encoder() -> EncoderConfig {
        EncoderConfig::SvtAv1 {
            preset: 8,
            crf: 30,
            cpu_limit: None,
            mp4_faststart: false,
            size_keep_ratio: 0.9,
        }
    }

    #[test]
    fn sort_reserves_colliding_names_and_preserves_all_copies() {
        let dir = directory();
        let root = dir.path();
        for sub in ["MP4", "A", "B", "MP4_C", "MP4_tiny", ".flow-recovery"] {
            fs::create_dir(root.join(sub)).unwrap();
            fs::write(root.join(sub).join("same.mp4"), b"copy").unwrap();
        }
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(sort_by_extension(root, true, &tx, &cancel).unwrap(), 2);
        let plan: Vec<_> = rx
            .try_iter()
            .filter_map(|msg| match msg {
                UiMessage::Log(s) if s.starts_with("would move:") => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(plan.len(), 2);
        for n in [1, 2] {
            let name = format!("same__{n}.mp4");
            assert!(plan[n - 1].ends_with(&name));
            assert!(!root.join("MP4").join(name).exists());
        }
        assert_eq!(sort_by_extension(root, false, &tx, &cancel).unwrap(), 2);
        assert_eq!(sort_by_extension(root, false, &tx, &cancel).unwrap(), 0);
        for name in [
            "MP4/same.mp4",
            "MP4/same__1.mp4",
            "MP4/same__2.mp4",
            "MP4_C/same.mp4",
            "MP4_tiny/same.mp4",
            ".flow-recovery/same.mp4",
        ] {
            assert_eq!(fs::read(root.join(name)).unwrap(), b"copy");
        }
    }

    #[test]
    fn sort_refuses_linked_destination_and_reports_partial_failure() {
        let dir = directory();
        let root = dir.path();
        let outside = directory();
        symlink(outside.path(), root.join("MP4")).unwrap();
        fs::write(root.join("original.mp4"), b"original").unwrap();
        fs::write(root.join("subtitle.srt"), b"subtitle").unwrap();
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let result = sort_by_extension(root, false, &tx, &cancel).unwrap_err();
        assert!(result
            .to_string()
            .contains("completed=1, skipped=0, failed=1"));
        assert!(root.join("original.mp4").is_file());
        assert!(!outside.path().join("original.mp4").exists());
        assert!(root.join("OTHER/subtitle.srt").is_file());
    }

    #[test]
    fn tagged_dry_run_never_creates_output() {
        let dir = directory();
        let root = dir.path();
        let out = root.join("custom");
        fs::write(root.join("x_av1.mp4"), b"x").unwrap();
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let run =
            |dry| compress_all_mp4(root, &out, &encoder(), dry, true, "non_av1", &tx, &cancel);
        assert_eq!(run(true).unwrap(), 1);
        assert!(!out.exists());
        assert_eq!(run(false).unwrap(), 1);
        assert_eq!(fs::read(out.join("x_av1.mp4")).unwrap(), b"x");
        assert!(root.join("x_av1.mp4").exists());
    }

    #[test]
    #[ignore = "requires FFmpeg with libsvtav1 and FFprobe"]
    fn tagged_retry_checks_only_the_matching_destination() {
        let dir = directory();
        let root = dir.path();
        let out = root.join("custom");
        let src = root.join("x_av1.mp4");
        sample(&src, &["-c:v", "libsvtav1", "-preset", "12"]);
        let run = |dry| {
            compress_all_mp4(
                root,
                &out,
                &encoder(),
                dry,
                true,
                "non_av1",
                &mpsc::channel().0,
                &Arc::default(),
            )
        };
        assert_eq!(run(false).unwrap(), 1);
        fs::write(out.join("other.mp4"), b"not media, must not be probed").unwrap();
        assert_eq!(run(false).unwrap(), 0);
        fs::write(out.join("x_av1.mp4"), b"x").unwrap();
        for dry in [true, false] {
            assert!(run(dry)
                .unwrap_err()
                .to_string()
                .contains("existing output conflict"));
        }
        assert!(root.join("x_av1.mp4").exists());
    }

    #[test]
    fn nested_tagged_files_stay_in_place_but_conflict_in_a_shared_output() {
        let dir = directory();
        let root = dir.path();
        for sub in ["A", "B"] {
            fs::create_dir(root.join(sub)).unwrap();
            fs::write(root.join(sub).join("clip_av1.mp4"), sub).unwrap();
        }
        let out = root.join("output");
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        for dry in [true, false] {
            let count =
                compress_all_mp4(root, root, &encoder(), dry, false, "non_av1", &tx, &cancel);
            assert_eq!(count.unwrap(), 0);
            let result =
                compress_all_mp4(root, &out, &encoder(), dry, false, "non_av1", &tx, &cancel);
            assert!(result.is_err());
        }
        for sub in ["A", "B"] {
            assert_eq!(
                fs::read_to_string(root.join(sub).join("clip_av1.mp4")).unwrap(),
                sub
            );
        }
        assert!(!out.exists());
    }

    #[test]
    fn hevc_only_never_transfers_tagged_inputs() {
        let dir = directory();
        let root = dir.path();
        let out = root.join("out");
        for name in ["clip_av1.mp4", "clip_oth.mp4", "clip_qtfail.mp4"] {
            fs::write(root.join(name), b"unchanged").unwrap();
        }
        for dry in [true, false] {
            let result = compress_all_mp4(
                root,
                &out,
                &encoder(),
                dry,
                false,
                "hevc_only",
                &mpsc::channel().0,
                &Arc::default(),
            );
            assert_eq!(result.unwrap(), 0);
        }
        assert!(!out.exists());
        assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    }

    fn sample(path: &Path, args: &[&str]) {
        let output = std::process::Command::new(utils::ffmpeg_bin())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x120:rate=8:duration=1",
            ])
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "requires FFmpeg with libsvtav1 and FFprobe"]
    fn nested_av1_moves_only_when_a_separate_output_is_selected() {
        let dir = directory();
        let root = dir.path();
        let day = root.join("day1");
        fs::create_dir(&day).unwrap();
        let src = day.join("room_temp_test.mp4");
        sample(&src, &["-c:v", "libsvtav1", "-preset", "12"]);
        let before = fs::read(&src).unwrap();
        let out = root.join("exports");
        let (tx, _) = mpsc::channel();
        let cancel = Arc::default();
        let run = |output: &Path, dry| {
            compress_all_mp4(
                root,
                output,
                &encoder(),
                dry,
                false,
                "non_av1",
                &tx,
                &cancel,
            )
            .unwrap()
        };
        for dry in [true, false] {
            assert_eq!(run(root, dry), 0);
            assert_eq!(fs::read(&src).unwrap(), before);
            assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        }
        assert_eq!(
            crate::preview::preview_all(root, &out, "/dev/dri/renderD128", true, &tx, &cancel)
                .unwrap(),
            1
        );
        assert_eq!(run(&out, true), 1);
        assert!(!out.exists());
        assert_eq!(fs::read(&src).unwrap(), before);
        assert_eq!(run(&out, false), 1);
        assert!(!src.exists());
        assert_eq!(
            fs::read(out.join("room_temp_test_av1.mp4")).unwrap(),
            before
        );
        assert_eq!(run(&out, false), 0);
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264, libsvtav1 and FFprobe"]
    fn recursive_in_place_encoding_keeps_same_named_companions_beside_their_sources() {
        let dir = directory();
        let root = dir.path();
        let folders = [root.join("A"), root.join("B/day")];
        for folder in &folders {
            fs::create_dir_all(folder).unwrap();
            sample(&folder.join("clip.mp4"), &["-c:v", "libx264"]);
        }
        let cfg = EncoderConfig::SvtAv1 {
            preset: 12,
            crf: 30,
            cpu_limit: Some(1),
            mp4_faststart: false,
            size_keep_ratio: 0.0,
        };
        let (tx, _) = mpsc::channel();
        let cancel = Arc::default();
        let run =
            |dry| compress_all_mp4(root, root, &cfg, dry, true, "non_av1", &tx, &cancel).unwrap();
        assert_eq!(run(true), 2);
        for folder in &folders {
            assert_eq!(fs::read_dir(folder).unwrap().count(), 1);
        }
        assert_eq!(run(false), 2);
        for folder in &folders {
            assert_eq!(
                fs::read(folder.join("clip_oth.mp4")).unwrap(),
                fs::read(folder.join("clip.mp4")).unwrap()
            );
        }
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
        assert_eq!(run(true), 0);
        assert_eq!(run(false), 0);
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264 and FFprobe"]
    fn conflicting_effective_outputs_stop_before_encoding() {
        let dir = directory();
        let root = dir.path();
        let out = root.join("out");
        let run = |dry| {
            compress_all_mp4(
                root,
                &out,
                &encoder(),
                dry,
                false,
                "non_av1",
                &mpsc::channel().0,
                &Arc::default(),
            )
        };
        for sub in ["A", "B"] {
            fs::create_dir(root.join(sub)).unwrap();
            sample(
                &root.join(sub).join("clip.mp4"),
                &["-map", "0:v:0", "-map", "0:v:0", "-c:v", "libx264"],
            );
        }
        // Both files force retention despite Keep Originals being off.
        for dry in [true, false] {
            assert!(run(dry).unwrap_err().to_string().contains("clip_av1.mp4"));
            assert!(!out.exists());
        }
        // A tagged transfer may also collide with another input's companion.
        fs::rename(root.join("B/clip.mp4"), root.join("B/clip_oth.mp4")).unwrap();
        for dry in [true, false] {
            assert!(run(dry).unwrap_err().to_string().contains("clip_oth.mp4"));
            assert!(!out.exists());
        }
    }

    #[test]
    #[ignore = "requires FFmpeg with libsvtav1 and FFprobe"]
    fn hevc_only_leaves_untagged_av1_in_place() {
        let dir = directory();
        let root = dir.path();
        let src = root.join("source.mp4");
        let out = root.join("out");
        sample(&src, &["-c:v", "libsvtav1", "-preset", "12"]);
        let before = fs::read(&src).unwrap();
        for dry in [true, false] {
            let count = compress_all_mp4(
                root,
                &out,
                &encoder(),
                dry,
                false,
                "hevc_only",
                &mpsc::channel().0,
                &Arc::default(),
            )
            .unwrap();
            assert_eq!(count, 0);
            assert_eq!(fs::read(&src).unwrap(), before);
            assert!(!out.exists());
        }
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264, AAC, libsvtav1 and FFprobe"]
    fn existing_media_conflicts_preserve_both_files_in_dry_run_and_live() {
        let dir = directory();
        let root = dir.path();
        let src = root.join("clip.mp4");
        let out = root.join("out");
        let dest = out.join("clip_av1.mp4");
        let preview = out.join("clip_tiny.mp4");
        let make = |rate| {
            sample(
                &src,
                &[
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1",
                    "-c:v",
                    "libx264",
                    "-crf",
                    "0",
                    "-c:a",
                    "aac",
                    "-b:a",
                    rate,
                ],
            )
        };
        make("64k");
        let (tx, _) = mpsc::channel();
        let cancel = Arc::default();
        let run =
            |dry| compress_all_mp4(root, &out, &encoder(), dry, true, "non_av1", &tx, &cancel);
        assert_eq!(run(false).unwrap(), 1);
        let encoded = fs::read(&dest).unwrap();
        assert_eq!(run(true).unwrap(), 0);
        assert_eq!(run(false).unwrap(), 0);

        make("128k");
        let original = fs::read(&src).unwrap();
        fs::write(&preview, &encoded).unwrap();
        for dry in [true, false] {
            let error = run(dry).unwrap_err().to_string();
            assert!(error.contains("audio track 1 bitrate mismatch"), "{error}");
            assert!(error.contains("clip_av1.mp4"), "{error}");
            let error = crate::preview::preview_all(root, &out, "", dry, &tx, &cancel)
                .unwrap_err()
                .to_string();
            assert!(error.contains("video codec mismatch"), "{error}");
            assert_eq!(fs::read(&preview).unwrap(), encoded);
            assert_eq!(fs::read(&dest).unwrap(), encoded);
            assert_eq!(fs::read(&src).unwrap(), original);
        }
        fs::write(&dest, b"x").unwrap();
        for dry in [true, false] {
            let error = run(dry).unwrap_err().to_string();
            assert!(error.contains("existing output conflict"), "{error}");
            assert_eq!(fs::read(&dest).unwrap(), b"x");
            assert_eq!(fs::read(&src).unwrap(), original);
        }
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264, libsvtav1 and FFprobe"]
    fn faststart_fallback_and_legacy_qtfail_are_idempotent() {
        let dir = directory();
        let root = dir.path();
        let src = root.join("clip.mp4");
        let out = root.join("out");
        sample(&src, &["-c:v", "libx264", "-movflags", "+faststart"]);
        let before = fs::read(&src).unwrap();
        let cfg = EncoderConfig::SvtAv1 {
            preset: 12,
            crf: 30,
            cpu_limit: Some(1),
            mp4_faststart: true,
            size_keep_ratio: 0.0,
        };
        let run = |dry| {
            compress_all_mp4(
                root,
                &out,
                &cfg,
                dry,
                true,
                "non_av1",
                &mpsc::channel().0,
                &Arc::default(),
            )
            .unwrap()
        };
        assert_eq!(run(false), 1);
        let kept = out.join("clip_oth.mp4");
        let old = out.join("clip_qtfail.mp4");
        assert_eq!(fs::read(&kept).unwrap(), before);
        assert!(!old.exists());
        assert_eq!(run(true), 0);
        assert_eq!(run(false), 0);
        fs::rename(kept, &old).unwrap();
        assert_eq!(run(true), 0);
        assert_eq!(run(false), 0);
        assert_eq!(fs::read(old).unwrap(), before);
        assert_eq!(fs::read(src).unwrap(), before);
        assert_eq!(fs::read_dir(out).unwrap().count(), 1);
    }

    #[test]
    fn preflight_and_batch_progress_do_not_count_unfinished_files() {
        let dir = directory();
        let root = dir.path();
        fs::write(root.join("a_av1.mp4"), b"one").unwrap();
        fs::write(root.join("b_av1.mp4"), b"two").unwrap();
        let (tx, rx) = mpsc::channel();
        compress_all_mp4(
            root,
            &root.join("out"),
            &encoder(),
            true,
            true,
            "non_av1",
            &tx,
            &Arc::default(),
        )
        .unwrap();
        let events: Vec<_> = rx
            .try_iter()
            .filter_map(|msg| match msg {
                UiMessage::Progress {
                    current,
                    total,
                    detail,
                } => Some((current, total, detail)),
                _ => None,
            })
            .collect();
        assert_eq!(
            events,
            [
                (0, 2, "Inspecting a_av1.mp4".to_string()),
                (1, 2, "Inspecting b_av1.mp4".to_string()),
                (0, 2, "compress".to_string()),
                (1, 2, "a_av1.mp4".to_string()),
                (2, 2, "b_av1.mp4".to_string()),
            ]
        );
    }

    #[test]
    fn separate_pipeline_output_at_sort_root_fails_before_any_move() {
        let dir = directory();
        let root = dir.path();
        let src = root.join("MP4");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("clip_av1.mp4"), b"source").unwrap();
        fs::write(root.join("clip_av1.mp4"), b"export").unwrap();
        fs::write(root.join("new.mp4"), b"import").unwrap();
        for keep in [true, false] {
            for dry in [true, false] {
                let result = full_pipeline(
                    root,
                    &encoder(),
                    dry,
                    keep,
                    "non_av1",
                    Some(&src),
                    Some(root),
                    None,
                    None,
                    &mpsc::channel().0,
                    &Arc::default(),
                );
                assert!(result.unwrap_err().to_string().contains("sorting root"));
                assert_eq!(fs::read(root.join("clip_av1.mp4")).unwrap(), b"export");
                assert_eq!(fs::read(root.join("new.mp4")).unwrap(), b"import");
                assert_eq!(fs::read_dir(&src).unwrap().count(), 1);
                assert_eq!(fs::read(src.join("clip_av1.mp4")).unwrap(), b"source");
            }
        }
    }

    #[test]
    #[ignore = "requires FFmpeg and FFprobe"]
    fn pipeline_filters_nested_inputs_before_compression_and_leaves_exports_alone() {
        for target in ["day", "day/exports", "exports", ""] {
            let dir = directory();
            let root = dir.path();
            let mp4 = root.join("MP4");
            let src = mp4.join("day/source");
            let out = if target.is_empty() {
                src.clone()
            } else {
                mp4.join(target)
            };
            fs::create_dir_all(&src).unwrap();
            fs::create_dir_all(&out).unwrap();
            let file = src.join("clip.mp4");
            sample(&file, &["-c:v", "mpeg4"]);
            let original = fs::read(&file).unwrap();
            if src != out {
                fs::write(out.join("export.mp4"), b"not an input").unwrap();
            }
            let (tx, rx) = mpsc::channel();
            let run = |dry| {
                full_pipeline(
                    root,
                    &encoder(),
                    dry,
                    true,
                    "non_av1",
                    Some(&src),
                    Some(&out),
                    Some(&out),
                    Some(out.join("catalog.b3")),
                    &tx,
                    &Arc::default(),
                )
            };
            run(true).unwrap();
            assert!(rx
                .try_iter()
                .any(|msg| matches!(msg,UiMessage::Log(line) if line.contains("quarantined=1"))));
            assert!(file.exists());
            assert!(!mp4.join(sorted_dirs::LOW).exists());
            run(false).unwrap();
            assert!(!file.exists());
            assert_eq!(
                fs::read(mp4.join(sorted_dirs::LOW).join("clip.mp4")).unwrap(),
                original
            );
            assert!(!out.join("clip_av1.mp4").exists());
            if src != out {
                assert_eq!(fs::read(out.join("export.mp4")).unwrap(), b"not an input");
            }
        }
    }

    #[test]
    fn first_pipeline_plan_defers_missing_outputs_and_excludes_custom_output() {
        let dir = directory();
        let root = dir.path();
        let out = root.join("deliverables");
        fs::write(root.join("new.mp4"), b"new").unwrap();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = || {
            full_pipeline(
                root,
                &encoder(),
                true,
                true,
                "non_av1",
                None,
                Some(&out),
                Some(&out),
                Some(out.join("deliverables.b3")),
                &tx,
                &cancel,
            )
        };
        plan().unwrap();
        assert!(!out.exists());
        assert!(!root.join("MP4").exists());
        assert!(rx
            .try_iter()
            .any(|m| matches!(m,UiMessage::Log(msg) if msg.contains("indexed=deferred"))));
        fs::create_dir(&out).unwrap();
        fs::write(out.join("old.mp4"), b"old").unwrap();
        plan().unwrap();
        assert!(!rx
            .try_iter()
            .any(|m| matches!(m,UiMessage::Log(msg) if msg.contains("old.mp4"))));
    }

    #[test]
    fn invalid_index_prevents_any_pipeline_moves() {
        let dir = directory();
        let root = dir.path();
        fs::write(root.join("new.mp4"), b"new").unwrap();
        let notes = root.join("notes.txt");
        fs::write(&notes, b"business records").unwrap();
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let result = full_pipeline(
            root,
            &encoder(),
            false,
            true,
            "non_av1",
            None,
            None,
            None,
            Some(notes.clone()),
            &tx,
            &cancel,
        );
        assert!(result.is_err());
        assert_eq!(fs::read(notes).unwrap(), b"business records");
        assert!(root.join("new.mp4").is_file());
        assert!(!root.join("MP4").exists());
    }

    #[test]
    fn cancellation_during_last_file_is_never_a_success() {
        let (tx, _) = mpsc::channel();
        let cancel = AtomicBool::new(false);
        let result = run_batch(
            "test",
            vec!["file".into()],
            false,
            &tx,
            &cancel,
            |_, _, _| Err(FlowError::Cancelled),
        );
        assert!(matches!(result, Err(FlowError::Cancelled)));
        let result = run_batch(
            "test",
            vec!["file".into()],
            false,
            &tx,
            &cancel,
            |_, _, _| {
                cancel.store(true, Ordering::Relaxed);
                Ok(false)
            },
        );
        assert!(matches!(result, Err(FlowError::Cancelled)));
    }
}
