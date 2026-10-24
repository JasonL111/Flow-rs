use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const VIDEO_EXTS: &[&str] = &[
    ".mp4", ".mov", ".mkv", ".avi", ".webm", ".m4v", ".lrf", ".ts", ".mts",
];

pub mod sorted_dirs {
    pub const MP4: &str = "MP4";
    pub const LRF: &str = "PREVIEW";
    pub const OTHER: &str = "OTHER";
    pub const LOW: &str = "LOW_QUALITY";
}

pub const INDEX_NAME: &str = ".b3";
pub const DEFAULT_SIZE_KEEP_RATIO: f64 = 0.90;
pub const COMPRESSED_TAG: &str = "_av1";
pub const NOT_COMPRESSED_TAG: &str = "_oth";
pub const QTF_FAIL_TAG: &str = "_qtfail";
pub const TINY_TAG: &str = "_tiny";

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
    // The filesystem root itself matches no FORBIDDEN_ROOTS entry
    // ("/" != "/proc" and "/" does not start with "/proc/"), but operating
    // on it would be catastrophic, so refuse it explicitly.
    if path == Path::new("/") {
        return true;
    }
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
pub const QT_FASTSTART_BIN: &str = "/usr/bin/qt-faststart";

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
static QT_FASTSTART_PATH: OnceLock<String> = OnceLock::new();

pub fn ffmpeg_bin() -> &'static str {
    FFMPEG_PATH.get_or_init(|| resolve_bin(FFMPEG_BIN, "/usr/local/bin/ffmpeg", "ffmpeg"))
}

pub fn ffprobe_bin() -> &'static str {
    FFPROBE_PATH.get_or_init(|| resolve_bin(FFPROBE_BIN, "/usr/local/bin/ffprobe", "ffprobe"))
}

pub fn b3sum_bin() -> &'static str {
    B3SUM_PATH.get_or_init(|| resolve_bin(B3SUM_BIN, "/usr/local/bin/b3sum", "b3sum"))
}

pub fn qt_faststart_bin() -> &'static str {
    QT_FASTSTART_PATH.get_or_init(|| {
        resolve_bin(
            QT_FASTSTART_BIN,
            "/usr/local/bin/qt-faststart",
            "qt-faststart",
        )
    })
}

pub const FORBIDDEN_ROOTS: &[&str] = &[
    "/proc", "/sys", "/dev", "/etc", "/boot", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/run",
    "/var", "/tmp", "/snap",
];

const SKIP_FILES: &[&str] = &[
    INDEX_NAME,
    "album_tui.py",
    "webui.py",
    "index.html",
    ".flow.lock",
];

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

pub fn qtfail_companion_path(source: &Path, output_dir: &Path) -> PathBuf {
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let ext = source.extension().unwrap_or_default().to_string_lossy();
    output_dir.join(format!("{}{}.{}", stem, QTF_FAIL_TAG, ext))
}

pub fn tiny_companion_path(source: &Path, output_dir: &Path) -> PathBuf {
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let ext = source.extension().unwrap_or_default().to_string_lossy();
    output_dir.join(format!("{}{}.{}", stem, TINY_TAG, ext))
}

