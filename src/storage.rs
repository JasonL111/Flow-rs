//! Linux filesystem transactions. Open each directory component without following
//! links and use directory-relative operations for commit and recovery.
use crate::{error::FlowError, process::check_cancel};
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{File, Metadata},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::atomic::AtomicBool,
};

type Result<T> = std::result::Result<T, FlowError>;
type Id = (u64, u64);

fn id(m: &Metadata) -> Id {
    (m.dev(), m.ino())
}

fn changed(path: &Path) -> FlowError {
    FlowError::Other(format!("file or directory changed: {}", path.display()))
}

fn same_content(a: &Metadata, b: &Metadata) -> bool {
    id(a) == id(b)
        && a.len() == b.len()
        && (a.mtime(), a.mtime_nsec()) == (b.mtime(), b.mtime_nsec())
}

pub(crate) fn current(before: &Metadata, after: &Metadata) -> bool {
    same_content(before, after)
        && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec())
}

fn dir_at(parent: &File, name: &OsStr) -> rustix::io::Result<File> {
    fs::openat(
        parent,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
    )
    .map(File::from)
}

#[derive(PartialEq)]
enum Walk {
    Require,
    Create,
    ExistingPrefix,
}

/// Return the existing prefix for planned directories without creating them.
/// If locking, hold a shared intent lock on ancestors and reserve the deepest
/// existing directory exclusively. This also covers a not-yet-created output.
fn walk(path: &Path, policy: Walk, mut intent: impl FnMut(&File) -> Result<()>) -> Result<File> {
    let path = std::path::absolute(path)?;
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(FlowError::Other(format!(
            "use an explicit path without '..': {}",
            path.display()
        )));
    }
    let mut dir = File::open("/")?;
    for part in path.components() {
        let Component::Normal(name) = part else {
            continue;
        };
        let next = match dir_at(&dir, name) {
            Ok(child) => child,
            Err(Errno::NOENT) if policy == Walk::ExistingPrefix => break,
            Err(Errno::NOENT) if policy == Walk::Create => {
                match fs::mkdirat(&dir, name, Mode::RWXU) {
                    Ok(()) => dir.sync_all()?,
                    Err(Errno::EXIST) => (),
                    Err(e) => return Err(e.into()),
                }
                dir_at(&dir, name)?
            }
            Err(e) => {
                return Err(FlowError::Other(format!(
                    "cannot open directory without following links: {} ({e})",
                    path.display()
                )))
            }
        };
        intent(&dir)?;
        dir = next;
    }
    Ok(dir)
}

fn directory(path: &Path) -> Result<File> {
    walk(path, Walk::Require, |_| Ok(()))
}

pub fn validate_dir(path: &Path) -> Result<()> {
    directory(path).map(drop)
}

pub fn validate_output(path: &Path) -> Result<()> {
    walk(path, Walk::ExistingPrefix, |_| Ok(())).map(drop)
}

pub fn ensure_dir(path: &Path) -> Result<()> {
    walk(path, Walk::Create, |_| Ok(())).map(drop)
}

/// Directory locks have no mutable lock-file name, including in dry runs.
/// Multiple aliases of the same directory must share one open file description.
pub fn lock_job(paths: &[&Path], dry_run: bool) -> Result<Vec<File>> {
    let mut dirs = BTreeMap::<Id, (File, bool)>::new();
    for path in paths {
        let leaf = walk(path, Walk::ExistingPrefix, |ancestor| {
            dirs.entry(id(&ancestor.metadata()?))
                .or_insert((ancestor.try_clone()?, false));
            Ok(())
        })?;
        dirs.insert(id(&leaf.metadata()?), (leaf, !dry_run));
    }
    dirs.into_values()
        .map(|(dir, exclusive)| {
            let result = if exclusive {
                dir.try_lock()
            } else {
                dir.try_lock_shared()
            };
            result.map_err(|e| {
                FlowError::Other(format!(
                    "cannot lock job directories (another Flow instance may be running): {e}"
                ))
            })?;
            Ok(dir)
        })
        .collect()
}

fn split(path: &Path) -> Result<(&Path, &OsStr)> {
    let name = path
        .file_name()
        .ok_or_else(|| FlowError::Other(format!("expected a file name: {}", path.display())))?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok((dir, name))
}

