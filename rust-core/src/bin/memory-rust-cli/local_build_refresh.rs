//! Default local assignment and sealed refresh under exact owner and capacity proof.
use super::{ERROR, Projection, directory, live_show, same_directory, suffix};
use memory_rust_catalog::local_archive_build::{apply_for_private_export, prepare};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use rustix::fs::{self as rx, AtFlags, FlockOperation, Mode, OFlags};
use std::{
    fs::File,
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    time::{Duration, Instant},
};
#[derive(Clone, Copy, Eq, PartialEq)]
struct Identity(u64, u64);

fn private_named(parent: &File, name: &std::ffi::OsStr, uid: u32) -> Option<Identity> {
    let stat = rx::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    (stat.st_mode & 0o170000 == 0o100000
        && stat.st_mode & 0o7777 == 0o600
        && stat.st_uid == uid
        && stat.st_nlink == 1)
        .then_some(Identity(stat.st_dev, stat.st_ino))
}

fn sidecars(parent: &File, leaf: &std::ffi::OsStr, uid: u32) -> Option<Option<[Identity; 2]>> {
    let absent = |tail| {
        matches!(
            rx::statat(parent, suffix(leaf, tail), AtFlags::SYMLINK_NOFOLLOW),
            Err(rustix::io::Errno::NOENT)
        )
    };
    if !absent("-journal") {
        return None;
    }
    let wal = private_named(parent, &suffix(leaf, "-wal"), uid);
    let shm = private_named(parent, &suffix(leaf, "-shm"), uid);
    match (wal, shm) {
        (Some(wal), Some(shm)) => Some(Some([wal, shm])),
        (None, None) if absent("-wal") && absent("-shm") => Some(None),
        _ => None,
    }
}

fn decline(
    tx: Transaction<'_>,
    verify: &impl Fn() -> bool,
) -> Result<Option<Projection>, &'static str> {
    tx.rollback().map_err(|_| ERROR)?;
    if verify() { Ok(None) } else { Err(ERROR) }
}

pub(super) fn run(path: &Path, identity: (u64, u64)) -> Result<Option<Projection>, &'static str> {
    let preflight = match live_show::inspect_cli_owner_at(path, identity, |tx| prepare(tx)) {
        Some(Ok(Some(preflight))) => preflight,
        Some(Err(_)) => return Err(ERROR),
        _ => return Ok(None),
    };
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 {
        return Ok(None);
    }
    let Some(parent_path) = path.parent() else {
        return Ok(None);
    };
    let Some(parent) = directory(parent_path, uid) else {
        return Ok(None);
    };
    let Some(leaf) = path.file_name() else {
        return Ok(None);
    };
    let db_identity = Identity(identity.0, identity.1);
    if private_named(&parent, leaf, uid) != Some(db_identity) {
        return Err(ERROR);
    }
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(
        rx::openat(&parent, leaf, flags | OFlags::RDONLY, Mode::empty()).map_err(|_| ERROR)?,
    );
    let metadata = file.metadata().map_err(|_| ERROR)?;
    let mut header = [0; 20];
    if Identity(metadata.dev(), metadata.ino()) != db_identity
        || file.read_exact_at(&mut header, 0).is_err()
        || &header[..16] != b"SQLite format 3\0"
        || header[18..20] != [2, 2]
    {
        return Ok(None);
    }
    let initial = sidecars(&parent, leaf, uid).ok_or(ERROR)?;
    let lock_name = suffix(leaf, ".sync.lock");
    let lock = File::from(
        rx::openat(
            &parent,
            &lock_name,
            flags | OFlags::RDWR | OFlags::CREATE,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| ERROR)?,
    );
    let lock_meta = lock.metadata().map_err(|_| ERROR)?;
    let lock_id = Identity(lock_meta.dev(), lock_meta.ino());
    let owner_ok = || {
        same_directory(&parent, parent_path)
            && private_named(&parent, leaf, uid) == Some(db_identity)
            && private_named(&parent, &lock_name, uid) == Some(lock_id)
    };

    if !owner_ok()
        || rx::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err()
        || !owner_ok()
    {
        return Err(ERROR);
    }
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| ERROR)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    db.progress_handler(1000, Some(move || Instant::now() >= deadline));
    db.busy_timeout(Duration::from_millis(250))
        .map_err(|_| ERROR)?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .map_err(|_| ERROR)?;
    if !owner_ok() {
        return Err(ERROR);
    }
    let mut tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| ERROR)?;
    let Some(Some(opened)) = sidecars(&parent, leaf, uid) else {
        return Err(ERROR);
    };
    let verify = || owner_ok() && sidecars(&parent, leaf, uid) == Some(Some(opened));
    if initial.is_some_and(|p| p != opened) || !verify() {
        return Err(ERROR);
    }
    let Some(files) = apply_for_private_export(&mut tx, &preflight)? else {
        return decline(tx, &verify);
    };
    if !verify() {
        return Err(ERROR);
    }
    const UNCERTAIN: &str = "native_build_refresh_unconfirmed";
    tx.commit().map_err(|_| UNCERTAIN)?;
    if !verify() || db.close().is_err() || !owner_ok() {
        return Err(UNCERTAIN);
    }
    Ok(Some(files))
}
