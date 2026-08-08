use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::compress::{compress_mp4, should_compress_codec, EncoderConfig};
use crate::index::sync_blake3_index;
use crate::messages::UiMessage;
use crate::probe::{ffprobe_duration, ffprobe_video_codec};
use crate::utils::{
    self, compressed_companion_path, is_compressed_output, oth_companion_path, sorted_dirs,
    unique_destination, VIDEO_EXTS,
};

pub fn sort_by_extension(
    root: &Path,
    dry_run: bool,
    tx: &std::sync::mpsc::Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<u32, crate::error::FlowError> {
    let files = utils::iter_files(root, false, &HashSet::new(), &HashSet::new());
    let total = files.len() as u32;
    let mut moved: u32 = 0;

    for (idx, file_path) in files.iter().enumerate() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::error::FlowError::Cancelled);
        }

        let ext = file_path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let dst_dir = match ext.as_str() {
            "mp4" => root.join(sorted_dirs::MP4),
            "lrf" => root.join(sorted_dirs::LRF),
            _ => root.join(sorted_dirs::OTHER),
        };

        let new_path = unique_destination(&dst_dir, file_path, !dry_run);

        if dry_run {
            let _ = tx.send(UiMessage::Log(format!(
                "would move: {} -> {}",
                file_path.display(),
                new_path.display()
            )));
            moved += 1;
        } else {
            match utils::move_file(file_path, &dst_dir, true) {
                Ok(p) => {
                    let _ = tx.send(UiMessage::Log(format!(
                        "moved: {} -> {}",
                        file_path.display(),
                        p.display()
                    )));
                    moved += 1;
                }
                Err(e) => {
                    let _ = tx.send(UiMessage::Log(format!(
                        "failed to move: {} ({})",
                        file_path.display(),
                        e
                    )));
                }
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

    Ok(moved)
}

pub fn filter_low_quality_videos(
    root: &Path,
    dry_run: bool,
    threshold: f64,
    tx: &std::sync::mpsc::Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<u32, crate::error::FlowError> {
    let mut skip_dirs = HashSet::new();
    skip_dirs.insert(sorted_dirs::LOW);
    // PREVIEW clips are short previews by definition; they are not
    // low-quality candidates and must not be mass-quarantined.
    skip_dirs.insert(sorted_dirs::LRF);

    let files = utils::iter_files(root, true, &skip_dirs, &HashSet::new());
    let dst_dir = root.join(sorted_dirs::LOW);
    let total = files.len() as u32;
    let mut quarantined: u32 = 0;

    for (idx, file_path) in files.iter().enumerate() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::error::FlowError::Cancelled);
        }

        let ext = file_path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();

        let check = VIDEO_EXTS
            .iter()
            .any(|e| format!(".{}", ext) == *e || format!(".{}", ext).eq_ignore_ascii_case(e));
        if !check {
            let _ = tx.send(UiMessage::Progress {
                current: idx as u32 + 1,
                total,
                detail: file_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
            });
            continue;
        }

        let duration = ffprobe_duration(file_path);

        if let Some(d) = duration {
            if d <= threshold {
                let new_path = unique_destination(&dst_dir, file_path, !dry_run);
                let reason = format!("duration={:.3}s", d);

                if dry_run {
                    let _ = tx.send(UiMessage::Log(format!(
                        "would quarantine: {} -> {} ({})",
                        file_path.display(),
                        new_path.display(),
                        reason
                    )));
                } else {
                    match utils::move_file(file_path, &dst_dir, true) {
                        Ok(p) => {
                            let _ = tx.send(UiMessage::Log(format!(
                                "quarantined: {} -> {} ({})",
                                file_path.display(),
                                p.display(),
                                reason
                            )));
                        }
                        Err(e) => {
                            let _ = tx.send(UiMessage::Log(format!(
                                "failed to quarantine: {} ({})",
                                file_path.display(),
                                e
                            )));
                        }
                    }
                }
                quarantined += 1;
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

    Ok(quarantined)
}


#[allow(clippy::too_many_arguments)]
pub fn compress_all_mp4(
    source_dir: &Path,
    output_dir: &Path,
    encoder: &EncoderConfig,
    dry_run: bool,
    keep_original: bool,
    codec_mode: &str,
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

    // ------------------------------------------------------------
    // Scan source directory
    // ------------------------------------------------------------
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

        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();

        // Skip temporary encoding files
        if stem.contains("_temp_") {
            continue;
        }

        // Skip LOW_QUALITY directory
        if path
            .components()
            .any(|c| c.as_os_str().to_string_lossy() == sorted_dirs::LOW)
        {
            continue;
        }

        // IMPORTANT:
        // Do NOT skip _av1 / _oth files here.
        // They are handled below and copied directly to output_dir.
        files.push(path.to_path_buf());
    }

    let total = files.len() as u32;
    let mut count: u32 = 0;

    // ------------------------------------------------------------
    // Process files
    // ------------------------------------------------------------
    for (idx, file_path) in files.iter().enumerate() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::error::FlowError::Cancelled);
        }

        // --------------------------------------------------------
        // Already processed files:
        //
        // xxx_av1.mp4
        // xxx_oth.mp4
        //
        // Do not probe or encode them.
        // Copy directly to destination.
        // --------------------------------------------------------
        if is_compressed_output(file_path) {
            let src_parent = file_path
                .parent()
                .unwrap_or(Path::new("."));

            // Source and destination are already the same directory.
            if output_dir == src_parent {
                let _ = tx.send(UiMessage::Log(format!(
                    "already at destination: {}",
                    file_path.display()
                )));
            } else {
                fs::create_dir_all(output_dir).map_err(|e| {
                    crate::error::FlowError::Other(format!(
                        "mkdir failed: {}",
                        e
                    ))
                })?;

                let dst = output_dir.join(
                    file_path
                        .file_name()
                        .unwrap_or_default()
                );

                // Never overwrite an existing tagged file.
                if dst.exists() {
                    let _ = tx.send(UiMessage::Log(format!(
                        "skipped copy: {} (destination exists: {})",
                        file_path.display(),
                        dst.display()
                    )));
                } else if dry_run {
                    count += 1;

                    let _ = tx.send(UiMessage::Log(format!(
                        "would {} tagged file: {} -> {}",
                        if keep_original { "copy" } else { "move" },
                        file_path.display(),
                        dst.display()
                    )));
                } else if keep_original {
                    match fs::copy(file_path, &dst) {
                        Ok(_) => {
                            count += 1;

                            let _ = tx.send(UiMessage::Log(format!(
                                "copied tagged file: {} -> {}",
                                file_path.display(),
                                dst.display()
                            )));
                        }

                        Err(e) => {
                            let _ = tx.send(UiMessage::Log(format!(
                                "failed to copy tagged file: {} -> {} ({})",
                                file_path.display(),
                                dst.display(),
                                e
                            )));
                        }
                    }
                } else {
                    // keep_original=false: move instead of copy, aligned with
                    // untagged already-av1 files, so no source is left behind.
                    match utils::rename_no_overwrite(file_path, &dst) {
                        Ok(()) => {
                            count += 1;

                            let _ = tx.send(UiMessage::Log(format!(
                                "moved tagged file: {} -> {}",
                                file_path.display(),
                                dst.display()
                            )));
                        }

                        Err(e) => {
                            let _ = tx.send(UiMessage::Log(format!(
                                "failed to move tagged file: {} -> {} ({})",
                                file_path.display(),
                                dst.display(),
                                e
                            )));
                        }
                    }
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

            continue;
        }

        // --------------------------------------------------------
        // Normal MP4:
        // detect codec and decide whether it needs compression.
        // --------------------------------------------------------
        let codec = ffprobe_video_codec(file_path);

        let (should_run, reason) =
            should_compress_codec(codec.as_deref(), codec_mode);

        // --------------------------------------------------------
        // Codec does not require compression
        // --------------------------------------------------------
        if !should_run {
            // Already AV1, but filename does not yet contain _av1.
            if reason == "already av1" {
                if keep_original {
                    let dst =
                        compressed_companion_path(file_path, output_dir);

                    if dst.exists() {
                        let _ = tx.send(UiMessage::Log(format!(
                            "skipped: {} (companion exists: {})",
                            file_path.display(),
                            dst.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                        )));
                    } else if dry_run {
                        let _ = tx.send(UiMessage::Log(format!(
                            "would copy (already av1): {} -> {}",
                            file_path.display(),
                            dst.display()
                        )));
                    } else {
                        fs::create_dir_all(
                            dst.parent().unwrap_or(output_dir)
                        )
                        .ok();

                        if let Err(e) = fs::copy(file_path, &dst) {
                            let _ = tx.send(UiMessage::Log(format!(
                                "failed to copy (already av1): {} -> {} ({})",
                                file_path.display(),
                                dst.display(),
                                e
                            )));
                        } else {
                            let _ = tx.send(UiMessage::Log(format!(
                                "copied (already av1): {} -> {}",
                                file_path.display(),
                                dst.display()
                            )));
                        }
                    }
                } else if output_dir
                    != file_path.parent().unwrap_or(Path::new("."))
                {
                    let dst =
                        compressed_companion_path(file_path, output_dir);

                    if dry_run {
                        let _ = tx.send(UiMessage::Log(format!(
                            "would move (already av1): {} -> {}",
                            file_path.display(),
                            dst.display()
                        )));
                    } else {
                        fs::create_dir_all(
                            dst.parent().unwrap_or(output_dir)
                        )
                        .ok();

                        let new_path = if dst.exists() {
                            unique_destination(
                                output_dir,
                                file_path,
                                false,
                            )
                        } else {
                            dst
                        };

                        if let Err(e) =
                            utils::rename_no_overwrite(file_path, &new_path)
                        {
                            let _ = tx.send(UiMessage::Log(format!(
                                "failed to move (already av1): {} -> {} ({})",
                                file_path.display(),
                                new_path.display(),
                                e
                            )));
                        } else {
                            let _ = tx.send(UiMessage::Log(format!(
                                "moved (already av1): {} -> {}",
                                file_path.display(),
                                new_path.display()
                            )));
                        }
                    }
                } else {
                    let _ = tx.send(UiMessage::Log(format!(
                        "skipped: {} (already av1, in-place)",
                        file_path.display()
                    )));

                    let _ = tx.send(UiMessage::Progress {
                        current: idx as u32 + 1,
                        total,
                        detail: file_path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string(),
                    });

                    continue;
                }

                count += 1;

                let _ = tx.send(UiMessage::Progress {
                    current: idx as u32 + 1,
                    total,
                    detail: file_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                });

                continue;
            }

            // Other codec skip reason
            let _ = tx.send(UiMessage::Log(format!(
                "skipped: {} ({})",
                file_path.display(),
                if reason.is_empty() {
                    "no match"
                } else {
                    &reason
                }
            )));

            let _ = tx.send(UiMessage::Progress {
                current: idx as u32 + 1,
                total,
                detail: file_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
            });

            continue;
        }

        // --------------------------------------------------------
        // If keeping originals, check whether a companion output
        // already exists.
        // --------------------------------------------------------
        if keep_original {
            let companion =
                compressed_companion_path(file_path, output_dir);

            if companion.exists() {
                let _ = tx.send(UiMessage::Log(format!(
                    "skipped: {} (companion exists: {})",
                    file_path.display(),
                    companion
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                )));

                let _ = tx.send(UiMessage::Progress {
                    current: idx as u32 + 1,
                    total,
                    detail: file_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                });

                continue;
            }

            let oth =
                oth_companion_path(file_path, output_dir);

            if oth.exists() {
                let _ = tx.send(UiMessage::Log(format!(
                    "skipped: {} (companion exists: {})",
                    file_path.display(),
                    oth.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                )));

                let _ = tx.send(UiMessage::Progress {
                    current: idx as u32 + 1,
                    total,
                    detail: file_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                });

                continue;
            }
        }

        // --------------------------------------------------------
        // Compress normal MP4
        // --------------------------------------------------------
        match compress_mp4(
            file_path,
            encoder,
            dry_run,
            output_dir,
            keep_original,
            idx as u32 + 1,
            total,
            tx,
            cancel,
        ) {
            Ok(true) => {
                count += 1;
            }

            Ok(false) => {}

            Err(e) => {
                let _ = tx.send(UiMessage::Log(format!(
                    "compress error: {} ({})",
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
    tx: &std::sync::mpsc::Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), crate::error::FlowError> {
    let mp4_dir = root.join(sorted_dirs::MP4);
    let src_dir = compress_source.unwrap_or(&mp4_dir);
    let out_dir = compress_output.unwrap_or(src_dir);

    let _ = tx.send(UiMessage::Log("step 1: sort by extension".into()));
    let sorted_total = sort_by_extension(root, dry_run, tx, cancel)?;
    let _ = tx.send(UiMessage::Log(format!(
        "=== sorted {} files ===",
        sorted_total
    )));

    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(crate::error::FlowError::Cancelled);
    }

    let _ = tx.send(UiMessage::Log(
        "step 2: filter low-quality videos in MP4 folder".into(),
    ));
    let quarantined_total = filter_low_quality_videos(&mp4_dir, dry_run, 3.0, tx, cancel)?;
    let _ = tx.send(UiMessage::Log(format!(
        "=== quarantined {} files ===",
        quarantined_total
    )));

    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(crate::error::FlowError::Cancelled);
    }

    let _ = tx.send(UiMessage::Log(format!(
        "step 3: compress mp4 (keep_original={})",
        keep_original
    )));
    let compressed_total = compress_all_mp4(
        src_dir, out_dir, encoder, dry_run, keep_original, codec_mode, tx, cancel,
    )?;
    let _ = tx.send(UiMessage::Log(format!(
        "=== compressed {} files ===",
        compressed_total
    )));

    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(crate::error::FlowError::Cancelled);
    }

    let scan_desc = index_scan_root
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| root.display().to_string());
    let _ = tx.send(UiMessage::Log(format!(
        "step 4: sync blake3 index on {}",
        scan_desc
    )));
    let indexed_total = sync_blake3_index(
        root,
        dry_run,
        index_path,
        index_scan_root.map(|p| p.to_path_buf()),
        tx,
        cancel,
    )?;
    let _ = tx.send(UiMessage::Log(format!(
        "=== indexed {} entries ===",
        indexed_total
    )));

    let _ = tx.send(UiMessage::Log(format!(
        "=== pipeline summary: sorted={} quarantined={} compressed={} indexed={} ===",
        sorted_total, quarantined_total, compressed_total, indexed_total
    )));

    Ok(())
}
