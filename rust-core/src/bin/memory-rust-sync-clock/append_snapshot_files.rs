//! Private, no-clobber publication of exactly the sealed outbound bytes.
use rustix::{
    fs::{self as rx, AtFlags, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{Read, Write},
    path::Path,
};

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const OPEN: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const DIR_MODE: Mode = Mode::RUSR.union(Mode::WUSR).union(Mode::XUSR);
const FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);

/// Derived from Store.workspace_for, then the ordinary CLI's fixed sync leaf.
pub(crate) struct Scope {
    parent: File,
    workspace_name: OsString,
    uid: u32,
}

#[derive(Clone, Copy)]
pub(super) enum PublishError {
    Conflict,
    Unavailable,
}

fn private_dir(f: &File, uid: u32) -> bool {
    rx::fstat(f).is_ok_and(|s| s.st_uid == uid && s.st_mode & 0o7777 == 0o700)
}

fn named_dir(parent: &File, name: &OsStr, fd: &File, uid: u32) -> bool {
    private_dir(fd, uid)
        && rx::fstat(fd).is_ok_and(|opened| {
            rx::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|named| {
                (opened.st_dev, opened.st_ino, opened.st_mode, opened.st_uid)
                    == (named.st_dev, named.st_ino, named.st_mode, named.st_uid)
            })
        })
}

fn child(parent: &File, name: &OsStr, uid: u32, create: bool) -> Option<Option<File>> {
    let bare = match rx::openat(parent, name, DIR, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) if !create => return Some(None),
        Err(Errno::NOENT) => {
            let created = match rx::mkdirat(parent, name, DIR_MODE) {
                Ok(()) => true,
                Err(Errno::EXIST) => false,
                Err(_) => return None,
            };
            let fd = rx::openat(parent, name, DIR, Mode::empty()).ok()?;
            if created {
                rx::fchmod(&fd, DIR_MODE).ok()?;
            }
            fd
        }
        Err(_) => return None,
    };
    let fd = File::from(bare);
    named_dir(parent, name, &fd, uid).then_some(Some(fd))
}

impl Scope {
    pub(crate) fn open(archive: &Path) -> Option<Self> {
        let uid = geteuid().as_raw();
        let parent = File::from(rx::open(archive.parent()?, DIR, Mode::empty()).ok()?);
        // The shared archive owner checks allowed parent inode/mode as well.
        if !private_dir(&parent, uid) {
            return None;
        }
        let mut workspace_name = archive.file_name()?.to_owned();
        workspace_name.push(".files");
        if let Some(workspace) = child(&parent, &workspace_name, uid, false)? {
            child(&workspace, OsStr::new("sync"), uid, false)?;
        }
        Some(Self {
            parent,
            workspace_name,
            uid,
        })
    }

    /// Adapt the existing private no-clobber stage to one prequeue snapshot.
    /// Still requires the caller's retained archive lease and outer transaction.
    pub(crate) fn stage_one(
        &self,
        archive: &Path,
        title: &str,
        raw: &[u8],
    ) -> Result<(), memory_rust_catalog::local_sync_prequeue::Error> {
        use memory_rust_catalog::local_sync_prequeue::Error::FileStage;
        let mut expected = archive.file_name().ok_or(FileStage)?.to_owned();
        expected.push(".files");
        let (segment, revision, prefix) = title
            .strip_suffix(".md")
            .and_then(|name| name.rsplit_once('-'))
            .and_then(|(stem, prefix)| {
                stem.split_once("-r")
                    .map(|(segment, revision)| (segment, revision, prefix))
            })
            .ok_or(FileStage)?;
        let canonical = segment.strip_prefix("SEG-").ok_or(FileStage)?;
        if expected != self.workspace_name
            || !(3..=18).contains(&canonical.len())
            || !canonical.bytes().all(|b| b.is_ascii_digit())
            || !revision
                .parse::<i64>()
                .is_ok_and(|r| r > 0 && r.to_string() == revision)
            || raw.is_empty()
            || raw.len() > 2 * 1024 * 1024
            || prefix != &format!("{:x}", Sha256::digest(raw))[..16]
        {
            return Err(FileStage);
        }
        self.stage(archive, [(title, raw)]).map_err(|_| FileStage)
    }

