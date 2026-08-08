use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const VIDEO_EXTS: &[&str] = &[".mp4", ".mov", ".mkv", ".avi", ".webm", ".m4v", ".lrf", ".ts", ".mts"];

pub mod sorted_dirs {
    pub const MP4: &str = "MP4";
    pub const LRF: &str = "PREVIEW";
    pub const OTHER: &str = "OTHER";
    pub const LOW: &str = "LOW_QUALITY";
}

pub const INDEX_NAME: &str = ".b3";
pub const SIZE_KEEP_RATIO: f64 = 0.90;
pub const COMPRESSED_TAG: &str = "_av1";
pub const NOT_COMPRESSED_TAG: &str = "_oth";
pub const STORED_TAGS: &[&str] = &[COMPRESSED_TAG, NOT_COMPRESSED_TAG];

pub fn sanitize_cli_path(path: &Path) -> PathBuf {
    let s = path.as_os_str().to_string_lossy();
    if s.starts_with('-') {
        PathBuf::from(format!("./{}", s))
    } else {
        path.to_path_buf()
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut components = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if let Some(std::path::Component::Normal(_)) = components.last() {
                    components.pop();
                } else {
                    components.push(comp);
                }
            }
            std::path::Component::RootDir => {
                components.clear();
                components.push(comp);
            }
            _ => components.push(comp),
        }
    }
    if components.is_empty() {
        PathBuf::from(".")
    } else {
        components.iter().collect()
    }
}

pub fn is_forbidden_path(path: &Path) -> bool {
    let path = normalize_path(path);
    let path_str = path.to_string_lossy();
    for forbidden in FORBIDDEN_ROOTS {
        if path_str == *forbidden || path_str.starts_with(&format!("{}/", forbidden)) {
            return true;
        }
    }
    false
}

pub const FFMPEG_BIN: &str = "/usr/bin/ffmpeg";
pub const FFPROBE_BIN: &str = "/usr/bin/ffprobe";
pub const B3SUM_BIN: &str = "/usr/bin/b3sum";

use std::sync::OnceLock;

fn resolve_bin(preferred: &str, local: &str, cmd: &str) -> String {
    if std::path::Path::new(preferred).is_file() {
        return preferred.to_string();
    }
    if std::path::Path::new(local).is_file() {
        return local.to_string();
    }
    cmd.to_string()
}

static FFMPEG_PATH: OnceLock<String> = OnceLock::new();
static FFPROBE_PATH: OnceLock<String> = OnceLock::new();
static B3SUM_PATH: OnceLock<String> = OnceLock::new();

pub fn ffmpeg_bin() -> &'static str {
    FFMPEG_PATH.get_or_init(|| resolve_bin(FFMPEG_BIN, "/usr/local/bin/ffmpeg", "ffmpeg"))
}

pub fn ffprobe_bin() -> &'static str {
    FFPROBE_PATH.get_or_init(|| resolve_bin(FFPROBE_BIN, "/usr/local/bin/ffprobe", "ffprobe"))
}

pub fn b3sum_bin() -> &'static str {
    B3SUM_PATH.get_or_init(|| resolve_bin(B3SUM_BIN, "/usr/local/bin/b3sum", "b3sum"))
}

pub const FORBIDDEN_ROOTS: &[&str] = &[
    "/proc", "/sys", "/dev", "/etc", "/boot", "/usr", "/bin", "/sbin",
    "/lib", "/lib64", "/run", "/var", "/tmp", "/snap",
];

const SKIP_FILES: &[&str] = &[INDEX_NAME, "album_tui.py", "webui.py", "index.html", ".flow.lock"];

pub fn compressed_companion_path(source: &Path, output_dir: &Path) -> PathBuf {
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let ext = source.extension().unwrap_or_default().to_string_lossy();
    output_dir.join(format!("{}{}.{}", stem, COMPRESSED_TAG, ext))
}

pub fn oth_companion_path(source: &Path, output_dir: &Path) -> PathBuf {
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let ext = source.extension().unwrap_or_default().to_string_lossy();
    output_dir.join(format!("{}{}.{}", stem, NOT_COMPRESSED_TAG, ext))
}

pub fn is_compressed_output(file_path: &Path) -> bool {
    file_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .contains(COMPRESSED_TAG)
        || file_path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .contains(NOT_COMPRESSED_TAG)
}

pub fn resolve_path(path_str: &str) -> PathBuf {
    let path_str = if path_str.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            path_str.replacen("~", &home, 1)
        } else {
            path_str.to_string()
        }
    } else {
        path_str.to_string()
    };
    let path = PathBuf::from(&path_str);
    match path.canonicalize() {
        Ok(p) => p,
        Err(_) => normalize_path(&path),
    }
}

pub fn is_managed_path(path: &Path, root: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let Some(first) = rel.components().next() else {
        return false;
    };
    let part = first.as_os_str().to_string_lossy();
    part == sorted_dirs::MP4
        || part == sorted_dirs::LRF
        || part == sorted_dirs::OTHER
        || part == sorted_dirs::LOW
}

pub fn iter_files(
    root: &Path,
    include_managed: bool,
    skip_dirs: &HashSet<&str>,
    skip_names: &HashSet<String>,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut skip_set: HashSet<String> = skip_names.iter().cloned().collect();
    for s in SKIP_FILES {
        skip_set.insert(s.to_string());
    }
    walk_dir(root, root, include_managed, skip_dirs, &skip_set, &mut files);
    files
}