fn regular(dir: &File, name: &OsStr) -> Result<File> {
    let file = File::from(fs::openat(
        dir,
        name,
        OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::RDONLY,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        return Err(FlowError::Other(format!(
            "not a regular file: {}",
            name.to_string_lossy()
        )));
    }
    Ok(file)
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        file.as_raw_fd()
    ))
}

pub struct Source {
    path: PathBuf,
    parent: File,
    name: OsString,
    file: File,
    initial: Metadata,
}

impl Source {
    pub fn open(path: &Path) -> Result<Self> {
        let (dir, name) = split(path)?;
        let parent = directory(dir)?;
        let file = regular(&parent, name)
            .map_err(|e| FlowError::Other(format!("open {}: {e}", path.display())))?;
        let initial = file.metadata()?;
        Ok(Self {
            path: path.to_owned(),
            parent,
            name: name.to_owned(),
            file,
            initial,
        })
    }

    pub fn metadata(&self) -> &Metadata {
        &self.initial
    }

    pub fn reader(&self) -> Result<File> {
        // Reopen the descriptor with its own file offset, not a pathname that
        // another writer might have replaced.
        Ok(File::open(self.child_path())?)
    }

    pub fn child_path(&self) -> PathBuf {
        fd_path(&self.file)
    }

    pub fn check(&self) -> Result<()> {
        let (dir, _) = split(&self.path)?;
        let live = directory(dir)?;
        if id(&live.metadata()?) != id(&self.parent.metadata()?)
            || !current(&self.initial, &self.file.metadata()?)
            || !current(&self.initial, &regular(&live, &self.name)?.metadata()?)
        {
            return Err(changed(&self.path));
        }
        Ok(())
    }

    // Keep superseded originals until the operator has verified their outputs.
    // A writer with an open fd cannot lose its later writes to an unlink.
    pub fn archive(&self) -> Result<()> {
        let recovery = self.recovery_dir()?;
        self.check()?;
        fs::renameat_with(
            &self.parent,
            &self.name,
            &recovery.slot,
            &self.name,
            RenameFlags::NOREPLACE,
        )?;
        recovery.finish(self)
    }

    fn recovery_dir(&self) -> Result<Recovery> {
        self.check()?;
        let base = OsStr::new(".flow-recovery");
        match fs::mkdirat(&self.parent, base, Mode::RWXU) {
            Ok(()) => self.parent.sync_all()?,
            Err(Errno::EXIST) => (),
            Err(e) => return Err(e.into()),
        }
        let recovery = dir_at(&self.parent, base)?;
        check_private(&recovery)?;
        let name = unique_id()?;
        let pending = format!(
            "pending-{}-{}-{name}",
            self.initial.dev(),
            self.initial.ino()
        );
        fs::mkdirat(&recovery, &pending, Mode::RWXU)?;
        recovery.sync_all()?;
        let slot = dir_at(&recovery, OsStr::new(&pending))?;
        self.file.sync_all()?;
        Ok(Recovery {
            base: recovery,
            slot,
            pending,
            name,
        })
    }
}

// An interrupted exchange can leave either the candidate or the original in
// the slot. Keep the expected original's device and inode in its pending name.
// Only verified originals get the conventional <id>/<original name> layout.
struct Recovery {
    base: File,
    slot: File,
    pending: String,
    name: String,
}

impl Recovery {
    fn stage(&self, tmp: &mut Staged, source: &Source) -> Result<()> {
        tmp.prepare(&source.parent)?;
        fs::renameat_with(
            &tmp.parent,
            &tmp.name,
            &self.slot,
            &source.name,
            RenameFlags::NOREPLACE,
        )?;
        tmp.pending = false;
        self.slot.sync_all()?;
        tmp.parent.sync_all()?;
        Ok(())
    }

    fn exchange(&self, tmp: &Staged, source: &Source) -> Result<()> {
        source.check()?;
        if id(&tmp.file.metadata()?) != id(&regular(&self.slot, &source.name)?.metadata()?) {
            return Err(changed(&source.path));
        }
        fs::renameat_with(
            &self.slot,
            &source.name,
            &source.parent,
            &source.name,
            RenameFlags::EXCHANGE,
        )?;
        Ok(())
    }

