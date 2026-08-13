use std::collections::HashMap;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use crate::messages::UiMessage;
use crate::utils;

static HASH_RE: OnceLock<regex::Regex> = OnceLock::new();

pub fn hash_file(file_path: &Path) -> Result<String, crate::error::FlowError> {
    let safe_path = utils::sanitize_cli_path(file_path);
    let output = Command::new(utils::b3sum_bin())
        .args(["--no-names", "--"])
        .arg(safe_path)
        .output()
        .map_err(|e| crate::error::FlowError::Other(format!("b3sum not found: {}", e)))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(crate::error::FlowError::Other(format!(
            "b3sum failed for {}: {}",
            file_path.display(),
            stderr.trim()
        )));
    }

    let hash = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if hash.len() != 64 {
        return Err(crate::error::FlowError::Other(format!(
            "unexpected hash length: {}",
            hash.len()
        )));
    }
    Ok(hash)
}

fn load_index(index_path: &Path) -> HashMap<String, String> {
    let mut entries = HashMap::new();
    let content = match fs::read_to_string(index_path) {
        Ok(c) => c,
        Err(_) => return entries,
    };

    let hash_re = HASH_RE.get_or_init(|| regex::Regex::new(r"^([0-9a-f]+)  +(.+)$").unwrap());

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(caps) = hash_re.captures(line) {
            let hash = caps[1].to_string();
            let path = caps[2].to_string();
            entries.insert(path, hash);
        }
    }
    entries
}

fn write_index(
    index_path: &Path,
    entries: &HashMap<String, String>,
) -> Result<(), crate::error::FlowError> {
    let mut sorted: Vec<_> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));

    // Write to a temp file in the same directory, then atomically rename it
    // into place, so a crash mid-write cannot leave a truncated index.
    let parent = index_path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| crate::error::FlowError::Other(format!("create temp index failed: {}", e)))?;

    for (path, hash) in &sorted {
        writeln!(tmp, "{}  {}", hash, path)
            .map_err(|e| crate::error::FlowError::Other(format!("write index failed: {}", e)))?;
    }
    tmp.flush()
        .map_err(|e| crate::error::FlowError::Other(format!("write index failed: {}", e)))?;
    tmp.as_file().sync_all().ok();

    tmp.persist(index_path)
        .map_err(|e| crate::error::FlowError::Other(format!("persist index failed: {}", e)))?;
    Ok(())
}

pub fn sync_blake3_index(
    root: &Path,
    dry_run: bool,
    index_path: Option<PathBuf>,
    scan_root: Option<PathBuf>,
    tx: &std::sync::mpsc::Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<usize, crate::error::FlowError> {
    let scan_root_path = scan_root.as_deref().unwrap_or(root);

    // Refuse to scan (or create) a missing directory: otherwise a typo in
    // the scan path silently produces an empty directory plus an empty index.
    if !scan_root_path.is_dir() {
        return Err(crate::error::FlowError::Other(format!(
            "scan directory does not exist: {}",
            scan_root_path.display()
        )));
    }

    let index_path = index_path.unwrap_or_else(|| {
        let name = scan_root_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        scan_root_path.join(format!("{}.b3", name))
    });

    if !dry_run && !index_path.exists() {
        if let Some(parent) = index_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| crate::error::FlowError::Other(format!("mkdir failed: {}", e)))?;
        }
        // Use create_new to avoid TOCTOU race with concurrent instances
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&index_path)
            .map_err(|e| crate::error::FlowError::Other(format!("create index failed: {}", e)))?;
    }

    let existing = load_index(&index_path);
    let mut current: HashMap<String, String> = HashMap::new();

    let mut skip_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(name) = index_path.file_name() {
        skip_names.insert(name.to_string_lossy().to_string());
    }

    let files = crate::utils::iter_files(
        scan_root_path,
        true,
        &std::collections::HashSet::new(),
        &skip_names,
    );

    let total = files.len() as u32;
    let mut would_index: u32 = 0;
    let mut indexed: u32 = 0;

    for (i, file_path) in files.iter().enumerate() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::error::FlowError::Cancelled);
        }

        let rel = file_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        let _ = tx.send(UiMessage::Progress {
            current: i as u32 + 1,
            total,
            detail: rel.clone(),
        });

        if let Some(cached_hash) = existing.get(&rel) {
            current.insert(rel.clone(), cached_hash.clone());
            if dry_run {
                let _ = tx.send(UiMessage::Log(format!("  ok: {}", rel)));
            }
            continue;
        }

        if dry_run {
            would_index += 1;
            let _ = tx.send(UiMessage::Log(format!(
                "  would index ({}): {}",
                would_index, rel
            )));
            continue;
        }

        let digest = hash_file(file_path)?;
        current.insert(rel.clone(), digest);
        indexed += 1;
        let _ = tx.send(UiMessage::Log(format!("  indexed ({}): {}", indexed, rel)));
    }

    if !dry_run {
        write_index(&index_path, &current)?;
        let _ = tx.send(UiMessage::Log(format!(
            "done: {} indexed, {} total",
            indexed,
            current.len()
        )));
    } else {
        let _ = tx.send(UiMessage::Log(format!(
            "done: {} would index, {} total files",
            would_index,
            files.len()
        )));
    }

    Ok(current.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("test.b3");
        let mut entries = HashMap::new();
        entries.insert("b.mp4".to_string(), "b".repeat(64));
        entries.insert("a.mp4".to_string(), "a".repeat(64));
        write_index(&index, &entries).unwrap();

        let loaded = load_index(&index);
        assert_eq!(loaded, entries);

        // Output is sorted by path (deterministic, b3sum -c friendly).
        let content = fs::read_to_string(&index).unwrap();
        let first = content.lines().next().unwrap();
        assert!(first.starts_with(&"a".repeat(64)));
        assert!(first.ends_with("a.mp4"));
    }

    #[test]
    fn write_index_replaces_existing_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("test.b3");
        fs::write(&index, "garbage").unwrap();

        let mut entries = HashMap::new();
        entries.insert("x.mp4".to_string(), "c".repeat(64));
        write_index(&index, &entries).unwrap();

        let loaded = load_index(&index);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("x.mp4").unwrap(), &"c".repeat(64));
        // Atomic persist: no leftover temp files in the directory.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn load_index_skips_malformed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("test.b3");
        fs::write(
            &index,
            format!(
                "{}  ok.mp4\nnot-a-hash-line\n\n{}  fine.mp4\n",
                "d".repeat(64),
                "e".repeat(64)
            ),
        )
        .unwrap();
        let loaded = load_index(&index);
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains_key("ok.mp4"));
        assert!(loaded.contains_key("fine.mp4"));
    }

    #[test]
    fn sync_index_refuses_missing_scan_dir() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let err = sync_blake3_index(&missing, false, None, None, &tx, &cancel).unwrap_err();
        assert!(err.to_string().contains("does not exist"));
        // It must not have created the directory as a side effect.
        assert!(!missing.exists());
    }
}
