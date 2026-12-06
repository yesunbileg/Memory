//! Restore a locally owned, closed v3 backup into a new private archive.

use memory_rust_catalog::{
    SCHEMA_VERSION, archive_status, backup_archive, restore_archive, storage,
};
use rusqlite::{Connection, OpenFlags};
use rustix::{
    fd::OwnedFd,
    fs::{self as rx, AtFlags, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, Metadata},
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

use super::{
    output,
    protected_backup::{STAGED, Stage, directory, same_directory, suffix, vacant},
};

const FAILED: &str = "The native restore could not disconnect the staged copy";
const DESTINATION: &str = "Restore requires a new archive path and workspace";

fn fingerprint(a: &Metadata) -> (u64, u64, u32, u32, u64, u64, i64, i64, i64, i64) {
    (
        a.dev(),
        a.ino(),
        a.mode(),
        a.uid(),
        a.nlink(),
        a.len(),
        a.mtime(),
        a.mtime_nsec(),
        a.ctime(),
        a.ctime_nsec(),
    )
}

fn same_source(opened: &File, path: &Path, expected: &Metadata) -> bool {
    opened
        .metadata()
        .is_ok_and(|m| fingerprint(&m) == fingerprint(expected))
        && path
            .symlink_metadata()
            .is_ok_and(|m| fingerprint(&m) == fingerprint(expected))
}

fn closed(parent: &File, leaf: &std::ffi::OsStr) -> bool {
    ["-wal", "-shm", "-journal"].into_iter().all(|end| {
        matches!(
            rx::statat(parent, suffix(leaf, end), AtFlags::SYMLINK_NOFOLLOW),
            Err(Errno::NOENT)
        )
    })
}

struct RecoveryWorkspace<'a> {
    parent: &'a File,
    name: OsString,
    root: Option<OwnedFd>,
    prior: Option<OwnedFd>,
    files: Vec<String>,
    keep: bool,
}

impl<'a> RecoveryWorkspace<'a> {
    fn create(
        parent: &'a File,
        name: &OsStr,
        recovery: Vec<(String, Vec<u8>)>,
    ) -> Result<Self, &'static str> {
        let directory_mode = Mode::RUSR | Mode::WUSR | Mode::XUSR;
        let dir_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY;
        rx::mkdirat(parent, name, directory_mode).map_err(|e| {
            if e == Errno::EXIST {
                DESTINATION
            } else {
                FAILED
            }
        })?;
        let mut work = Self {
            parent,
            name: name.to_owned(),
            root: None,
            prior: None,
            files: Vec::new(),
            keep: false,
        };
        work.root = Some(rx::openat(parent, name, dir_flags, Mode::empty()).map_err(|_| FAILED)?);
        let root = work.root.as_ref().ok_or(FAILED)?;
        if !recovery.is_empty() {
            rx::mkdirat(root, "prior-sync", directory_mode).map_err(|_| FAILED)?;
            work.prior =
                Some(rx::openat(root, "prior-sync", dir_flags, Mode::empty()).map_err(|_| FAILED)?);
            let prior = work.prior.as_ref().ok_or(FAILED)?;
            for (title, bytes) in recovery {
                let mut file = File::from(
                    rx::openat(
                        prior,
                        title.as_str(),
                        OFlags::WRONLY
                            | OFlags::CREATE
                            | OFlags::EXCL
                            | OFlags::NOFOLLOW
                            | OFlags::CLOEXEC,
                        Mode::RUSR | Mode::WUSR,
                    )
                    .map_err(|_| FAILED)?,
                );
                work.files.push(title);
                file.write_all(&bytes).map_err(|_| FAILED)?;
                file.sync_all().map_err(|_| FAILED)?;
            }
            rx::fsync(prior).map_err(|_| FAILED)?;
        }
        rx::fsync(root).map_err(|_| FAILED)?;
        Ok(work)
    }
}

impl Drop for RecoveryWorkspace<'_> {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Some(prior) = &self.prior {
            for file in &self.files {
                let _ = rx::unlinkat(prior, file.as_str(), AtFlags::empty());
            }
        }
        if let Some(root) = &self.root {
            let _ = rx::unlinkat(root, "prior-sync", AtFlags::REMOVEDIR);
        }
        let _ = rx::unlinkat(self.parent, &self.name, AtFlags::REMOVEDIR);
    }
}