pub(crate) fn restore_timestamps(path: &Path, atime_ns: i64, mtime_ns: i64) {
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

pub(crate) fn verify_duration(src_duration: Option<f64>, dst: &Path) -> (bool, Option<f64>) {
    let Some(src_dur) = src_duration else {
        return (true, None);
    };
    if src_dur <= 0.0 {
        return (true, None);
    }

    let Some(dst_dur) = crate::probe::ffprobe_duration(dst) else {
        return (false, None);
    };
    if dst_dur <= 0.0 {
        return (false, None);
    }

    let drift = (src_dur - dst_dur).abs();
    let allowed = 2.0f64.max(src_dur * 0.02);
    (drift <= allowed, Some(dst_dur))
}

pub(crate) fn ffmpeg_total_us(duration: Option<f64>) -> u64 {
    if let Some(d) = duration {
        if d > 0.0 {
            return (d * 1_000_000.0) as u64;
        }
    }
    0
}

pub fn is_compressed_output(file_path: &Path) -> bool {
    // Match the tag only as a stem suffix (companion files are named
    // "{stem}_av1.mp4"), so files that merely contain the substring in
    // the middle (e.g. "my_av1_party.mp4") are not mistaken for output.
    let stem = file_path.file_stem().unwrap_or_default().to_string_lossy();
    stem.ends_with(COMPRESSED_TAG)
        || stem.ends_with(NOT_COMPRESSED_TAG)
        || stem.ends_with(QTF_FAIL_TAG)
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
    walk_dir(
        root,
        root,
        include_managed,
        skip_dirs,
        &skip_set,
        &mut files,
    );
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

        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        if path.is_dir() {
            if skip_dirs.contains(name.as_str()) {
                continue;
            }
            // Prune forbidden subtrees (defense in depth: e.g. /proc, /sys)
            // even if the root itself was allowed through.
            if is_forbidden_path(&path) {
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

/// Rename `src` to `dst` without ever overwriting an existing `dst`.
///
/// `fs::rename` on Unix silently replaces an existing destination, which
/// makes the usual "check exists() then rename" pattern racy. link(2) is
/// used instead: it fails with EEXIST if `dst` already exists, so claiming
/// the destination name is atomic. Unlinking the source then completes the
/// move. Like rename(2), this requires both paths to be on the same
/// filesystem (all call sites move within one root/output tree).
pub fn rename_no_overwrite(src: &Path, dst: &Path) -> Result<(), crate::error::FlowError> {
    fs::hard_link(src, dst).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            crate::error::FlowError::Other(format!("destination already exists: {}", dst.display()))
        } else {
            crate::error::FlowError::Other(format!("rename failed: {}", e))
        }
    })?;
    fs::remove_file(src)
        .map_err(|e| crate::error::FlowError::Other(format!("remove source failed: {}", e)))?;
    Ok(())
}

pub fn move_file(
    src: &Path,
    dst_dir: &Path,
    b3sum_available: bool,
) -> Result<PathBuf, crate::error::FlowError> {
    fs::create_dir_all(dst_dir)
        .map_err(|e| crate::error::FlowError::Other(format!("mkdir failed: {}", e)))?;

    let exact = dst_dir.join(src.file_name().unwrap_or_default());
    if !exact.exists() {
        rename_no_overwrite(src, &exact)?;
        return Ok(exact);
    }

    if b3sum_available {
        if let Some(dup) = find_duplicate(dst_dir, src) {
            fs::remove_file(src)
                .map_err(|e| crate::error::FlowError::Other(format!("remove failed: {}", e)))?;
            return Ok(dup);
        }
    }

    let final_path = unique_destination(dst_dir, src, false);
    rename_no_overwrite(src, &final_path)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_collapses_dot_segments() {
        assert_eq!(
            normalize_path(Path::new("/a/b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(
            normalize_path(Path::new("/usr/../proc")),
            PathBuf::from("/proc")
        );
        assert_eq!(normalize_path(Path::new("./x/./y")), PathBuf::from("x/y"));
        assert_eq!(normalize_path(Path::new("")), PathBuf::from("."));
    }

    #[test]
    fn forbidden_path_catches_root_and_system_dirs() {
        assert!(is_forbidden_path(Path::new("/")));
        assert!(is_forbidden_path(Path::new("//")));
        assert!(is_forbidden_path(Path::new("/proc")));
        assert!(is_forbidden_path(Path::new("/proc/1/status")));
        assert!(is_forbidden_path(Path::new("/usr/../proc")));
        assert!(is_forbidden_path(Path::new("/tmp/x")));
    }

    #[test]
    fn forbidden_path_allows_user_dirs() {
        assert!(!is_forbidden_path(Path::new("/data")));
        assert!(!is_forbidden_path(Path::new("/mnt/disk1")));
        assert!(!is_forbidden_path(Path::new("/home/jay/videos")));
        assert!(!is_forbidden_path(Path::new("relative/dir")));
        assert!(!is_forbidden_path(Path::new(".")));
    }

    #[test]
    fn compressed_output_matches_suffix_only() {
        assert!(is_compressed_output(Path::new("/x/video_av1.mp4")));
        assert!(is_compressed_output(Path::new("/x/video_oth.mkv")));
        assert!(is_compressed_output(Path::new("/x/video_qtfail.mp4")));
        assert!(!is_compressed_output(Path::new("/x/my_av1_party.mp4")));
        assert!(!is_compressed_output(Path::new("/x/av1_notes.mp4")));
        assert!(!is_compressed_output(Path::new("/x/video.mp4")));
    }

    #[test]
    fn managed_path_detects_sorted_dirs() {
        let root = Path::new("/data/root");
        assert!(is_managed_path(Path::new("/data/root/MP4/a.mp4"), root));
        assert!(is_managed_path(Path::new("/data/root/PREVIEW/a.lrf"), root));
        assert!(is_managed_path(
            Path::new("/data/root/LOW_QUALITY/a.mp4"),
            root
        ));
        assert!(!is_managed_path(Path::new("/data/root/random/a.mp4"), root));
        assert!(!is_managed_path(Path::new("/elsewhere/MP4/a.mp4"), root));
    }

    #[test]
    fn unique_destination_picks_free_name() {
        let dir = tempfile::tempdir().unwrap();
        let src = Path::new("/video.mp4");
        let first = unique_destination(dir.path(), src, false);
        assert_eq!(first, dir.path().join("video.mp4"));
        fs::write(&first, b"x").unwrap();
        let second = unique_destination(dir.path(), src, false);
        assert_eq!(second, dir.path().join("video__1.mp4"));
    }

    #[test]
    fn rename_no_overwrite_moves_and_never_clobbers() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.bin");
        let dst = dir.path().join("b.bin");
        fs::write(&src, b"new").unwrap();
        rename_no_overwrite(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"new");

        // Existing destination must survive; source must stay put.
        let src2 = dir.path().join("c.bin");
        fs::write(&src2, b"incoming").unwrap();
        let err = rename_no_overwrite(&src2, &dst).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(fs::read(&dst).unwrap(), b"new");
        assert_eq!(fs::read(&src2).unwrap(), b"incoming");
    }

    #[test]
    fn move_file_moves_and_deduplicates_names() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        fs::create_dir_all(&src_dir).unwrap();

        let f1 = src_dir.join("v.mp4");
        fs::write(&f1, b"aaa").unwrap();
        let moved = move_file(&f1, &dst_dir, false).unwrap();
        assert_eq!(moved, dst_dir.join("v.mp4"));
        assert!(!f1.exists());

        // Name clash with different content (b3sum disabled): renamed to __1,
        // the pre-existing file is never overwritten.
        let f2 = src_dir.join("v.mp4");
        fs::write(&f2, b"bbb").unwrap();
        let moved2 = move_file(&f2, &dst_dir, false).unwrap();
        assert_eq!(moved2, dst_dir.join("v__1.mp4"));
        assert_eq!(fs::read(dst_dir.join("v.mp4")).unwrap(), b"aaa");
        assert_eq!(fs::read(&moved2).unwrap(), b"bbb");
    }

    #[test]
    fn iter_files_respects_managed_dirs_and_extensions() {
        // Cannot use the system temp dir here: /tmp is on the forbidden
        // list, and walk_dir prunes forbidden subtrees while descending.
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&base).unwrap();
        let dir = tempfile::tempdir_in(base).unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(sorted_dirs::MP4)).unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.mp4"), b"x").unwrap();
        fs::write(root.join("sub/b.mkv"), b"x").unwrap();
        fs::write(root.join(format!("{}/c.mp4", sorted_dirs::MP4)), b"x").unwrap();
        fs::write(root.join("note.log"), b"x").unwrap();

        let files = iter_files(root, false, &HashSet::new(), &HashSet::new());
        assert_eq!(files.len(), 2);

        let all = iter_files(root, true, &HashSet::new(), &HashSet::new());
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn sanitize_cli_path_escapes_leading_dash() {
        assert_eq!(
            sanitize_cli_path(Path::new("-v.mp4")),
            PathBuf::from("./-v.mp4")
        );
        assert_eq!(
            sanitize_cli_path(Path::new("v.mp4")),
            PathBuf::from("v.mp4")
        );
    }
}
