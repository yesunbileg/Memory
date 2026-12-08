//! Canonical state digest for an archive cutover witness. Not an owner fence.

use rusqlite::{Transaction, types::ValueRef};
use sha2::{Digest, Sha256};

use crate::validate_live_owner;

const STATE_ERROR: &str = "archive_state_unverified";
const DOMAIN: &[u8] = b"ai-memory-writer-witness-v1\0";

fn hash_cell(digest: &mut Sha256, value: ValueRef<'_>) -> Result<(), &'static str> {
    fn framed(digest: &mut Sha256, tag: u8, bytes: &[u8]) -> Result<(), &'static str> {
        digest.update([tag]);
        let width = u64::try_from(bytes.len()).map_err(|_| STATE_ERROR)?;
        digest.update(width.to_be_bytes());
        digest.update(bytes);
        Ok(())
    }

    match value {
        ValueRef::Null => framed(digest, b'n', &[]),
        ValueRef::Integer(value) => framed(digest, b'i', &value.to_be_bytes()),
        ValueRef::Real(value) => framed(digest, b'f', &value.to_be_bytes()),
        ValueRef::Text(bytes) => {
            // The Python witness rejects SQLite TEXT that cannot decode as UTF-8.
            std::str::from_utf8(bytes).map_err(|_| STATE_ERROR)?;
            framed(digest, b't', bytes)
        }
        ValueRef::Blob(bytes) => framed(digest, b'b', bytes),
    }
}