    fn finish(self, source: &Source) -> Result<()> {
        self.slot.sync_all()?;
        source.parent.sync_all()?;
        if !same_content(
            &source.initial,
            &regular(&self.slot, &source.name)?.metadata()?,
        ) || id(&self.slot.metadata()?)
            != id(&dir_at(&self.base, OsStr::new(&self.pending))?.metadata()?)
        {
            return Err(FlowError::Other(format!(
                "{} changed during commit; inspect .flow-recovery/{}",
                source.path.display(),
                self.pending
            )));
        }
        fs::renameat_with(
            &self.base,
            &self.pending,
            &self.base,
            &self.name,
            RenameFlags::NOREPLACE,
        )?;
        self.base.sync_all()?;
        Ok(())
    }
}

fn check_private(dir: &File) -> Result<()> {
    let meta = dir.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(FlowError::Other(
            "expected a private directory owned by this user".into(),
        ));
    }
    Ok(())
}

pub fn ensure_private_dir(path: &Path) -> Result<()> {
    check_private(&walk(path, Walk::Create, |_| Ok(()))?)
}

fn unique_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    if rustix::rand::getrandom(&mut bytes[..], rustix::rand::GetRandomFlags::empty())?
        != bytes.len()
    {
        return Err(FlowError::Other("cannot create temporary name".into()));
    }
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

pub fn rename(source: &Source, dst: &Path) -> Result<()> {
    let (dir, name) = split(dst)?;
    let parent = directory(dir)?;
    source.file.sync_all()?;
    source.check()?;
    fs::renameat_with(
        &source.parent,
        &source.name,
        &parent,
        name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|e| {
        FlowError::Other(format!(
            "cannot move to {} without overwriting: {e}",
            dst.display()
        ))
    })?;
    parent.sync_all()?;
    source.parent.sync_all()?;
    if !same_content(&source.initial, &regular(&parent, name)?.metadata()?) {
        return Err(changed(dst));
    }
    Ok(())
}

/// Child processes write through a descriptor reference; the random directory
/// entry is needed only for atomic publication. Never drop a replaced name.
pub struct Staged {
    parent: File,
    file: File,
    name: String,
    path: PathBuf,
    pending: bool,
}
impl Staged {
    pub fn writer(&mut self) -> &mut File {
        &mut self.file
    }

    pub fn restore_timestamps(&self, original: &Metadata) -> Result<()> {
        let times = std::fs::FileTimes::new()
            .set_accessed(original.accessed()?)
            .set_modified(original.modified()?);
        self.file
            .set_times(times)
            .map_err(|e| FlowError::Other(format!("restore timestamps failed: {e}")))
    }

    fn prepare(&self, dest: &File) -> Result<()> {
        self.file.sync_all()?;
        let meta = self.file.metadata()?;
        if meta.nlink() != 1
            || id(&self.parent.metadata()?) != id(&dest.metadata()?)
            || !current(
                &meta,
                &regular(&self.parent, OsStr::new(&self.name))?.metadata()?,
            )
        {
            return Err(changed(&self.path));
        }
        Ok(())
    }
}
impl std::ops::Deref for Staged {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}
impl AsRef<Path> for Staged {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}
impl AsRef<OsStr> for Staged {
    fn as_ref(&self) -> &OsStr {
        self.path.as_os_str()
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        if self.pending {
            if let (Ok(ours), Ok(meta)) = (
                self.file.metadata(),
                fs::statat(&self.parent, &self.name, AtFlags::SYMLINK_NOFOLLOW),
            ) {
                if (meta.st_dev, meta.st_ino) == id(&ours) {
                    let _ = fs::unlinkat(&self.parent, &self.name, AtFlags::empty());
                }
            }
        }
    }
}

pub fn temp_file(dir: &Path, suffix: &str) -> Result<Staged> {
    if suffix.contains('/') {
        return Err(FlowError::Other("invalid suffix".into()));
    }
    let parent = directory(dir)?;
    let name = format!(".flow_temp_{}{}", unique_id()?, suffix);
    let file = File::from(fs::openat(
        &parent,
        &name,
        OFlags::RDWR | OFlags::EXCL | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )?);
    let path = fd_path(&file);
    Ok(Staged {
        parent,
        file,
        name,
        path,
        pending: true,
    })
}

