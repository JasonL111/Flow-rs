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
        Path::new(".").join(path)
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

// Never execute a program from the media tree or the caller's search path.
fn system_bin(preferred: &'static str, local: &'static str) -> &'static str {
    if Path::new(preferred).is_file() || !Path::new(local).is_file() {
        preferred
    } else {
        local
    }
}

pub fn ffmpeg_bin() -> &'static str {
    system_bin("/usr/bin/ffmpeg", "/usr/local/bin/ffmpeg")
}

pub fn ffprobe_bin() -> &'static str {
    system_bin("/usr/bin/ffprobe", "/usr/local/bin/ffprobe")
}

pub fn b3sum_bin() -> &'static str {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let system = system_bin("/usr/bin/b3sum", "/usr/local/bin/b3sum");
        if !Path::new(system).is_file() {
            let home = std::env::var_os("CARGO_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|d| PathBuf::from(d).join(".cargo")));
            if let Some(bin) = home
                .map(|d| d.join("bin/b3sum"))
                .filter(|p| p.is_absolute() && p.is_file())
            {
                if let Some(bin) = bin.to_str() {
                    return bin.to_owned();
                }
            }
        }
        system.to_owned()
    })
}

pub fn qt_faststart_bin() -> &'static str {
    system_bin("/usr/bin/qt-faststart", "/usr/local/bin/qt-faststart")
}

pub const FORBIDDEN_ROOTS: &[&str] = &[
    "/proc", "/sys", "/dev", "/etc", "/boot", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/run",
    "/var", "/tmp", "/snap",
];

pub(crate) const SKIP_FILES: &[&str] = &[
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

/// Container and stream durations can differ slightly after muxing. Bound the
/// tolerance for short clips as well as long recordings. Unknowns fail closed.
pub(crate) fn verify_duration(src: f64, dst: f64) -> bool {
    if !src.is_finite() || !dst.is_finite() || src <= 0.0 || dst <= 0.0 {
        return false;
    }
    let allowed = (src * 0.02).clamp(0.1, 2.0).min(src * 0.1);
    (src - dst).abs() <= allowed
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

/// Expand the home shorthand, but do not silently follow symlinks or erase
/// parent components before the descriptor-based walk in storage.
pub fn resolve_path(value: &str) -> Result<PathBuf, crate::error::FlowError> {
    use crate::error::FlowError;
    if value.trim().is_empty() {
        return Err(FlowError::Other("choose a directory or file".into()));
    }
    let path = if let Some(tail) = value.strip_prefix("~/") {
        PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| FlowError::Other("HOME is unset".into()))?,
        )
        .join(tail.trim_start_matches('/'))
    } else {
        PathBuf::from(value)
    };
    let path = std::path::absolute(path)?;
    if is_forbidden_path(&path)
        || path.components().any(|c| {
            c == std::path::Component::ParentDir
                || matches!(
                    c.as_os_str().to_str(),
                    Some(".flow-recovery" | ".flow-reports")
                )
        })
    {
        return Err(FlowError::Other(format!(
            "refusing protected or ambiguous path: {}",
            path.display()
        )));
    }
    Ok(path)
}

