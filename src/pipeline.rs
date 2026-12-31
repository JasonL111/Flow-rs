use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc::Sender, Arc};

use crate::compress::{compress_opened_mp4, should_compress_codec, EncoderConfig};
use crate::error::FlowError;
use crate::index::{sync_blake3_index, validate_target};
use crate::messages::UiMessage;
use crate::probe::{ffprobe_duration, ffprobe_video_codec};
use crate::process::check_cancel;
use crate::storage::{self, Source};
use crate::utils::{
    self, compressed_companion_path, existing_output, is_compressed_output, occupied,
    oth_companion_path, reserve_destination, sorted_dirs, Scan, VIDEO_EXTS,
};

fn log(tx: &Sender<UiMessage>, line: impl Into<String>) {
    let _ = tx.send(UiMessage::Log(line.into()));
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
    let total = u32::try_from(files.len())
        .map_err(|_| FlowError::Other("too many files in batch".into()))?;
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
    filter_excluding(root, &[], dry_run, threshold, tx, cancel)
}

fn filter_excluding(
    root: &Path,
    excluded: &[&Path],
    dry_run: bool,
    threshold: f64,
    tx: &Sender<UiMessage>,
    cancel: &AtomicBool,
) -> Result<u32, FlowError> {
    let mut files = utils::iter_files(root, Scan::Filter, excluded, cancel)?;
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
    // Companion and tagged outputs use a flat namespace. Refuse ambiguous
    // inputs up front rather than silently skipping the second recording.
    let mut names = HashSet::new();
    for path in &files {
        check_cancel(cancel)?;
        if (keep_original || is_compressed_output(path)) && !names.insert(path.file_name()) {
            return Err(FlowError::Other(format!(
                "multiple inputs share the same output name: {}",
                path.display()
            )));
        }
    }
    let mut transfers = Transfers::new(dry_run, tx, cancel);
    run_batch(
        "compress",
        files,
        dry_run,
        tx,
        cancel,
        |path, current, total| {
            let source = Source::open(path)?;
            if source.metadata().len() == 0 {
                return Err(FlowError::Other("empty input file".into()));
            }
            let tagged = is_compressed_output(path);
            let should_encode = if tagged {
                false
            } else {
                let codec = ffprobe_video_codec(&source.child_path(), cancel)?;
                source.check()?;
                let (encode, reason) = should_compress_codec(Some(&codec), codec_mode);
                if !encode && reason != "already av1" {
                    log(tx, format!("skipped: {} ({reason})", path.display()));
                    return Ok(false);
                }
                encode
            };
            check_cancel(cancel)?;
            let companion = compressed_companion_path(path, output_dir);
            if !should_encode {
                // Tagged files keep their names. Untagged AV1 files acquire the
                // normal suffix unless they are already in place and not copied.
                if path.parent() == Some(output_dir) && (tagged || !keep_original) {
                    log(tx, format!("already at destination: {}", path.display()));
                    return Ok(false);
                }
                let dest = if tagged {
                    output_dir.join(path.file_name().unwrap_or_default())
                } else {
                    companion
                };
                if transfers.reserved.contains(&dest) || existing_output(&dest)? {
                    if !tagged && !keep_original {
                        return transfers.move_into(&source, path, output_dir);
                    }
                    log(
                        tx,
                        format!(
                            "skipped: {} (destination exists: {})",
                            path.display(),
                            dest.display()
                        ),
                    );
                    return Ok(false);
                }
                transfers.reserved.insert(dest.clone());
                return transfers.transfer(&source, path, &dest, keep_original);
            }

            if keep_original {
                for dest in [&companion, &oth_companion_path(path, output_dir)] {
                    if transfers.reserved.contains(dest) || existing_output(dest)? {
                        log(
                            tx,
                            format!(
                                "skipped: {} (companion exists: {})",
                                path.display(),
                                dest.display()
                            ),
                        );
                        return Ok(false);
                    }
                }
            }
            let processed = compress_opened_mp4(
                &source,
                path,
                encoder,
                dry_run,
                output_dir,
                keep_original,
                current,
                total,
                tx,
                cancel,
            )?;
            if processed && dry_run && keep_original {
                // The size gate decides the suffix during a real encode.
                transfers.reserved.insert(companion);
            }
            Ok(processed)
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
        validate_target(p)?;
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
        filter_excluding(&mp4_dir, &[out_dir], dry_run, 3.0, tx, cancel)?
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
    fn tagged_dry_run_never_creates_output_and_retries_skip_existing() {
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
        fs::write(out.join("other.mp4"), b"not media, must not be probed").unwrap();
        assert_eq!(run(false).unwrap(), 0);
        assert!(root.join("x_av1.mp4").exists());
    }

    #[test]
    fn duplicate_companions_stop_before_a_partial_batch() {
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
            let result =
                compress_all_mp4(root, &out, &encoder(), dry, false, "non_av1", &tx, &cancel);
            assert!(result.is_err());
        }
        assert!(!out.exists());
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
