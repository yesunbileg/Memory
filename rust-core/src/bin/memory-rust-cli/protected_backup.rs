//! Direct backup for a protected WAL archive with an existing cooperative lock.

use rustix::{
    fd::OwnedFd,
    fs::{self as rx, AtFlags, FlockOperation, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    os::unix::fs::MetadataExt,
    path::Path,
    process::ExitCode,
    sync::atomic::{AtomicU64, Ordering},
};

use super::{
    live_show::{self, ProtectedArchive},
    output,
};

pub(super) const STAGED: &str = "candidate.sqlite";
const FAILED: &str = "The verified native backup could not complete; no backup was published";
const EXISTS: &str = "Destination already exists; select a new path";
const SIDECAR: &str = "Destination has an existing SQLite sidecar; select a new path";
static NEXT: AtomicU64 = AtomicU64::new(0);

pub(super) fn suffix(name: &OsStr, tail: &str) -> OsString {
    let mut suffixed = name.to_owned();
    suffixed.push(tail);
    suffixed
}

pub(super) fn directory(path: &Path, uid: u32) -> Option<File> {
    if !path.ancestors().enumerate().all(|(i, entry)| {
        entry.symlink_metadata().is_ok_and(|m| {
            m.is_dir()
                && (m.uid() == 0 || m.uid() == uid)
                && (m.mode() & 0o022 == 0 || m.mode() & 0o1000 != 0)
                && (i != 0 || m.uid() == uid && m.mode() & 0o022 == 0)
        })
    }) {
        return None;
    }
    let fd = rx::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY,
        Mode::empty(),
    )
    .ok()?;
    let fd = File::from(fd);
    same_directory(&fd, path).then_some(fd)
}

pub(super) fn same_directory(fd: &File, path: &Path) -> bool {
    fd.metadata().is_ok_and(|opened| {
        path.symlink_metadata().is_ok_and(|current| {
            (opened.dev(), opened.ino(), opened.mode(), opened.uid())
                == (current.dev(), current.ino(), current.mode(), current.uid())
        })
    })
}

pub(super) fn vacant(parent: &File, filename: &OsStr) -> Result<(), &'static str> {
    for ending in ["-wal", "-shm", "-journal", ""] {
        match rx::statat(parent, suffix(filename, ending), AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => (),
            Ok(_) if ending.is_empty() => return Err(EXISTS),
            Ok(_) => return Err(SIDECAR),
            _ => return Err(FAILED),
        }
    }
    Ok(())
}

pub(super) struct Stage<'a> {
    parent: &'a File,
    pub(super) name: String,
    pub(super) fd: Option<OwnedFd>,
}