pub fn publish(mut tmp: Staged, dst: &Path) -> Result<()> {
    let (dir, name) = split(dst)?;
    let parent = directory(dir)?;
    tmp.prepare(&parent)?;
    fs::renameat_with(
        &tmp.parent,
        &tmp.name,
        &parent,
        name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|e| {
        FlowError::Other(format!(
            "cannot publish {} without overwriting: {e}",
            dst.display()
        ))
    })?;
    tmp.pending = false;
    parent.sync_all()?;
    if !same_content(&tmp.file.metadata()?, &regular(&parent, name)?.metadata()?) {
        return Err(changed(dst));
    }
    Ok(())
}

/// Keep the live name continuously present. An unpublished slot remains
/// marked pending across both sides of the atomic exchange.
pub fn replace(mut tmp: Staged, source: &Source) -> Result<()> {
    let recovery = source.recovery_dir()?;
    recovery.stage(&mut tmp, source)?;
    recovery.exchange(&tmp, source)?;
    recovery.finish(source)
}

pub fn copy(source: &Source, dst: &Path, cancel: &AtomicBool) -> Result<()> {
    check_cancel(cancel)?;
    let (dir, _) = split(dst)?;
    let mut tmp = temp_file(dir, ".copy")?;
    let mut input = source.reader()?;
    let mut buf = vec![0; 1024 * 1024];
    loop {
        check_cancel(cancel)?;
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        tmp.writer().write_all(&buf[..n])?;
    }
    if tmp.file.metadata()?.len() != source.metadata().len() {
        return Err(changed(&source.path));
    }
    tmp.restore_timestamps(source.metadata())?;
    source.check()?;
    check_cancel(cancel)?;
    publish(tmp, dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs as stdfs, os::unix::fs::symlink};

    #[test]
    fn locks_cover_nested_jobs_even_if_their_directories_are_created_later() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        let other = root.join("other");
        let planned = media.join("future");
        ensure_dir(&media).unwrap();
        ensure_dir(&other).unwrap();
        let existing = media.join(".flow.lock");
        stdfs::write(&existing, b"leave me alone").unwrap();
        let a = lock_job(&[&media], true).unwrap();
        let b = lock_job(&[&planned], true).unwrap();
        assert!(!planned.exists());
        assert!(lock_job(&[&media], false).is_err());
        drop((a, b));
        let live = lock_job(&[&planned, &media, &media], false).unwrap();
        ensure_dir(&planned).unwrap();
        assert!(lock_job(&[&planned], false).is_err());
        assert!(lock_job(&[root], false).is_err());
        assert!(lock_job(&[&media], true).is_err());
        assert!(lock_job(&[&other], false).is_ok());
        drop(live);
        assert!(lock_job(&[root], false).is_ok());
        assert_eq!(stdfs::read(existing).unwrap(), b"leave me alone");
        assert_eq!(stdfs::read_dir(&planned).unwrap().count(), 0);
    }

    #[test]
    fn exchange_and_archive_retain_each_original_even_for_an_open_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("camera.mp4");
        let mut writing = File::create(&path).unwrap();
        writing.write_all(b"v1").unwrap();
        let mut next = temp_file(dir.path(), ".mp4").unwrap();
        next.writer().write_all(b"v2").unwrap();
        replace(next, &Source::open(&path).unwrap()).unwrap();
        writing.write_all(b"-tail").unwrap();
        assert_eq!(stdfs::read(&path).unwrap(), b"v2");
        Source::open(&path).unwrap().archive().unwrap();
        assert!(!path.exists());
        let recovery = dir.path().join(".flow-recovery");
        assert_eq!(recovery.metadata().unwrap().mode() & 0o077, 0);
        let mut saved: Vec<_> = stdfs::read_dir(recovery)
            .unwrap()
            .map(|entry| stdfs::read(entry.unwrap().path().join("camera.mp4")).unwrap())
            .collect();
        saved.sort();
        assert_eq!(saved, [b"v1-tail".to_vec(), b"v2".to_vec()]);
    }

    #[test]
    fn failed_exchange_never_labels_the_candidate_as_an_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("media.b3");
        stdfs::write(&path, b"original").unwrap();
        let source = Source::open(&path).unwrap();
        let mut staged = temp_file(dir.path(), ".b3").unwrap();
        staged.writer().write_all(b"candidate").unwrap();
        let slot = source.recovery_dir().unwrap();
        let base = dir.path().join(".flow-recovery");
        let pending = base.join(&slot.pending);
        let committed = base.join(&slot.name);
        slot.stage(&mut staged, &source).unwrap();
        stdfs::write(&path, b"updated concurrently").unwrap();
        assert!(slot.exchange(&staged, &source).is_err());
        assert!(slot.finish(&source).is_err());
        assert!(pending
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("pending-"));
        assert_eq!(stdfs::read(pending.join("media.b3")).unwrap(), b"candidate");
        assert_eq!(stdfs::read(path).unwrap(), b"updated concurrently");
        assert!(!committed.exists());
    }

    #[test]
    fn interrupted_exchange_keeps_identity_until_original_is_verified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("camera.mp4");
        stdfs::write(&path, b"original").unwrap();
        let source = Source::open(&path).unwrap();
        let mut staged = temp_file(dir.path(), ".mp4").unwrap();
        staged.writer().write_all(b"candidate").unwrap();
        let slot = source.recovery_dir().unwrap();
        let base = dir.path().join(".flow-recovery");
        let (dev, ino) = id(source.metadata());
        let pending = base.join(format!("pending-{dev}-{ino}-{}", slot.name));
        let committed = base.join(&slot.name);
        slot.stage(&mut staged, &source).unwrap();
        assert_ne!(
            id(&pending.join("camera.mp4").metadata().unwrap()),
            (dev, ino)
        );
        slot.exchange(&staged, &source).unwrap();
        assert_eq!(
            id(&pending.join("camera.mp4").metadata().unwrap()),
            (dev, ino)
        );
        assert_eq!(stdfs::read(&path).unwrap(), b"candidate");
        assert!(!committed.exists());
        slot.finish(&source).unwrap();
        assert_eq!(
            stdfs::read(committed.join("camera.mp4")).unwrap(),
            b"original"
        );
        assert!(!pending.exists());
    }

    #[test]
    fn changed_source_and_existing_destinations_fail_without_data_loss() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        stdfs::write(&src, b"one").unwrap();
        stdfs::write(&dst, b"reserved").unwrap();
        let s = Source::open(&src).unwrap();
        assert!(rename(&s, &dst).is_err());
        assert!(copy(&s, &dst, &AtomicBool::new(false)).is_err());
        let mut file = File::options().append(true).open(&src).unwrap();
        file.write_all(b"+").unwrap();
        assert!(s.archive().is_err());
        assert!(copy(&s, &dir.path().join("new"), &AtomicBool::new(false)).is_err());
        assert_eq!(stdfs::read(&src).unwrap(), b"one+");
        assert_eq!(stdfs::read(&dst).unwrap(), b"reserved");
        assert_eq!(stdfs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn replaced_staging_entry_is_neither_published_nor_removed_by_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let mut staged = temp_file(dir.path(), ".copy").unwrap();
        staged.writer().write_all(b"work in progress").unwrap();
        let temp_path = dir.path().join(&staged.name);
        let dest = dir.path().join("complete.mp4");
        stdfs::rename(&temp_path, dir.path().join("moved")).unwrap();
        stdfs::write(&temp_path, b"other file").unwrap();
        assert!(publish(staged, &dest).is_err());
        assert!(!dest.exists());
        assert_eq!(stdfs::read(temp_path).unwrap(), b"other file");
    }

    #[test]
    fn reject_links_and_recheck_parent_before_publish() {
        let dir = tempfile::tempdir().unwrap();
        let safe = dir.path().join("safe");
        let other = dir.path().join("other");
        ensure_dir(&safe).unwrap();
        ensure_dir(&other).unwrap();
        stdfs::write(other.join("data"), b"keep").unwrap();
        symlink(other.join("data"), safe.join("link")).unwrap();
        assert!(Source::open(&safe.join("link")).is_err());
        let temp = temp_file(&safe, ".copy").unwrap();
        stdfs::rename(&safe, dir.path().join("old")).unwrap();
        symlink(&other, &safe).unwrap();
        assert!(ensure_dir(&safe.join("new")).is_err());
        assert!(Source::open(&safe.join("data")).is_err());
        assert!(publish(temp, &safe.join("new")).is_err());
        assert!(!other.join("new").exists());
        assert_eq!(stdfs::read_dir(dir.path().join("old")).unwrap().count(), 1);
    }
}
