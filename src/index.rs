use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc::Sender, Arc};

use rustix::fs::{fgetxattr, fsetxattr, XattrFlags};
use rustix::io::Errno;

use crate::error::FlowError;
use crate::messages::UiMessage;
use crate::process::{self, check_cancel, Profile};
use crate::storage::{self, Source};
use crate::utils;

// b3sum -c opens each name relative to its *working directory*. Use the
// scan root for that directory; the index itself may be stored elsewhere.
type Entries = BTreeMap<String, String>;

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_name(name: &str) -> bool {
    // A single dash means stdin to b3sum. Reject paths that would need
    // escaping or lossy conversion, and alternate spellings of the same key.
    name != "-"
        && !name.contains(['\n', '\r', '\0', '\u{fffd}'])
        && name.split('/').all(|s| !matches!(s, "" | "." | ".."))
}

fn hash_file(source: &Source, cancel: &AtomicBool) -> Result<String, FlowError> {
    // Feed the already-open file to b3sum. Never reopen a path in the child.
    let output = process::run(
        Command::new(utils::b3sum_bin())
            .arg("--no-names")
            .stdin(source.reader()?),
        cancel,
        Profile::Hash,
    )?;
    check_cancel(cancel)?;
    source.check()?;
    if !output.status.success() {
        return Err(FlowError::Other(format!(
            "b3sum failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|_| FlowError::Other("invalid b3sum output".into()))?;
    let digest = stdout.strip_suffix('\n').unwrap_or(stdout);
    if !valid_hash(digest) {
        return Err(FlowError::Other("invalid b3sum digest".into()));
    }
    Ok(digest.to_owned())
}

fn parse_index(mut reader: impl BufRead, cancel: &AtomicBool) -> Result<Entries, FlowError> {
    // Bound the size of a single record even when the user selects a binary
    // file. Linux paths fit in 4096 bytes plus the digest and framing.
    const MAX_LINE: u64 = 4096 + 64 + 4;
    let mut entries = Entries::new();
    let mut line = String::new();
    loop {
        check_cancel(cancel)?;
        line.clear();
        let n = reader
            .by_ref()
            .take(MAX_LINE + 1)
            .read_line(&mut line)
            .map_err(|e| FlowError::Other(format!("cannot read index: {e}")))?;
        if n == 0 {
            break;
        }
        let invalid = || {
            FlowError::Other(format!(
                "invalid index record at line {}",
                entries.len() + 1
            ))
        };
        if n as u64 > MAX_LINE {
            return Err(invalid());
        }
        // Do not trim whitespace: spaces at either end of a name are data.
        let line = line.strip_suffix('\n').unwrap_or(&line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let (digest, name) = line.split_once("  ").ok_or_else(invalid)?;
        if !valid_hash(digest) || !valid_name(name) {
            return Err(invalid());
        }
        if entries.insert(name.to_owned(), digest.to_owned()).is_some() {
            return Err(FlowError::Other(format!("duplicate index entry: {name}")));
        }
    }
    if entries.is_empty() {
        return Err(FlowError::Other(
            "refusing to replace an empty index file".into(),
        ));
    }
    Ok(entries)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn load_index(path: &Path, cancel: &AtomicBool) -> Result<(Option<Source>, Entries), FlowError> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if !name.to_ascii_lowercase().ends_with(utils::INDEX_NAME)
        || name.starts_with(".flow_temp_")
        || !valid_name(name)
    {
        return Err(FlowError::Other("select a .b3 index file".into()));
    }
    storage::validate_output(parent(path))?;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((None, Entries::new())),
        Err(e) => return Err(FlowError::Other(format!("cannot inspect index: {e}"))),
        Ok(m) if !m.is_file() || m.nlink() != 1 => {
            return Err(FlowError::Other(
                "index must be a regular file without links".into(),
            ));
        }
        Ok(_) => {}
    }
    let source = Source::open(path)?;
    if source.metadata().nlink() != 1 {
        return Err(FlowError::Other("index has multiple hard links".into()));
    }
    let entries = parse_index(BufReader::new(source.reader()?), cancel)?;
    source.check()?;
    Ok((Some(source), entries))
}

// Keep b3sum records portable and byte-compatible. On filesystems supporting
// user attributes, remember the local scan directory on the staged index
// itself. The attribute travels with its inode across publication/recovery.
// It is a guard against operator mistakes, not proof of authenticity.
const SCAN_ROOT: &str = "user.flow.scan-root-v1";
// Keep the existing device/inode attribute readable by older releases.
// Linux can reuse that pair when an import directory is recreated. Store
// its birth time separately, in little-endian nanoseconds since the epoch.
const SCAN_BTIME: &str = "user.flow.scan-btime-v1";

#[derive(Debug, PartialEq, Eq)]
struct RootId {
    dev_ino: [u8; 16],
    birth: Option<u128>,
}

fn birth_ns(metadata: &Metadata) -> Option<u128> {
    metadata
        .created()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .filter(|time| !time.is_zero())
        .map(|time| time.as_nanos())
}

fn root_id(scan: &Path) -> Result<RootId, FlowError> {
    storage::validate_dir(scan)?;
    let metadata = fs::metadata(scan)?;
    let mut dev_ino = [0; 16];
    dev_ino[..8].copy_from_slice(&metadata.dev().to_le_bytes());
    dev_ino[8..].copy_from_slice(&metadata.ino().to_le_bytes());
    let birth = birth_ns(&metadata);
    Ok(RootId { dev_ino, birth })
}

fn marker(file: &fs::File, key: &str) -> Result<Option<[u8; 16]>, FlowError> {
    let mut bytes = [0; 16];
    match fgetxattr(file, key, &mut bytes[..]) {
        Ok(16) => Ok(Some(bytes)),
        Ok(_) => Err(FlowError::Other(
            "invalid index scan directory marker".into(),
        )),
        Err(Errno::NODATA | Errno::NOTSUP) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn bound_root(source: &Source) -> Result<Option<RootId>, FlowError> {
    let file = source.reader()?;
    let birth = marker(&file, SCAN_BTIME)?.map(u128::from_le_bytes);
    match marker(&file, SCAN_ROOT)? {
        Some(dev_ino) => Ok(Some(RootId { dev_ino, birth })),
        None if birth.is_none() => Ok(None),
        None => Err(FlowError::Other(
            "incomplete index scan directory marker".into(),
        )),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Binding {
    Unmarked,
    InodeOnly,
    Matched,
}

fn verify_root(original: Option<&Source>, scan: &Path) -> Result<Binding, FlowError> {
    let Some(source) = original else {
        return Ok(Binding::Unmarked);
    };
    let Some(expected) = bound_root(source)? else {
        return Ok(Binding::Unmarked);
    };
    let current = root_id(scan)?;
    let generations = expected.birth.zip(current.birth);
    if expected.dev_ino != current.dev_ino || generations.is_some_and(|(a, b)| a != b) {
        return Err(FlowError::Other(format!(
            "index belongs to a different scan directory; check {} or select a new .b3 file",
            scan.display()
        )));
    }
    // The filesystem may round creation times. This guard cannot distinguish
    // reuse of the same inode within one tick of its creation clock.
    Ok(if generations.is_some() {
        Binding::Matched
    } else {
        Binding::InodeOnly
    })
}

pub fn validate_target_for_scan(
    path: &Path,
    scan: &Path,
    cancel: &AtomicBool,
) -> Result<(), FlowError> {
    let (original, _) = load_index(path, cancel)?;
    verify_root(original.as_ref(), scan).map(drop)
}

// Keep a compact snapshot rather than an open descriptor per file. Detect
// additions, removals and replacements while calculating the new digests.
#[derive(PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    ctime: (i64, i64),
}

impl From<&Metadata> for Stamp {
    fn from(m: &Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }
}

fn scan(root: &Path, cancel: &AtomicBool) -> Result<BTreeMap<String, Stamp>, FlowError> {
    storage::validate_dir(root)?;
    let mut files = BTreeMap::new();
    let walker = walkdir::WalkDir::new(root)
        .follow_root_links(false)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| {
            !e.file_type().is_dir()
                || !matches!(
                    e.file_name().to_str(),
                    Some(".flow-recovery" | ".flow-reports")
                )
        });
    for item in walker {
        check_cancel(cancel)?;
        let entry = item.map_err(|e| FlowError::Other(format!("index scan failed: {e}")))?;
        let path = entry.path();
        if entry.file_type().is_dir() {
            storage::validate_dir(path)?;
            continue;
        }
        if !entry.file_type().is_file() {
            return Err(FlowError::Other(format!(
                "link or special file in index scan: {}",
                path.display()
            )));
        }
        let base = entry
            .file_name()
            .to_str()
            .ok_or_else(|| FlowError::Other("non-UTF-8 filename in index scan".into()))?;
        if utils::SKIP_FILES.contains(&base)
            || base.eq_ignore_ascii_case(utils::INDEX_NAME)
            || base.starts_with(".flow_temp_")
            || path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("log") || ext.eq_ignore_ascii_case("b3")
            })
        {
            continue;
        }
        let name = path
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .filter(|s| valid_name(s))
            .ok_or_else(|| FlowError::Other(format!("unrepresentable index path: {path:?}")))?;
        let meta = entry
            .metadata()
            .map_err(|e| FlowError::Other(format!("index scan failed: {e}")))?;
        if !meta.is_file() || files.insert(name.to_owned(), Stamp::from(&meta)).is_some() {
            return Err(FlowError::Other(format!("ambiguous index entry: {name}")));
        }
    }
    Ok(files)
}

fn write_index(
    path: &Path,
    original: Option<&Source>,
    entries: &Entries,
    root: RootId,
    cancel: &AtomicBool,
) -> Result<(), FlowError> {
    check_cancel(cancel)?;
    storage::ensure_dir(parent(path))?;
    let mut temp = storage::temp_file(parent(path), ".b3")?;
    {
        let mut writer = BufWriter::new(temp.writer());
        for (name, digest) in entries {
            check_cancel(cancel)?;
            writeln!(writer, "{digest}  {name}")?;
        }
        writer.flush()?;
    }
    match fsetxattr(temp.writer(), SCAN_ROOT, &root.dev_ino, XattrFlags::empty()) {
        Ok(()) => {
            if let Some(birth) = root.birth {
                fsetxattr(
                    temp.writer(),
                    SCAN_BTIME,
                    &birth.to_le_bytes(),
                    XattrFlags::empty(),
                )?;
            }
        }
        Err(Errno::NOTSUP) => (),
        Err(e) => return Err(e.into()),
    }
    check_cancel(cancel)?;
    match original {
        Some(old) => storage::replace(temp, old),
        None => storage::publish(temp, path),
    }
}

pub fn sync_blake3_index(
    root: &Path,
    dry_run: bool,
    index_path: Option<PathBuf>,
    scan_root: Option<PathBuf>,
    tx: &Sender<UiMessage>,
    cancel: &Arc<AtomicBool>,
) -> Result<usize, FlowError> {
    check_cancel(cancel)?;
    let scan_root = scan_root.as_deref().unwrap_or(root);
    if !scan_root.is_dir() {
        return Err(FlowError::Other(format!(
            "scan directory does not exist: {}",
            scan_root.display()
        )));
    }
    let path = match index_path {
        Some(path) => path,
        None => {
            let name = scan_root
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| FlowError::Other("select an explicit .b3 index path".into()))?;
            scan_root.join(format!("{name}.b3"))
        }
    };
    let (original, mut entries) = load_index(&path, cancel)?;
    let directory = root_id(scan_root)?;
    let binding = verify_root(original.as_ref(), scan_root)?;
    let files = scan(scan_root, cancel)?;
    // Only unmarked, entirely flat lists can be legacy basename-only
    // indexes. A modern root file and a nested namesake are distinct keys.
    let potentially_flattened =
        binding == Binding::Unmarked && !entries.keys().any(|key| key.contains('/'));
    if potentially_flattened {
        for name in files.keys() {
            check_cancel(cancel)?;
            if let Some((_, base)) = name.rsplit_once('/') {
                if entries.contains_key(base) && !entries.contains_key(name) {
                    return Err(FlowError::Other(format!(
                    "ambiguous legacy index entry {base} for {name}; keep the original and select a new .b3 file"
                )));
                }
            }
        }
    }
    let mut missing = 0;
    for name in entries.keys().filter(|key| !files.contains_key(*key)) {
        check_cancel(cancel)?;
        missing += 1;
        let _ = tx.send(UiMessage::Log(format!(
            "warning: retaining missing index entry: {name}"
        )));
    }
    // A common camera filename cannot identify an import directory. When
    // the directory generation is unknown, refuse to combine missing names
    // with new ones. Existing paths (including changed files) are never
    // rehashed; additions alone and missing entries alone are still valid.
    let overlap = entries.len() - missing;
    if binding != Binding::Matched && missing > 0 && files.len() > overlap {
        let reason = if overlap == 0 {
            "no existing index entries match this directory"
        } else {
            "missing and new paths with no reliable scan directory marker"
        };
        return Err(FlowError::Other(format!(
            "{reason}; verify the scan root or select a new .b3 file"
        )));
    }
    let mut added = 0;
    for (i, (name, stamp)) in files.iter().enumerate() {
        check_cancel(cancel)?;
        let _ = tx.send(UiMessage::Progress {
            current: i as u32 + 1,
            total: files.len() as u32,
            detail: name.clone(),
        });
        // Check read access even for known paths and previews. Keep only
        // this iteration's source open and reuse it for any new digest.
        let source = Source::open(&scan_root.join(name))?;
        if Stamp::from(source.metadata()) != *stamp {
            return Err(FlowError::Other(format!(
                "file changed during scan: {name}"
            )));
        }
        // The baseline deliberately retains old hashes, including changed
        // and missing files. Only an external b3sum -c verifies the data.
        if entries.contains_key(name) {
            continue;
        }
        if dry_run {
            let _ = tx.send(UiMessage::Log(format!("  would index: {name}")));
        } else {
            entries.insert(name.clone(), hash_file(&source, cancel)?);
        }
        added += 1;
    }

    check_cancel(cancel)?;
    if !dry_run && added > 0 {
        if scan(scan_root, cancel)? != files || root_id(scan_root)? != directory {
            return Err(FlowError::Other(
                "files changed during indexing; index not saved".into(),
            ));
        }
        write_index(&path, original.as_ref(), &entries, directory, cancel)?;
    }
    let count = files.len() + missing;
    let action = if dry_run { "would add" } else { "added" };
    let _ = tx.send(UiMessage::Log(format!(
        "index: {action} {added}, {count} total, {missing} missing retained"
    )));
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn tempdir() -> tempfile::TempDir {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&base).unwrap();
        tempfile::tempdir_in(base).unwrap()
    }

    fn sync(root: &Path, path: &Path, dry: bool) -> Result<usize, FlowError> {
        let (tx, _rx) = std::sync::mpsc::channel();
        sync_blake3_index(root, dry, Some(path.to_owned()), None, &tx, &Arc::default())
    }

    #[test]
    fn write_then_load_roundtrip() {
        let dir = tempdir();
        let index = dir.path().join("test.b3");
        let entries = Entries::from([
            ("z/sub  file.mp4".into(), "b".repeat(64)),
            (" a.mp4 ".into(), "a".repeat(64)),
        ]);
        let cancel = AtomicBool::new(false);
        write_index(
            &index,
            None,
            &entries,
            root_id(dir.path()).unwrap(),
            &cancel,
        )
        .unwrap();
        let (_, loaded) = load_index(&index, &cancel).unwrap();
        assert_eq!(loaded, entries);
        assert_eq!(
            fs::read_to_string(&index).unwrap(),
            format!(
                "{}   a.mp4 \n{}  z/sub  file.mp4\n",
                "a".repeat(64),
                "b".repeat(64)
            )
        );
    }

    #[test]
    fn refuses_non_index_and_malformed_or_ambiguous_baselines() {
        let dir = tempdir();
        let root = dir.path();
        let notes = root.join("notes.txt");
        fs::write(&notes, "keep me").unwrap();
        assert!(sync(root, &notes, false).is_err());
        assert_eq!(fs::read(&notes).unwrap(), b"keep me");
        let index = root.join("test.b3");
        let hash = "a".repeat(64);
        for invalid in [
            String::new(),
            format!("{hash}  x\nbad\n"),
            format!("{hash}  x\n{hash}  x\n"),
            format!("{hash}  ../x\n"),
            format!("{hash}  /x\n"),
            format!("{hash}  x//y\n"),
            format!("{hash}  -\n"),
            format!("{hash} x\n"),
            "ef  x\n".to_owned(),
            "x".repeat(5000),
        ] {
            fs::write(&index, &invalid).unwrap();
            assert!(validate_target_for_scan(&index, root, &AtomicBool::default()).is_err());
            assert!(sync(root, &index, false).is_err());
            assert_eq!(fs::read_to_string(&index).unwrap(), invalid);
        }
    }

    #[test]
    fn rejects_links_and_scan_errors_without_replacing_baseline() {
        let dir = tempdir();
        let root = dir.path();
        let index = root.join("test.b3");
        let original = format!("{}  x\n", "a".repeat(64));
        fs::write(&index, &original).unwrap();
        let link = root.join("link.b3");
        fs::hard_link(&index, &link).unwrap();
        assert!(validate_target_for_scan(&index, root, &AtomicBool::default()).is_err());
        fs::remove_file(&link).unwrap();
        symlink(&index, &link).unwrap();
        assert!(validate_target_for_scan(&link, root, &AtomicBool::default()).is_err());
        assert!(sync(root, &index, false).is_err());
        fs::remove_file(&link).unwrap();
        fs::write(root.join("bad\nname.mp4"), b"x").unwrap();
        assert!(sync(root, &index, false).is_err());
        assert_eq!(fs::read_to_string(&index).unwrap(), original);
    }

    #[test]
    fn unreadable_known_and_new_files_stop_preview_and_live_without_publication() {
        if rustix::process::geteuid().is_root() {
            // Root can still open mode-000 files.
            return;
        }
        let dir = tempdir();
        let root = dir.path();
        let index = root.join("test.b3");
        let previous = format!("{}  clip.mp4\n", "a".repeat(64));
        fs::write(&index, &previous).unwrap();
        let entries = Entries::from([
            ("clip.mp4".into(), "a".repeat(64)),
            ("other.mp4".into(), "b".repeat(64)),
        ]);
        write_index(
            &index,
            Some(&Source::open(&index).unwrap()),
            &entries,
            root_id(root).unwrap(),
            &AtomicBool::default(),
        )
        .unwrap();
        let baseline = fs::read(&index).unwrap();
        let recovery = root.join(".flow-recovery");
        let saved = fs::read_dir(&recovery)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("test.b3");
        for name in ["clip.mp4", "other.mp4", "new.mp4"] {
            fs::write(root.join(name), b"media").unwrap();
        }
        for name in ["clip.mp4", "new.mp4"] {
            let path = root.join(name);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(
                fs::File::open(&path).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            for dry in [true, false] {
                let error = sync(root, &index, dry).unwrap_err();
                assert!(error.to_string().contains(name), "{error}");
                assert_eq!(fs::read(&index).unwrap(), baseline);
                assert_eq!(fs::read_dir(&recovery).unwrap().count(), 1);
                assert_eq!(fs::read_to_string(&saved).unwrap(), previous);
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(sync(root, &index, true).unwrap(), 3);
    }

    #[test]
    fn empty_dry_run_and_cancelled_scans_create_no_placeholders() {
        let dir = tempdir();
        let root = dir.path();
        let index = root.join("other/index.b3");
        assert_eq!(sync(root, &index, false).unwrap(), 0);
        fs::write(root.join("a.mp4"), b"one").unwrap();
        assert_eq!(sync(root, &index, true).unwrap(), 1);
        let (tx, _rx) = std::sync::mpsc::channel();
        let result = sync_blake3_index(
            root,
            false,
            Some(index.clone()),
            None,
            &tx,
            &Arc::new(AtomicBool::new(true)),
        );
        assert!(matches!(result, Err(FlowError::Cancelled)));
        assert!(!parent(&index).exists());
    }

    #[test]
    fn sync_index_refuses_missing_scan_dir() {
        let dir = tempdir();
        let missing = dir.path().join("nope");
        let err = sync(&missing, &dir.path().join("x.b3"), false).unwrap_err();
        assert!(err.to_string().contains("does not exist"));
        assert!(!missing.exists());
    }

    #[test]
    fn retains_missing_and_changed_baselines_and_refuses_ambiguous_legacy_keys() {
        let dir = tempdir();
        let root = dir.path();
        let index = root.join("test.b3");
        let original = format!("{}  x\n{}  missing\n", "a".repeat(64), "b".repeat(64));
        fs::write(&index, &original).unwrap();
        fs::write(root.join("x"), b"changed").unwrap();
        assert_eq!(sync(root, &index, false).unwrap(), 2);
        assert_eq!(fs::read_to_string(&index).unwrap(), original);
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/x"), b"new").unwrap();
        let err = sync(root, &index, false).unwrap_err();
        assert!(err.to_string().contains("ambiguous legacy"));
        assert_eq!(fs::read_to_string(&index).unwrap(), original);
    }

    #[test]
    fn cannot_clobber_target_created_or_replaced_during_scan() {
        let dir = tempdir();
        let index = dir.path().join("test.b3");
        let cancel = AtomicBool::new(false);
        let entries = Entries::from([("a".into(), "f".repeat(64))]);
        write_index(
            &index,
            None,
            &entries,
            root_id(dir.path()).unwrap(),
            &cancel,
        )
        .unwrap();
        let (original, _) = load_index(&index, &cancel).unwrap();
        fs::rename(&index, dir.path().join("old.b3")).unwrap();
        fs::write(&index, b"keep me").unwrap();
        assert!(write_index(
            &index,
            original.as_ref(),
            &entries,
            root_id(dir.path()).unwrap(),
            &cancel
        )
        .is_err());
        assert!(write_index(
            &index,
            None,
            &entries,
            root_id(dir.path()).unwrap(),
            &cancel
        )
        .is_err());
        assert_eq!(fs::read(&index).unwrap(), b"keep me");
    }

    #[test]
    fn refuses_unrelated_unmarked_index_even_during_preview() {
        let dir = tempdir();
        let root = dir.path();
        let index = root.join("existing.b3");
        let baseline = format!("{}  old.mp4\n", "b".repeat(64));
        fs::write(&index, &baseline).unwrap();
        fs::write(root.join("new.mp4"), b"new").unwrap();
        for dry in [true, false] {
            let error = sync(root, &index, dry).unwrap_err();
            assert!(error
                .to_string()
                .contains("no existing index entries match"));
            assert_eq!(fs::read_to_string(&index).unwrap(), baseline);
        }
    }

    #[test]
    fn partial_overlap_requires_a_directory_generation_before_adding_paths() {
        for inode_only in [false, true] {
            let dir = tempdir();
            let root = dir.path();
            let index = root.join("existing.b3");
            let baseline = format!(
                "{}  common.mp4\n{}  old.mp4\n",
                "a".repeat(64),
                "b".repeat(64)
            );
            if inode_only {
                let cancel = AtomicBool::default();
                let entries = parse_index(baseline.as_bytes(), &cancel).unwrap();
                let mut legacy = root_id(root).unwrap();
                legacy.birth = None;
                write_index(&index, None, &entries, legacy, &cancel).unwrap();
            } else {
                fs::write(&index, &baseline).unwrap();
            }
            fs::write(root.join("common.mp4"), b"changed").unwrap();
            assert_eq!(sync(root, &index, false).unwrap(), 2);
            fs::write(root.join("new.mp4"), b"new").unwrap();
            for dry in [true, false] {
                let error = sync(root, &index, dry).unwrap_err();
                assert!(error.to_string().contains("missing and new paths"));
                assert_eq!(fs::read_to_string(&index).unwrap(), baseline);
                assert!(!root.join(".flow-recovery").exists());
            }
            fs::write(root.join("old.mp4"), b"returned").unwrap();
            assert_eq!(sync(root, &index, true).unwrap(), 3);
        }
    }

    #[test]
    fn reused_directory_inode_with_different_birth_time_is_not_the_same_root() {
        let dir = tempdir();
        let root = dir.path();
        let index = root.join("existing.b3");
        let mut previous = root_id(root).unwrap();
        let Some(birth) = previous.birth else {
            return;
        };
        // Simulate reuse without depending on filesystem allocation or clock resolution.
        previous.birth = Some(birth - 1);
        let cancel = AtomicBool::default();
        let entries = Entries::from([("common.mp4".into(), "a".repeat(64))]);
        write_index(&index, None, &entries, previous, &cancel).unwrap();
        if bound_root(&Source::open(&index).unwrap())
            .unwrap()
            .is_none()
        {
            return;
        }
        let baseline = fs::read(&index).unwrap();
        fs::write(root.join("common.mp4"), b"same name").unwrap();
        fs::write(root.join("new.mp4"), b"new").unwrap();
        assert!(validate_target_for_scan(&index, root, &cancel).is_err());
        for dry in [true, false] {
            let error = sync(root, &index, dry).unwrap_err();
            assert!(error.to_string().contains("different scan directory"));
            assert_eq!(fs::read(&index).unwrap(), baseline);
        }
    }

    #[test]
    fn directory_binding_rejects_another_root_with_overlapping_names() {
        let dir = tempdir();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let index = dir.path().join("shared.b3");
        for root in [&a, &b] {
            fs::create_dir(root).unwrap();
            fs::write(root.join("same.mp4"), b"unchanged").unwrap();
        }
        let entries = Entries::from([("same.mp4".into(), "f".repeat(64))]);
        let cancel = AtomicBool::new(false);
        write_index(&index, None, &entries, root_id(&a).unwrap(), &cancel).unwrap();
        let original = fs::read(&index).unwrap();
        let guard = Source::open(&index).unwrap();
        let linked = bound_root(&guard).unwrap();
        if linked.is_none() {
            // Filesystems without user attributes retain the legacy fallback.
            assert!(matches!(
                rustix::fs::fgetxattr(guard.reader().unwrap(), SCAN_ROOT, &mut [0u8; 16][..]),
                Err(Errno::NOTSUP)
            ));
            return;
        }
        assert_eq!(linked, Some(root_id(&a).unwrap()));
        validate_target_for_scan(&index, &a, &cancel).unwrap();
        assert!(validate_target_for_scan(&index, &b, &cancel).is_err());
        fs::write(b.join("new.mp4"), b"new").unwrap();
        for dry in [true, false] {
            assert!(sync(&b, &index, dry)
                .unwrap_err()
                .to_string()
                .contains("different scan directory"));
        }
        assert_eq!(fs::read(&index).unwrap(), original);
    }

    #[test]
    #[ignore = "requires b3sum"]
    fn portable_index_keeps_changed_digest_when_adding_new_file() {
        let dir = tempdir();
        let root = dir.path();
        let index = root.join("test.b3");
        fs::write(root.join("clip.mp4"), b"original").unwrap();
        assert_eq!(sync(root, &index, false).unwrap(), 1);
        let baseline = fs::read(&index).unwrap();
        fs::rename(&index, root.join("backup.b3")).unwrap();
        fs::write(&index, &baseline).unwrap();
        fs::write(root.join("clip.mp4"), b"changed").unwrap();
        fs::write(root.join("new.mp4"), b"new").unwrap();
        assert_eq!(sync(root, &index, true).unwrap(), 2);
        assert_eq!(fs::read(&index).unwrap(), baseline);
        assert_eq!(sync(root, &index, false).unwrap(), 2);
        assert!(fs::read(&index).unwrap().starts_with(&baseline));
        let saved = fs::read_dir(root.join(".flow-recovery"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(fs::read(saved.path().join("test.b3")).unwrap(), baseline);
        let check = Command::new(utils::b3sum_bin())
            .current_dir(root)
            .arg("-c")
            .arg(&index)
            .output()
            .unwrap();
        assert!(!check.status.success());
        let messages = format!(
            "{}{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr)
        );
        assert!(messages.contains("clip.mp4: FAILED") && messages.contains("new.mp4: OK"));
    }

    #[test]
    #[ignore = "requires b3sum"]
    fn incremental_namesakes_preserve_the_root_baseline_with_or_without_a_marker() {
        for unmarked in [false, true] {
            let dir = tempdir();
            let root = dir.path();
            let index = root.join("test.b3");
            fs::create_dir(root.join("A")).unwrap();
            fs::write(root.join("camera.mp4"), b"root").unwrap();
            fs::write(root.join("A/other.mp4"), b"other").unwrap();
            assert_eq!(sync(root, &index, false).unwrap(), 2);
            let baseline = fs::read(&index).unwrap();
            if unmarked {
                // Recreate from ordinary BLAKE3 text, as with a portable backup.
                fs::rename(&index, root.join("backup.b3")).unwrap();
                fs::write(&index, &baseline).unwrap();
            }
            fs::write(root.join("A/camera.mp4"), b"nested").unwrap();
            assert_eq!(sync(root, &index, true).unwrap(), 3);
            assert_eq!(fs::read(&index).unwrap(), baseline);
            assert_eq!(sync(root, &index, false).unwrap(), 3);
            let check = || {
                Command::new(utils::b3sum_bin())
                    .current_dir(root)
                    .arg("-c")
                    .arg(&index)
                    .output()
                    .unwrap()
            };
            assert!(check().status.success());
            let old = fs::read(&index).unwrap();
            fs::write(root.join("camera.mp4"), b"changed").unwrap();
            assert_eq!(sync(root, &index, false).unwrap(), 3);
            assert_eq!(fs::read(&index).unwrap(), old);
            let result = check();
            assert!(!result.status.success());
            let messages = format!(
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(
                messages.contains("camera.mp4: FAILED") && messages.contains("A/camera.mp4: OK")
            );
        }
    }

    #[test]
    #[ignore = "requires b3sum"]
    fn b3sum_checks_nested_paths_and_detects_changes_after_sync() {
        let dir = tempdir();
        let root = dir.path();
        let index = root.join("test.b3");
        for sub in ["a", "b"] {
            fs::create_dir(root.join(sub)).unwrap();
            fs::write(root.join(sub).join("same.mp4"), sub).unwrap();
        }
        fs::write(root.join(" space "), b"spaces").unwrap();
        let check = || {
            Command::new(utils::b3sum_bin())
                .current_dir(root)
                .arg("-c")
                .arg(&index)
                .output()
                .unwrap()
                .status
                .success()
        };
        assert_eq!(sync(root, &index, false).unwrap(), 3);
        assert!(check());
        let (original, before) = load_index(&index, &AtomicBool::new(false)).unwrap();
        let baseline = fs::read(&index).unwrap();
        let bound = bound_root(original.as_ref().unwrap()).unwrap();
        let reliable = bound.and_then(|id| id.birth).is_some();
        fs::write(root.join("a/same.mp4"), b"changed").unwrap();
        fs::remove_file(root.join("b/same.mp4")).unwrap();
        fs::write(root.join("new.mp4"), b"new").unwrap();
        if !reliable {
            for dry in [true, false] {
                let error = sync(root, &index, dry).unwrap_err();
                assert!(error.to_string().contains("missing and new paths"));
                assert_eq!(fs::read(&index).unwrap(), baseline);
            }
            assert!(!check());
            return;
        }
        assert_eq!(sync(root, &index, false).unwrap(), 4);
        let (_, after) = load_index(&index, &AtomicBool::new(false)).unwrap();
        for (name, value) in before {
            assert_eq!(after[&name], value);
        }
        assert!(!check());
    }
}