fn hash_rows(tx: &Transaction<'_>, sql: &str, digest: &mut Sha256) -> Result<(), &'static str> {
    let mut statement = tx.prepare(sql).map_err(|_| STATE_ERROR)?;
    let columns = statement.column_count();
    let mut rows = statement.query([]).map_err(|_| STATE_ERROR)?;
    while let Some(row) = rows.next().map_err(|_| STATE_ERROR)? {
        digest.update(b"R");
        for index in 0..columns {
            hash_cell(digest, row.get_ref(index).map_err(|_| STATE_ERROR)?)?;
        }
    }
    Ok(())
}

/// Hash the typed, row-ordered state of a pinned read-only Memory v3 WAL
/// snapshot with `trusted_schema=OFF` and `query_only=ON`.
///
/// On that supported subset it uses the same framing as Python's private
/// writer witness. This function never opens an archive, writes a row, or
/// authorizes a writer. The caller still owns file identity, pre/post snapshot
/// change checks, and a verified operating-system writer boundary.
pub fn digest_pinned_archive(tx: &Transaction<'_>) -> Result<[u8; 32], &'static str> {
    validate_live_owner(tx)?;
    if !tx
        .pragma_query_value(None, "query_only", |row| row.get::<_, bool>(0))
        .map_err(|_| STATE_ERROR)?
    {
        return Err("unsafe_owner_settings");
    }

    let mut digest = Sha256::new_with_prefix(DOMAIN);
    for sql in [
        "PRAGMA main.user_version",
        "PRAGMA main.application_id",
        "SELECT type,name,tbl_name,sql FROM main.sqlite_schema ORDER BY type,name",
    ] {
        hash_rows(tx, sql, &mut digest)?;
    }

    let mut tables = tx
        .prepare("SELECT name,type,wr FROM pragma_table_list WHERE schema='main' AND name!='sqlite_schema' ORDER BY name")
        .map_err(|_| STATE_ERROR)?;
    let mut rows = tables.query([]).map_err(|_| STATE_ERROR)?;
    let mut columns = tx
        .prepare("SELECT name,hidden FROM pragma_table_xinfo(?1, 'main')")
        .map_err(|_| STATE_ERROR)?;
    while let Some(table) = rows.next().map_err(|_| STATE_ERROR)? {
        let name = table.get::<_, String>(0).map_err(|_| STATE_ERROR)?;
        if table.get::<_, String>(1).map_err(|_| STATE_ERROR)? != "table"
            || table.get::<_, bool>(2).map_err(|_| STATE_ERROR)?
        {
            return Err(STATE_ERROR);
        }
        let mut column_rows = columns.query([&name]).map_err(|_| STATE_ERROR)?;
        while let Some(column) = column_rows.next().map_err(|_| STATE_ERROR)? {
            let name = column.get::<_, String>(0).map_err(|_| STATE_ERROR)?;
            if name.eq_ignore_ascii_case("_rowid_")
                || column.get::<_, bool>(1).map_err(|_| STATE_ERROR)?
            {
                return Err(STATE_ERROR);
            }
        }
        digest.update(b"T");
        hash_cell(&mut digest, ValueRef::Text(name.as_bytes()))?;
        // Only plain, schema-admitted tables. Quote every identifier from
        // SQLite metadata; no path, user-supplied SQL, or raw data is exposed.
        let escaped = name.replace('"', "\"\"");
        hash_rows(
            tx,
            &format!("SELECT _rowid_,* FROM main.\"{escaped}\" ORDER BY _rowid_"),
            &mut digest,
        )?;
    }
    Ok(digest.finalize().into())
}

// This deliberately narrow Linux capture is evidence for cutover rehearsal,
// not a writer lease or a replacement for an OS-enforced owner boundary.
#[cfg(target_os = "linux")]
mod private_capture {
    use super::{STATE_ERROR, digest_pinned_archive};
    use rusqlite::{Connection, OpenFlags};
    use std::{
        ffi::OsString,
        fs,
        os::unix::fs::MetadataExt,
        path::{Path, PathBuf},
        time::Duration,
    };

    const ID_ERROR: &str = "archive_identity_unverified";

    #[derive(PartialEq, Eq)]
    pub struct PrivateWalWitness {
        files: [(u64, u64); 4],
        archive_id: String,
        digest: [u8; 32],
    }

    fn suffix(path: &Path, tail: &str) -> PathBuf {
        let mut value = OsString::from(path.as_os_str());
        value.push(tail);
        value.into()
    }

    fn identity(path: &Path, directory: bool) -> Result<(u64, u64), &'static str> {
        let m = fs::symlink_metadata(path).map_err(|_| ID_ERROR)?;
        if m.uid() != rustix::process::geteuid().as_raw()
            || if directory {
                !m.is_dir() || m.mode() & 0o777 != 0o700
            } else {
                !m.is_file() || m.nlink() != 1 || m.mode() & 0o777 != 0o600
            }
        {
            return Err(ID_ERROR);
        }
        Ok((m.dev(), m.ino()))
    }

    fn identities(path: &Path) -> Result<[(u64, u64); 4], &'static str> {
        let canonical = path.canonicalize().map_err(|_| ID_ERROR)?;
        if !path.is_absolute() || canonical.as_os_str() != path.as_os_str() {
            return Err(ID_ERROR);
        }
        Ok([
            identity(path.parent().ok_or(ID_ERROR)?, true)?,
            identity(path, false)?,
            identity(&suffix(path, "-wal"), false)?,
            identity(&suffix(path, "-shm"), false)?,
        ])
    }

    /// Capture only a private existing v3 WAL archive with existing sidecars.
    /// The witness is opaque and comparable; no archive rows are returned.
    /// SQLite may coordinate its WAL shared-memory state during a read.
    /// The caller must separately prove an exclusive writer boundary.
    pub fn capture_private_wal_witness(path: &Path) -> Result<PrivateWalWitness, &'static str> {
        let files = identities(path)?;
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| STATE_ERROR)?;
        db.busy_timeout(Duration::from_millis(150))
            .map_err(|_| STATE_ERROR)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
            .map_err(|_| STATE_ERROR)?;
        if identities(path)? != files {
            return Err(ID_ERROR);
        }
        let version: i64 = db
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .map_err(|_| STATE_ERROR)?;
        let tx = db.transaction().map_err(|_| STATE_ERROR)?;
        let raw: String = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key='archive_instance_id'",
                [],
                |row| row.get(0),
            )
            .map_err(|_| ID_ERROR)?;
        let archive_id: String = serde_json::from_str(&raw).map_err(|_| ID_ERROR)?;
        if archive_id.len() != 32
            || !archive_id
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(ID_ERROR);
        }
        let digest = digest_pinned_archive(&tx)?;
        tx.rollback().map_err(|_| STATE_ERROR)?;
        let after: i64 = db
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .map_err(|_| STATE_ERROR)?;
        if version != after {
            return Err(STATE_ERROR);
        }
        if identities(path)? != files {
            return Err(ID_ERROR);
        }
        Ok(PrivateWalWitness {
            files,
            archive_id,
            digest,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::{
            os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
            sync::atomic::{AtomicUsize, Ordering},
        };

        static NEXT: AtomicUsize = AtomicUsize::new(0);

        struct Fixture(PathBuf);

        impl Fixture {
            fn new() -> (Self, Connection) {
                let directory = loop {
                    let path = std::env::temp_dir().join(format!(
                        "memory-private-witness-{}-{}",
                        std::process::id(),
                        NEXT.fetch_add(1, Ordering::Relaxed)
                    ));
                    match fs::DirBuilder::new().mode(0o700).create(&path) {
                        Ok(()) => break path.canonicalize().unwrap(),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => panic!("synthetic fixture: {e}"),
                    }
                };
                let fixture = Self(directory);
                let writer = Connection::open(fixture.path()).unwrap();
                writer
                    .execute_batch(include_str!("../tests/fixtures/import_writer_v3.sql"))
                    .unwrap();
                writer
                    .execute_batch(
                        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                         INSERT INTO settings(key,value) VALUES
                         ('archive_instance_id','\"0123456789abcdef0123456789abcdef\"');",
                    )
                    .unwrap();
                for path in [
                    fixture.path(),
                    suffix(&fixture.path(), "-wal"),
                    suffix(&fixture.path(), "-shm"),
                ] {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
                }
                (fixture, writer)
            }

            fn path(&self) -> PathBuf {
                self.0.join("fixture.sqlite")
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn stable_private_witness_changes_after_commit() {
            let (fixture, writer) = Fixture::new();
            let path = fixture.path();
            let original = capture_private_wal_witness(&path).unwrap();
            assert!(capture_private_wal_witness(&path).unwrap() == original);
            writer
                .execute_batch("INSERT INTO settings VALUES('fixture','\"changed\"')")
                .unwrap();
            assert!(capture_private_wal_witness(&path).unwrap() != original);
        }

        #[test]
        fn refuses_aliases_and_nonprivate_sidecar_without_repairing_them() {
            let (fixture, _writer) = Fixture::new();
            let path = fixture.path();
            let alias = fixture.0.join("alias.sqlite");
            symlink(&path, &alias).unwrap();
            assert!(matches!(capture_private_wal_witness(&alias), Err(ID_ERROR)));
            let hard = fixture.0.join("hard.sqlite");
            fs::hard_link(&path, &hard).unwrap();
            assert!(matches!(capture_private_wal_witness(&path), Err(ID_ERROR)));
            fs::remove_file(hard).unwrap();
            let wal = suffix(&path, "-wal");
            fs::set_permissions(&wal, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(capture_private_wal_witness(&path), Err(ID_ERROR)));
            assert_eq!(fs::metadata(wal).unwrap().mode() & 0o777, 0o644);
        }

        #[test]
        fn refuses_invalid_archive_identity() {
            let (fixture, writer) = Fixture::new();
            writer
                .execute_batch(
                    "UPDATE settings SET value='\"bad\"' WHERE key='archive_instance_id'",
                )
                .unwrap();
            assert!(matches!(
                capture_private_wal_witness(&fixture.path()),
                Err(ID_ERROR)
            ));
        }
    }
}

#[cfg(target_os = "linux")]
pub use private_capture::{PrivateWalWitness, capture_private_wal_witness};