pub fn is_managed_path(path: &Path, root: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let Some(first) = rel.components().next() else {
        return false;
    };
    matches!(
        first.as_os_str().to_str(),
        Some(
            sorted_dirs::MP4
                | sorted_dirs::LRF
                | sorted_dirs::OTHER
                | sorted_dirs::LOW
                | "MP4_C"
                | "MP4_tiny"
        )
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scan {
    Sort,
    Filter,
    Compress,
}

fn project_dir(path: &Path) -> Result<bool, crate::error::FlowError> {
    for marker in [".git", ".hg", ".svn"] {
        if occupied(&path.join(marker))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Collect a stable, ordered list before mutating anything. A scan error must
/// not turn into a successful operation on an incomplete set of files.
pub(crate) fn iter_files(
    root: &Path,
    scope: Scan,
    excluded: &[&Path],
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Vec<PathBuf>, crate::error::FlowError> {
    use crate::error::FlowError;

    crate::storage::validate_dir(root)?;
    let mut files = Vec::new();
    let mut entries = walkdir::WalkDir::new(root)
        .follow_root_links(false)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();
    while let Some(entry) = entries.next() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(FlowError::Cancelled);
        }
        let entry = entry.map_err(|e| FlowError::Other(format!("scan failed: {e}")))?;
        let path = entry.path();
        let kind = entry.file_type();
        if kind.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let skip = entry.depth() > 0
            && (name.as_encoded_bytes().starts_with(b".")
                || excluded.contains(&path)
                || (scope == Scan::Sort && is_managed_path(path, root))
                || (kind.is_dir()
                    && matches!(
                        name.to_str(),
                        Some(sorted_dirs::LOW | sorted_dirs::LRF | "MP4_C" | "MP4_tiny")
                    )));
        if skip {
            if kind.is_dir() {
                entries.skip_current_dir();
            }
            continue;
        }
        if kind.is_dir() {
            if scope == Scan::Sort && project_dir(path)? {
                if entry.depth() == 0 {
                    return Err(FlowError::Other(format!(
                        "refusing to sort a version-controlled project: {}",
                        path.display()
                    )));
                }
                entries.skip_current_dir();
            }
            continue;
        }
        if !kind.is_file() || name.to_str().is_some_and(|n| SKIP_FILES.contains(&n)) {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext.eq_ignore_ascii_case("log") || ext.eq_ignore_ascii_case("b3") {
            continue;
        }
        // Staged files start with .flow_temp_ and were skipped as hidden
        // entries above. Ordinary media names can contain "_temp_".
        if scope == Scan::Compress && !ext.eq_ignore_ascii_case("mp4") {
            continue;
        }
        if path.to_str().is_none() {
            return Err(FlowError::Other(format!(
                "cannot safely represent non-UTF-8 path under {}",
                root.display()
            )));
        }
        files.push(entry.into_path());
    }
    Ok(files)
}

fn inspect(path: &Path) -> Result<Option<fs::Metadata>, crate::error::FlowError> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(crate::error::FlowError::Other(format!(
            "cannot inspect {}: {e}",
            path.display()
        ))),
    }
}

/// A dangling symlink also takes up a name. Only NotFound means free.
pub(crate) fn occupied(path: &Path) -> Result<bool, crate::error::FlowError> {
    Ok(inspect(path)?.is_some())
}

/// A directory, link or empty output cannot count as a completed companion.
pub(crate) fn existing_output(path: &Path) -> Result<bool, crate::error::FlowError> {
    match inspect(path)? {
        None => Ok(false),
        Some(m) if m.is_file() && m.len() > 0 => Ok(true),
        Some(_) => Err(crate::error::FlowError::Other(format!(
            "invalid existing output: {}",
            path.display()
        ))),
    }
}

/// Reserve destinations in memory even during Dry Run. A duplicate is kept
/// under its own name, never silently unlinked on the basis of a digest.
pub(crate) fn reserve_destination(
    dest_dir: &Path,
    src: &Path,
    reserved: &mut HashSet<PathBuf>,
) -> Result<PathBuf, crate::error::FlowError> {
    let mut candidate = dest_dir.join(src.file_name().unwrap_or_default());
    for number in 1..=100_000 {
        if !reserved.contains(&candidate) && !occupied(&candidate)? {
            reserved.insert(candidate.clone());
            return Ok(candidate);
        }
        let mut name = src.file_stem().unwrap_or_default().to_os_string();
        name.push(format!("__{number}"));
        if let Some(ext) = src.extension() {
            name.push(".");
            name.push(ext);
        }
        candidate = dest_dir.join(name);
    }
    Err(crate::error::FlowError::Other(format!(
        "too many destination collisions for {}",
        src.display()
    )))
}

#[cfg(test)]
fn unique_destination(dest_dir: &Path, src: &Path) -> Result<PathBuf, crate::error::FlowError> {
    reserve_destination(dest_dir, src, &mut HashSet::new())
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
        let first = unique_destination(dir.path(), src).unwrap();
        assert_eq!(first, dir.path().join("video.mp4"));
        fs::write(&first, b"x").unwrap();
        let second = unique_destination(dir.path(), src).unwrap();
        assert_eq!(second, dir.path().join("video__1.mp4"));
        std::os::unix::fs::symlink("missing", &second).unwrap();
        let mut reserved = HashSet::new();
        for n in [2, 3] {
            assert_eq!(
                reserve_destination(dir.path(), src, &mut reserved).unwrap(),
                dir.path().join(format!("video__{n}.mp4"))
            );
        }
    }

    #[test]
    fn invalid_outputs_are_not_successful_companions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mp4");
        assert!(!existing_output(&path).unwrap());
        fs::write(&path, b"").unwrap();
        assert!(existing_output(&path).is_err());
        fs::write(&path, b"video").unwrap();
        assert!(existing_output(&path).unwrap());
        let link = dir.path().join("link.mp4");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(existing_output(&link).is_err());
        assert!(existing_output(dir.path()).is_err());
    }

    #[test]
    fn rename_no_overwrite_moves_and_never_clobbers() {
        use crate::storage::{rename, Source};
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let src = dir.path().join("a.bin");
        let dst = dir.path().join("b.bin");
        fs::write(&src, b"new").unwrap();
        rename(&Source::open(&src).unwrap(), &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"new");

        fs::write(&src, b"incoming").unwrap();
        assert!(rename(&Source::open(&src).unwrap(), &dst).is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"new");
        assert_eq!(fs::read(&src).unwrap(), b"incoming");
    }

    #[test]
    fn iter_files_respects_managed_dirs_and_extensions() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = dir.path();
        for sub in [
            "MP4",
            "sub",
            ".git-data",
            "MP4_C",
            "MP4_tiny",
            "out",
            "project/.git",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        for f in [
            "a.mp4",
            ".flow_temp_123.mp4",
            "sub/room_temp_test.MP4",
            "sub/b.mkv",
            "MP4/c.mp4",
            "note.log",
            ".env",
            ".git-data/f.mp4",
            "MP4_C/e.mp4",
            "MP4_tiny/e.mp4",
            "out/other.mp4",
            "project/code.rs",
        ] {
            fs::write(root.join(f), b"x").unwrap();
        }
        std::os::unix::fs::symlink("a.mp4", root.join("link.mp4")).unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let out = root.join("out");
        let files = iter_files(root, Scan::Sort, &[&out], &cancel).unwrap();
        assert_eq!(
            files,
            [
                root.join("a.mp4"),
                root.join("sub/b.mkv"),
                root.join("sub/room_temp_test.MP4")
            ]
        );
        let mp4 = iter_files(root, Scan::Compress, &[&out], &cancel).unwrap();
        assert_eq!(
            mp4,
            [
                root.join("MP4/c.mp4"),
                root.join("a.mp4"),
                root.join("sub/room_temp_test.MP4")
            ]
        );
        fs::create_dir(root.join(".git")).unwrap();
        assert!(iter_files(root, Scan::Sort, &[], &cancel).is_err());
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
