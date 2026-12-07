//! Own the explicit, read-only masking migration preview. This cannot apply a
//! migration, open the live archive, verify a provider, or authorize a retry.

use memory_rust_catalog::mask_migration::{MaskMigrationPreview, plan_v4_preview};
use rusqlite::{Connection, DatabaseName};
use rustix::{
    fs::{self as rx, FlockOperation, Mode, OFlags},
    io::Errno,
};
use serde::Serialize;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata},
    io::{Cursor, ErrorKind, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};

use super::output;

const MAX_SNAPSHOT: u64 = 128 * 1024 * 1024;
const UNAVAILABLE: &str = "archive_unavailable";
const CHANGED: &str = "snapshot_changed";
const INVALID: &str = "invalid_snapshot";
const REQUIRED: &str = "snapshot_required";

fn same(before: &Metadata, after: &Metadata) -> bool {
    (
        before.dev(),
        before.ino(),
        before.len(),
        before.mtime(),
        before.mtime_nsec(),
        before.ctime(),
        before.ctime_nsec(),
    ) == (
        after.dev(),
        after.ino(),
        after.len(),
        after.mtime(),
        after.mtime_nsec(),
        after.ctime(),
        after.ctime_nsec(),
    )
}

fn closed(path: &Path) -> Result<(), &'static str> {
    for suffix in [
        "-wal",
        "-shm",
        "-journal",
        ".sync.lock",
        ".publish-request.lock",
        ".publish-worker.lock",
    ] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match fs::symlink_metadata(sidecar) {
            Ok(_) => return Err(REQUIRED),
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(_) => return Err(UNAVAILABLE),
        }
    }
    Ok(())
}

fn read(path: &Path) -> Result<MaskMigrationPreview, &'static str> {
    closed(path)?;
    let before = fs::symlink_metadata(path).map_err(|_| UNAVAILABLE)?;
    if !before.is_file() {
        return Err(UNAVAILABLE);
    }
    let mut file = File::from(
        rx::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| UNAVAILABLE)?,
    );
    let opened = file.metadata().map_err(|_| UNAVAILABLE)?;
    if !opened.is_file() || !same(&before, &opened) {
        return Err(CHANGED);
    }
    let mut head = [0_u8; 100];
    file.read_exact(&mut head).map_err(|error| {
        if error.kind() == ErrorKind::UnexpectedEof {
            "not_memory_archive"
        } else {
            UNAVAILABLE
        }
    })?;
    if &head[..16] != b"SQLite format 3\0" {
        return Err("not_memory_archive");
    }
    if head[18..20] != [1, 1] {
        return Err(REQUIRED);
    }
    rx::flock(&file, FlockOperation::NonBlockingLockShared).map_err(|error| {
        if error == Errno::WOULDBLOCK {
            "snapshot_busy"
        } else {
            INVALID
        }
    })?;
    let locked = file.metadata().map_err(|_| CHANGED)?;
    if !same(&opened, &locked) {
        return Err(CHANGED);
    }
    if locked.uid() != rustix::process::geteuid().as_raw()
        || locked.nlink() != 1
        || locked.mode() & 0o077 != 0
    {
        return Err("snapshot_not_private");
    }
    if locked.len() > MAX_SNAPSHOT {
        return Err("preview_limit");
    }
    let size = usize::try_from(locked.len()).map_err(|_| "preview_limit")?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size.saturating_add(1))
        .map_err(|_| "preview_limit")?;
    bytes.extend_from_slice(&head);
    (&mut file)
        .take(locked.len() - head.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| INVALID)?;
    if bytes.len() != size || !file.metadata().is_ok_and(|actual| same(&actual, &locked)) {
        return Err(CHANGED);
    }
    // SQLite reads only the owned copy. The descriptor is never opened by
    // SQLite through a pathname. Cursor's size exactly matches the allocation.
    let mut db = Connection::open_in_memory().map_err(|_| INVALID)?;
    db.deserialize_read_exact(DatabaseName::Main, Cursor::new(bytes), size, true)
        .map_err(|_| INVALID)?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")
        .map_err(|_| INVALID)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    db.progress_handler(10_000, Some(move || Instant::now() >= deadline));
    let tx = db.transaction().map_err(|_| INVALID)?;
    let schema: i64 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|_| INVALID)?;
    let base_tables: i64 = tx
        .query_row(
            "SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name IN
         ('conversations','messages','segments','segment_messages','segment_metadata',
          'segment_parents','source_map','sync_jobs','checkpoints','settings')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| INVALID)?;
    if !(1..=memory_rust_catalog::SCHEMA_VERSION).contains(&schema) || base_tables != 10 {
        return Err(INVALID);
    }
    let bad_schema: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
          WHERE type IN ('view','trigger') OR sql LIKE 'CREATE VIRTUAL TABLE%')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| INVALID)?;
    let plan = if bad_schema {
        MaskMigrationPreview {
            candidates: 0,
            holds: vec![INVALID],
        }
    } else {
        plan_v4_preview(&tx)
    };
    tx.rollback().map_err(|_| INVALID)?;
    if closed(path).is_err()
        || !fs::symlink_metadata(path).is_ok_and(|entry| same(&entry, &locked))
        || !file.metadata().is_ok_and(|actual| same(&actual, &locked))
    {
        return Err(CHANGED);
    }
    Ok(plan)
}