    pub(super) fn stage<'a>(
        &self,
        archive: &Path,
        files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Result<(), (PublishError, usize)> {
        use PublishError::Unavailable;
        let path = archive.parent().ok_or((Unavailable, 0))?;
        let parent_named = || {
            rx::fstat(&self.parent).is_ok_and(|opened| {
                rx::statat(rx::CWD, path, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|named| {
                    (opened.st_dev, opened.st_ino, opened.st_mode, opened.st_uid)
                        == (named.st_dev, named.st_ino, named.st_mode, named.st_uid)
                })
            })
        };
        if !parent_named() {
            return Err((Unavailable, 0));
        }
        let workspace = child(&self.parent, &self.workspace_name, self.uid, true)
            .flatten()
            .ok_or((Unavailable, 0))?;
        let leaf = OsStr::new("sync");
        let sync = child(&workspace, leaf, self.uid, true)
            .flatten()
            .ok_or((Unavailable, 0))?;
        let bound = || {
            parent_named()
                && named_dir(&self.parent, &self.workspace_name, &workspace, self.uid)
                && named_dir(&workspace, leaf, &sync, self.uid)
        };
        if !bound() {
            return Err((Unavailable, 0));
        }
        for (index, (title, raw)) in files.into_iter().enumerate() {
            publish(&sync, title, raw, self.uid, index).map_err(|e| (e, index))?;
            if !bound() {
                return Err((Unavailable, index));
            }
        }
        sync.sync_all()
            .and_then(|()| workspace.sync_all())
            .and_then(|()| self.parent.sync_all())
            .map_err(|_| (Unavailable, 0))?;
        if !bound() {
            return Err((Unavailable, 0));
        }
        Ok(())
    }
}

// Never follow a substituted symlink or accept a mutable/shared inode. Check
// original bytes and identity again after reading before reusing any entry.
fn exact(dir: &File, title: &str, raw: &[u8], uid: u32) -> Result<bool, PublishError> {
    use PublishError::Conflict;
    let fd = match rx::openat(dir, title, OPEN, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(false),
        Err(_) => return Err(Conflict),
    };
    let f = File::from(fd);
    let before = rx::fstat(&f).map_err(|_| Conflict)?;
    if before.st_uid != uid
        || before.st_mode & 0o177777 != 0o100600
        || before.st_nlink != 1
        || before.st_size as usize != raw.len()
    {
        return Err(Conflict);
    }
    let mut observed = Vec::with_capacity(raw.len());
    (&f).take(raw.len() as u64 + 1)
        .read_to_end(&mut observed)
        .map_err(|_| Conflict)?;
    let after = rx::statat(dir, title, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| Conflict)?;
    if observed != raw
        || (
            before.st_dev,
            before.st_ino,
            before.st_mode,
            before.st_uid,
            before.st_nlink,
            before.st_size,
            before.st_ctime,
            before.st_ctime_nsec,
        ) != (
            after.st_dev,
            after.st_ino,
            after.st_mode,
            after.st_uid,
            after.st_nlink,
            after.st_size,
            after.st_ctime,
            after.st_ctime_nsec,
        )
    {
        return Err(Conflict);
    }
    f.sync_all().map_err(|_| PublishError::Unavailable)?;
    Ok(true)
}

fn publish(
    dir: &File,
    title: &str,
    raw: &[u8],
    uid: u32,
    index: usize,
) -> Result<(), PublishError> {
    use PublishError::{Conflict, Unavailable};
    if exact(dir, title, raw, uid)? {
        return Ok(());
    }
    let tmp = format!(".memory-append-{}-{index}.tmp", std::process::id());
    let mut f = File::from(
        rx::openat(
            dir,
            &tmp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            FILE_MODE,
        )
        .map_err(|_| Unavailable)?,
    );
    let result = (|| {
        rx::fchmod(&f, FILE_MODE).map_err(|_| Unavailable)?;
        f.write_all(raw)
            .and_then(|()| f.sync_all())
            .map_err(|_| Unavailable)?;
        match rx::linkat(dir, &tmp, dir, title, AtFlags::empty()) {
            Ok(()) | Err(Errno::EXIST) => Ok(()),
            Err(_) => Err(Unavailable),
        }
    })();
    rx::unlinkat(dir, &tmp, AtFlags::empty()).map_err(|_| Unavailable)?;
    result?;
    if exact(dir, title, raw, uid)? {
        Ok(())
    } else {
        Err(Conflict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{DirBuilderExt, MetadataExt},
        sync::atomic::{AtomicU64, Ordering},
    };

    #[test]
    fn one_exact_stage_never_clobbers_or_tracks_a_different_archive() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "prequeue-file-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&parent)
            .unwrap();
        let _scratch = Cleanup(parent.clone());
        let archive = parent.join("memory.sqlite");
        let scope = Scope::open(&archive).unwrap();
        let raw = b"masked synthetic snapshot";
        let title = format!(
            "SEG-001-r1-{}.md",
            &format!("{:x}", Sha256::digest(raw))[..16]
        );
        assert!(scope.stage_one(&archive, "../err", raw).is_err());
        assert!(
            scope
                .stage_one(&parent.join("something.sqlite"), &title, raw)
                .is_err()
        );
        assert!(
            scope
                .stage_one(&archive, &title, b"different bytes")
                .is_err()
        );
        let dir = parent.join("memory.sqlite.files/sync");
        assert!(!dir.exists());
        scope.stage_one(&archive, &title, raw).unwrap();
        let path = dir.join(&title);
        let first = path.metadata().unwrap();
        scope.stage_one(&archive, &title, raw).unwrap();
        assert_eq!(first.ino(), path.metadata().unwrap().ino());
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        std::fs::write(&path, b"existing divergent bytes").unwrap();
        assert!(scope.stage_one(&archive, &title, raw).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"existing divergent bytes");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }
}