fn walk_dir(
    current: &Path,
    root: &Path,
    include_managed: bool,
    skip_dirs: &HashSet<&str>,
    skip_set: &HashSet<String>,
    files: &mut Vec<PathBuf>,
) {
    let entries = match fs::read_dir(current) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();

        if path.is_symlink() {
            continue;
        }

        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();

        if path.is_dir() {
            if skip_dirs.contains(name.as_str()) {
                continue;
            }
            if path != *root && !include_managed && is_managed_path(&path, root) {
                continue;
            }
            walk_dir(&path, root, include_managed, skip_dirs, skip_set, files);
        } else if path.is_file() {
            if skip_set.contains(&name) {
                continue;
            }
            if let Some(ext) = path.extension() {
                let ext = ext.to_string_lossy().to_lowercase();
                if ext == "log" || ext == "b3" {
                    continue;
                }
            }
            if !include_managed && is_managed_path(&path, root) {
                continue;
            }
            files.push(path);
        }
    }
}

pub fn unique_destination(dest_dir: &Path, src: &Path, create_dir: bool) -> PathBuf {
    if create_dir {
        let _ = fs::create_dir_all(dest_dir);
    }
    let candidate = dest_dir.join(src.file_name().unwrap_or_default());
    if !candidate.exists() {
        return candidate;
    }
    let stem = src.file_stem().unwrap_or_default().to_string_lossy();
    let ext = src.extension().unwrap_or_default().to_string_lossy();
    for i in 1..10_000u64 {
        let c = dest_dir.join(format!("{}__{}.{}", stem, i, ext));
        if !c.exists() {
            return c;
        }
    }
    // Fallback with timestamp
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    dest_dir.join(format!("{}__{}.{}", stem, ts, ext))
}

pub fn verify_same_file(file_path: &Path, original_dev: u64, original_ino: u64) -> bool {
    if file_path.is_symlink() {
        return false;
    }
    match fs::metadata(file_path) {
        Ok(meta) => {
            use std::os::unix::fs::MetadataExt;
            meta.dev() == original_dev && meta.ino() == original_ino
        }
        Err(_) => false,
    }
}

pub fn move_file(src: &Path, dst_dir: &Path, b3sum_available: bool) -> Result<PathBuf, crate::error::FlowError> {
    fs::create_dir_all(dst_dir).map_err(|e| crate::error::FlowError::Other(format!("mkdir failed: {}", e)))?;

    let exact = dst_dir.join(src.file_name().unwrap_or_default());
    if !exact.exists() {
        fs::rename(src, &exact).map_err(|e| crate::error::FlowError::Other(format!("rename failed: {}", e)))?;
        return Ok(exact);
    }

    if b3sum_available {
        if let Some(dup) = find_duplicate(dst_dir, src) {
            fs::remove_file(src).map_err(|e| crate::error::FlowError::Other(format!("remove failed: {}", e)))?;
            return Ok(dup);
        }
    }

    let final_path = unique_destination(dst_dir, src, false);
    fs::rename(src, &final_path).map_err(|e| crate::error::FlowError::Other(format!("rename failed: {}", e)))?;
    Ok(final_path)
}

fn find_duplicate(dst_dir: &Path, src: &Path) -> Option<PathBuf> {
    let src_size = fs::metadata(src).ok()?.len();
    let mut src_hash: Option<String> = None;

    let entries = fs::read_dir(dst_dir).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path();
        if !candidate.is_file() {
            continue;
        }
        let name = candidate.file_name().unwrap_or_default().to_string_lossy();
        if name.contains(INDEX_NAME) {
            continue;
        }
        let name_str: &str = &name;
        if SKIP_FILES.contains(&name_str) {
            continue;
        }
        if candidate == src {
            continue;
        }
        if fs::metadata(&candidate).map(|m| m.len()).unwrap_or(0) != src_size {
            continue;
        }
        if src_hash.is_none() {
            if src.is_symlink() {
                return None;
            }
            src_hash = super::index::hash_file(src).ok();
            src_hash.as_ref()?;
            // recheck size after hashing
            if fs::metadata(src).map(|m| m.len()).unwrap_or(0) != src_size {
                return None;
            }
        }
        if let (Some(ref hash), Ok(cand_hash)) = (&src_hash, super::index::hash_file(&candidate)) {
            if *hash == cand_hash {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn validate_path(path_str: &str, allowed_root: &Path) -> Result<PathBuf, crate::error::FlowError> {
    let path = resolve_path(path_str);
    let allowed = allowed_root
        .canonicalize()
        .map_err(|e| crate::error::FlowError::Other(format!("cannot resolve root: {}", e)))?;
    let resolved = path
        .canonicalize()
        .map_err(|e| crate::error::FlowError::Other(format!("cannot resolve path: {}", e)))?;
    resolved
        .strip_prefix(&allowed)
        .map_err(|_| {
            crate::error::FlowError::Other(format!(
                "path '{}' outside root '{}'",
                resolved.display(),
                allowed.display()
            ))
        })?;
    Ok(resolved)
}

pub fn validate_device(device: &str) -> Result<(), crate::error::FlowError> {
    let re = regex::Regex::new(r"^/dev/dri/renderD\d+$").unwrap();
    if !re.is_match(device) {
        return Err(crate::error::FlowError::Other(format!(
            "invalid device '{}'; must match /dev/dri/renderD<N>",
            device
        )));
    }
    Ok(())
}