#[derive(Serialize)]
struct Report {
    scope: &'static str,
    applied: bool,
    remote_verified: bool,
    candidate_jobs: usize,
    blocked: Vec<&'static str>,
}

fn snapshot_argument(path: PathBuf, home: impl FnOnce() -> Option<OsString>) -> Option<PathBuf> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return None;
    }
    if !bytes.starts_with(b"~") {
        return Some(path);
    }
    let tail = if bytes == b"~" {
        &b""[..]
    } else {
        bytes.strip_prefix(b"~/")?
    };
    let home = PathBuf::from(home()?);
    if !home.is_absolute() {
        return None;
    }
    // A repeated slash lands in the same relative path as Path.expanduser.
    // Do not let PathBuf::join treat it as a replacement of HOME.
    let start = tail
        .iter()
        .position(|&byte| byte != b'/')
        .unwrap_or(tail.len());
    let expanded = if start == tail.len() {
        home
    } else {
        home.join(OsStr::from_bytes(&tail[start..]))
    };
    Some(expanded.components().collect())
}

pub(super) fn try_run(args: &[OsString]) -> Option<ExitCode> {
    // Preserve argparse help, unusual abbreviations and named users'
    // home expansion by not admitting them. Never inspect --db or AI_MEMORY_DB.
    let args = match args {
        [arg, db, rest @ ..] if arg == "--db" && !db.as_encoded_bytes().starts_with(b"-") => rest,
        [arg, rest @ ..] if arg.as_encoded_bytes().starts_with(b"--db=") => rest,
        _ => args,
    };
    let path = match args {
        [mode, flag, path]
            if mode == "masking-migration-plan"
                && flag == "--snapshot"
                && !path.as_encoded_bytes().starts_with(b"-") =>
        {
            PathBuf::from(path)
        }
        [mode, opt] if mode == "masking-migration-plan" => {
            PathBuf::from(opt.to_str()?.strip_prefix("--snapshot=")?)
        }
        _ => return None,
    };
    let path = snapshot_argument(path, || env::var_os("HOME"))?;
    let (report, blocked) = encode_report(&path)?;
    Some(output(&report, ExitCode::from(u8::from(blocked))))
}

// The ordinary compatibility frontend has already parsed and expanded the
// explicit snapshot argument. A completed classification is a successful
// transport response even when its public CLI exit status will be nonzero.
// Never interpret --db, use a provider, or reopen the snapshot in Python.
pub(super) fn try_owner(args: &[OsString]) -> Option<ExitCode> {
    let [mode, path] = args else { return None };
    if mode != "--owner-mask-migration-preview-v1" {
        return None;
    }
    let path = Path::new(path);
    if !path.is_absolute() {
        return Some(ExitCode::FAILURE);
    }
    Some(match encode_report(path) {
        Some((report, _)) => output(&report, ExitCode::SUCCESS),
        None => ExitCode::FAILURE,
    })
}

fn encode_report(path: &Path) -> Option<(Vec<u8>, bool)> {
    let plan = read(path).unwrap_or_else(|reason| MaskMigrationPreview {
        candidates: 0,
        holds: vec![reason],
    });
    let blocked = !plan.holds.is_empty();
    let mut report = serde_json::to_vec_pretty(&Report {
        scope: "local_snapshot_only",
        applied: false,
        remote_verified: false,
        candidate_jobs: plan.candidates,
        blocked: plan.holds,
    })
    .ok()?;
    report.push(b'\n');
    Some((report, blocked))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_argument_expands_only_explicit_current_home_with_absolute_home() {
        let fixture = || Some("/fixture/private".into());
        for (path, expected) in [
            ("~", "/fixture/private"),
            ("~/closed.sqlite", "/fixture/private/closed.sqlite"),
            ("~///closed.sqlite", "/fixture/private/closed.sqlite"),
            ("~/./closed.sqlite/", "/fixture/private/closed.sqlite"),
        ] {
            assert_eq!(
                snapshot_argument(path.into(), fixture),
                Some(expected.into())
            );
        }
        assert!(snapshot_argument("~other/snapshot".into(), fixture).is_none());
        assert!(snapshot_argument("~/snapshot".into(), || Some("relative".into())).is_none());
        assert!(snapshot_argument("~/snapshot".into(), || None).is_none());
        assert!(snapshot_argument("".into(), fixture).is_none());
        assert_eq!(
            snapshot_argument("relative/snapshot".into(), || panic!("HOME not needed")),
            Some("relative/snapshot".into())
        );
    }
}