pub(super) fn run(backup: &Path, destination: &Path) -> Option<ExitCode> {
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 {
        return None;
    }
    let source_parent = directory(backup.parent()?, uid)?;
    let leaf = backup.file_name()?;
    let mut file = File::from(
        rx::openat(
            &source_parent,
            leaf,
            OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .ok()?,
    );
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || !same_source(&file, backup, &meta)
        || !closed(&source_parent, leaf)
    {
        return None;
    }
    let mut header = [0; 100];
    file.read_exact(&mut header).ok()?;
    if &header[..16] != b"SQLite format 3\0" || header[18..20] != [1, 1] {
        return None;
    }
    let db = Connection::open_with_flags(
        backup,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(Duration::from_millis(250)).ok()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    db.progress_handler(1000, Some(move || Instant::now() >= deadline));
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .ok()?;
    let source_version: i64 = db
        .pragma_query_value(None, "data_version", |r| r.get(0))
        .ok()?;
    let tx = db.unchecked_transaction().ok()?;
    let schema: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .ok()?;
    if schema != SCHEMA_VERSION
        || tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                      WHERE type='trigger' OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))
                  OR (SELECT count(*) > 256 OR COALESCE(sum(length(o.snapshot)),0) > 16777216
                         OR COALESCE(sum(CASE WHEN typeof(o.snapshot)!='blob' THEN 1 ELSE 0 END),0)>0
                      FROM main.sync_jobs j LEFT JOIN main.outbound_revisions o
                      ON o.segment_id=j.segment_id AND o.revision=j.revision
                      WHERE j.stage NOT IN ('done','superseded','cleanup','missing'))",
                [],
                |r| r.get::<_, bool>(0),
            )
            .ok()?
    {
        // Unsupported historical/large inputs retain their portable path.
        // Native preflight has not touched the destination.
        return None;
    }
    let parent_path = destination.parent()?;
    let parent = directory(parent_path, uid)?;
    let filename = destination.file_name()?;
    let workspace = suffix(filename, ".files");
    let result = (|| {
        match rx::statat(&parent, &workspace, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => (),
            _ => return Err(DESTINATION),
        }
        vacant(&parent, filename)?;
        let stage = Stage::create(&parent, "restore")?;
        let stage_root = parent_path.join(&stage.name);
        let staged = stage_root.join(STAGED);
        let stage_fd = stage.fd.as_ref().ok_or(FAILED)?;
        let stage_dir = File::from(stage_fd.try_clone().map_err(|_| FAILED)?);
        if !same_directory(&stage_dir, &stage_root)
            || !same_source(&file, backup, &meta)
            || !closed(&source_parent, leaf)
        {
            return Err(FAILED);
        }
        let (_, recovery) =
            backup_archive::copy_closed_for_restore(&tx, &staged).map_err(|_| FAILED)?;
        tx.rollback().map_err(|_| FAILED)?;
        if !same_source(&file, backup, &meta)
            || !closed(&source_parent, leaf)
            || db
                .pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
                .map_err(|_| FAILED)?
                != source_version
        {
            return Err("Backup changed during restore; no archive was published");
        }
        restore_archive::detach_staged_restore(&staged).map_err(|_| FAILED)?;
        let status =
            storage::inspect_detached_snapshot(&staged, |tx| archive_status::cli_pretty(tx, false))
                .map_err(|_| FAILED)?;
        let json = String::from_utf8(status).map_err(|_| FAILED)?;
        let wrapped = json.trim_end_matches('\n').replace('\n', "\n  ");
        let report = format!(
            "{{\n  \"restored\": {},\n  \"status\": {wrapped}\n}}\n",
            serde_json::Value::String(destination.to_str().ok_or(FAILED)?.to_owned()),
        );
        let staged_file = File::from(
            rx::openat(
                stage_fd,
                STAGED,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| FAILED)?,
        );
        staged_file.sync_all().map_err(|_| FAILED)?;
        if !same_directory(&parent, parent_path) || !same_directory(&stage_dir, &stage_root) {
            return Err(FAILED);
        }
        vacant(&parent, filename)?;
        let mut recovery = RecoveryWorkspace::create(&parent, &workspace, recovery)?;
        if rx::linkat(stage_fd, STAGED, &parent, filename, AtFlags::empty()).is_err() {
            return Err(DESTINATION);
        }
        recovery.keep = true;
        parent.sync_all().map_err(
            |_| "Native restore durability unconfirmed; inspect the destination before retrying",
        )?;
        Ok(report)
    })();
    Some(match result {
        Ok(report) => output(report.as_bytes(), ExitCode::SUCCESS),
        Err(message) => output(
            format!(
                "{{\"error\": {{\"code\": \"invalid_configuration\", \"message\": {}}}}}\n",
                serde_json::Value::String(message.to_owned()),
            )
            .as_bytes(),
            ExitCode::FAILURE,
        ),
    })
}