impl<'a> Stage<'a> {
    pub(super) fn create(parent: &'a File, purpose: &str) -> Result<Self, &'static str> {
        let name = format!(
            ".memory-rust-{purpose}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        rx::mkdirat(parent, name.as_str(), Mode::RUSR | Mode::WUSR | Mode::XUSR)
            .map_err(|_| FAILED)?;
        let mut stage = Self {
            parent,
            name,
            fd: None,
        };
        stage.fd = Some(
            rx::openat(
                parent,
                stage.name.as_str(),
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY,
                Mode::empty(),
            )
            .map_err(|_| FAILED)?,
        );
        Ok(stage)
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if let Some(fd) = &self.fd {
            let _ = rx::unlinkat(fd, STAGED, AtFlags::empty());
        }
        let _ = rx::unlinkat(self.parent, self.name.as_str(), AtFlags::REMOVEDIR);
    }
}

pub(super) fn run(
    archive: Option<&ProtectedArchive>,
    source: &Path,
    chosen: &Path,
) -> Option<ExitCode> {
    let uid = rustix::process::geteuid().as_raw();
    let parent_path = chosen.parent()?;
    let destination = chosen.file_name()?;
    let parent = directory(parent_path, uid)?;
    let lock_path = suffix(source.as_os_str(), ".sync.lock");
    let lock_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let lock = match rx::open(&lock_path, lock_flags, Mode::empty()) {
        Ok(existing) => existing,
        Err(Errno::NOENT) if archive.is_none() => {
            // Match the portable owner's permanent cooperative lock on an
            // ordinary fresh archive, after a successful native preflight.
            let source_parent = directory(source.parent()?, uid)?;
            let lock_name = Path::new(&lock_path).file_name()?;
            live_show::inspect_cli_owner(source, false, |_| Ok(()))?.ok()?;
            match rx::openat(
                &source_parent,
                lock_name,
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(created) => {
                    rx::fchmod(&created, Mode::RUSR | Mode::WUSR).ok()?;
                    created
                }
                Err(Errno::EXIST) => {
                    rx::openat(&source_parent, lock_name, lock_flags, Mode::empty()).ok()?
                }
                Err(_) => return None,
            }
        }
        _ => return None,
    };
    let lock = File::from(lock);
    let held = lock.metadata().ok()?;
    let still_named = || {
        Path::new(&lock_path).symlink_metadata().is_ok_and(|m| {
            (m.dev(), m.ino(), m.mode(), m.uid(), m.nlink())
                == (
                    held.dev(),
                    held.ino(),
                    held.mode(),
                    held.uid(),
                    held.nlink(),
                )
        })
    };
    if !(held.is_file()
        && held.uid() == uid
        && held.mode() & 0o7777 == 0o600
        && held.nlink() == 1
        && still_named())
    {
        return None;
    }
    if rx::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
        return Some(output(
            b"{\"error\": {\"code\": \"operation_failed\", \"message\": \"Operation failed; archive retained. Check configuration and retry.\"}}\n",
            ExitCode::FAILURE,
        ));
    }
    let result: Result<Option<()>, &'static str> = (|| {
        vacant(&parent, destination)?;
        let stage = Stage::create(&parent, "backup")?;
        let stage_fd = stage.fd.as_ref().ok_or(FAILED)?;
        let stage_dir = File::from(stage_fd.try_clone().map_err(|_| FAILED)?);
        let stage_path = parent_path.join(&stage.name);
        if !same_directory(&stage_dir, &stage_path) {
            return Err(FAILED);
        }
        // Commit only after the protected reader has rechecked the snapshot
        // and released its read transaction; nothing is externally visible yet.
        let stage_file = stage_path.join(STAGED);
        let copy = |tx: &rusqlite::Transaction<'_>| {
            memory_rust_catalog::backup_archive::backup_pinned(tx, &stage_file)
        };
        if let Some(archive) = archive {
            archive.inspect(copy).map_err(|_| FAILED)?;
        } else if let Some(result) = live_show::inspect_cli_owner(source, true, copy) {
            result.map_err(|code| {
                if code == "live_show_archive_changed" {
                    "Archive changed during backup; no backup was published"
                } else {
                    FAILED
                }
            })?;
        } else {
            return Ok(None);
        }
        if !same_directory(&parent, parent_path)
            || !same_directory(&stage_dir, &stage_path)
            || !still_named()
        {
            return Err(FAILED);
        }
        vacant(&parent, destination)?;
        rx::linkat(stage_fd, STAGED, &parent, destination, AtFlags::empty())
            .map_err(|e| if e == Errno::EXIST { EXISTS } else { FAILED })?;
        parent.sync_all().map_err(
            |_| "Native backup durability unconfirmed; inspect the destination before retrying",
        )?;
        Ok(Some(()))
    })();
    Some(match result {
        Ok(None) => return None,
        Ok(Some(())) => output(
            format!(
                "{{\n  \"backup\": {},\n  \"schema\": {}\n}}\n",
                serde_json::Value::String(chosen.to_string_lossy().into_owned()),
                memory_rust_catalog::SCHEMA_VERSION,
            )
            .as_bytes(),
            ExitCode::SUCCESS,
        ),
        Err(reason) => output(
            format!(
                "{{\"error\": {{\"code\": \"invalid_configuration\", \"message\": {}}}}}\n",
                serde_json::Value::String(reason.to_owned()),
            )
            .as_bytes(),
            ExitCode::FAILURE,
        ),
    })
}
