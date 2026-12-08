//! Initialize an empty private archive without taking ownership of an existing one.

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const BASE: &str = include_str!("../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../src/ai_memory/archive-schema-revisions.sql");
const FAILURE: &str = "archive_initialization_failed";
const DURABILITY: &str = "archive_initialization_durability_unconfirmed";
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut path = self.0.as_os_str().to_owned();
            path.push(suffix);
            let _ = fs::remove_file(path);
        }
    }
}

fn vacant(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
}

fn no_sidecars(path: &Path) -> bool {
    ["-wal", "-shm", "-journal"].into_iter().all(|suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        vacant(Path::new(&name))
    })
}

fn safe_container(directory: &Path, uid: u32) -> bool {
    if directory.canonicalize().ok().as_deref() != Some(directory) {
        return false;
    }
    directory.ancestors().enumerate().all(|(index, parent)| {
        parent.symlink_metadata().is_ok_and(|entry| {
            entry.is_dir()
                && (entry.uid() == 0 || entry.uid() == uid)
                && (entry.mode() & 0o022 == 0 || entry.mode() & 0o1000 != 0)
                && (index != 0 || entry.uid() == uid && entry.mode() & 0o022 == 0)
        })
    })
}

// Match the portable Store's UUID v4 hex representation. The identity
// is allocated in the staged transaction, never by opening an old archive.
fn fresh_instance_id() -> Result<String, &'static str> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|_| FAILURE)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    Ok(bytes
        .into_iter()
        .flat_map(|b| [HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]])
        .map(char::from)
        .collect())
}

/// None means the path was not selected and no archive was modified.
/// The native owner never opens an existing database for writes.
/// Do not retry through a second writer after an uncertain publication.
pub fn create_empty(
    path: &Path,
    notebook: Option<&str>,
    storage: Option<&str>,
) -> Result<Option<Vec<u8>>, &'static str> {
    let uid = rustix::process::geteuid().as_raw();
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    if uid == 0 || !path.is_absolute() || !vacant(path) {
        return Ok(None);
    }
    // Support the stock data/ directory on a fresh install. Deeper missing
    // trees still use the portable owner instead of guessing permissions.
    if vacant(parent) {
        let Some(container) = parent.parent().filter(|p| safe_container(p, uid)) else {
            return Ok(None);
        };
        let parent_guard = File::open(container).map_err(|_| FAILURE)?;
        match fs::DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => parent_guard.sync_all().map_err(|_| FAILURE)?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(FAILURE),
        }
    }
    if !safe_container(parent, uid) {
        return Ok(None);
    }
    if !no_sidecars(path) {
        return Err("archive_initialization_sidecars_present");
    }
    let directory = File::open(parent).map_err(|_| FAILURE)?;
    let identity = directory.metadata().map_err(|_| FAILURE)?;
    let stage = parent.join(format!(
        ".memory-init-rust-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&stage)
        .map_err(|_| FAILURE)?;
    let stage = Staged(stage);
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|_| FAILURE)?;
    let mut db = Connection::open_with_flags(
        &stage.0,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| FAILURE)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")
        .map_err(|_| FAILURE)?;
    let mode: String = db
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .map_err(|_| FAILURE)?;
    if mode != "wal" {
        return Err(FAILURE);
    }
    let report = {
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| FAILURE)?;
        tx.execute_batch(BASE).map_err(|_| FAILURE)?;
        tx.execute_batch(REVISIONS).map_err(|_| FAILURE)?;
        tx.pragma_update(None, "user_version", crate::SCHEMA_VERSION)
            .map_err(|_| FAILURE)?;
        tx.execute(
            "INSERT INTO settings(key,value) VALUES('archive_instance_id',?1)",
            [serde_json::to_string(&fresh_instance_id()?).map_err(|_| FAILURE)?],
        )
        .map_err(|_| FAILURE)?;
        for (name, value) in [("notebook_id", notebook), ("storage_path", storage)] {
            if let Some(text) = value {
                tx.execute(
                    "INSERT INTO settings(key,value) VALUES(?1,?2)",
                    rusqlite::params![name, serde_json::to_string(text).map_err(|_| FAILURE)?],
                )
                .map_err(|_| FAILURE)?;
            }
        }
        crate::valid_archive(&tx)?;
        let report = crate::archive_status::cli_pretty(&tx, false)?;
        tx.commit().map_err(|_| FAILURE)?;
        report
    };
    let checkpoint: i64 = db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .map_err(|_| FAILURE)?;
    if checkpoint != 0 {
        return Err(FAILURE);
    }
    db.close().map_err(|_| FAILURE)?;
    file.sync_all().map_err(|_| FAILURE)?;
    if !parent
        .symlink_metadata()
        .is_ok_and(|m| m.dev() == identity.dev() && m.ino() == identity.ino())
        || !no_sidecars(path)
    {
        return Err(FAILURE);
    }
    match fs::hard_link(&stage.0, path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(None),
        Err(_) => return Err(FAILURE),
    }
    directory.sync_all().map_err(|_| DURABILITY)?;
    Ok(Some(report))
}
