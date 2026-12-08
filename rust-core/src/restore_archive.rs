//! Disconnect a private staging copy before the owner publishes a restore.

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

const INVALID: &str = "restore_staging_invalid";
const FAILURE: &str = "restore_staging_failed";

fn random_bytes<const N: usize>() -> Result<[u8; N], &'static str> {
    let mut bytes = [0; N];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|_| FAILURE)?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .copied()
        .flat_map(|byte| [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]])
        .map(char::from)
        .collect()
}

fn fresh_instance_id() -> Result<String, &'static str> {
    let mut bytes = random_bytes::<16>()?;
    // Match Python uuid4().hex without changing the receipt key entropy.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(hex(&bytes))
}

// Only for the already-admitted private staging transaction. No live archive
// migration or ownership takeover is implied by accepting a v2 copy here.
fn upgrade_staged_schema(tx: &rusqlite::Transaction<'_>) -> Result<(), &'static str> {
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|_| INVALID)?;
    match version {
        3 => crate::valid_archive(tx),
        2 => {
            // Validate the same base tables and receipt marker as v3 before
            // changing any content. The version change is transactional.
            tx.pragma_update(None, "user_version", crate::SCHEMA_VERSION)
                .map_err(|_| FAILURE)?;
            crate::valid_archive(tx)?;
            let consent: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('conversations','main') WHERE name='consent')",
                [], |row| row.get(0),
            ).map_err(|_| INVALID)?;
            if consent {
                tx.execute_batch("ALTER TABLE main.conversations DROP COLUMN consent;")
                    .map_err(|_| FAILURE)?;
            }
            tx.execute_batch(
                "DROP TABLE IF EXISTS main.retained_segments;
                 DROP TABLE IF EXISTS main.retained_sources;
                 DELETE FROM main.settings WHERE key='default_publication_v3';",
            )
            .map_err(|_| FAILURE)?;
            Ok(())
        }
        _ => Err("unsupported_schema"),
    }
}

fn setting(db: &Connection, key: &str) -> Result<Value, &'static str> {
    let text = db
        .query_row(
            "SELECT value FROM main.settings WHERE key=?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| INVALID)?;
    match text {
        Some(value) => serde_json::from_str(&value).map_err(|_| INVALID),
        None => Ok(Value::Null),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(yes) => *yes,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(rows) => !rows.is_empty(),
        Value::Object(keys) => !keys.is_empty(),
    }
}

/// The Python owner must have completed and closed the staging copy before
/// calling this. This must not be used to take over an active archive.
pub fn detach_staged_restore(path: &Path) -> Result<(), &'static str> {
    let uid = rustix::process::geteuid().as_raw();
    let parent = path.parent().ok_or(INVALID)?;
    let directory = parent.symlink_metadata().map_err(|_| INVALID)?;
    let data = path.symlink_metadata().map_err(|_| INVALID)?;
    if uid == 0
        || !path.is_absolute()
        || parent.canonicalize().ok().as_deref() != Some(parent)
        || !directory.is_dir()
        || directory.uid() != uid
        || directory.permissions().mode() & 0o777 != 0o700
        || !data.is_file()
        || data.uid() != uid
        || data.permissions().mode() & 0o777 != 0o600
        || data.nlink() != 1
    {
        return Err(INVALID);
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match fs::symlink_metadata(sidecar) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(INVALID),
        }
    }

    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| INVALID)?;
    if !path
        .symlink_metadata()
        .is_ok_and(|p| p.dev() == data.dev() && p.ino() == data.ino())
    {
        return Err(INVALID);
    }
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")
        .map_err(|_| INVALID)?;
    let mode: String = db
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(|_| INVALID)?;
    if mode != "delete" {
        return Err(INVALID);
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| FAILURE)?;
    let unsafe_objects: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger'
                 OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))",
            [],
            |r| r.get(0),
        )
        .map_err(|_| INVALID)?;
    if unsafe_objects {
        return Err(INVALID);
    }
    upgrade_staged_schema(&tx)?;
    let saved = setting(&tx, "restored_from")?;
    let notebook = setting(&tx, "notebook_id")?;
    let provenance = json!({
        "archive_instance_id": setting(&tx, "archive_instance_id")?,
        "notebook_id": if truthy(&notebook) { notebook } else { saved.get("notebook_id").cloned().unwrap_or(Value::Null) },
    });
    let values = [
        ("restored_from", provenance),
        ("archive_instance_id", Value::String(fresh_instance_id()?)),
        ("receipt_key", Value::String(hex(&random_bytes::<32>()?))),
        ("tui_auto_sync", Value::Bool(false)),
    ];
    tx.execute("DELETE FROM main.settings WHERE key!='import_failures'", [])
        .map_err(|_| FAILURE)?;
    {
        let mut insert = tx
            .prepare("INSERT INTO main.settings(key,value) VALUES(?1,?2)")
            .map_err(|_| FAILURE)?;
        for (key, value) in values {
            insert
                .execute(params![
                    key,
                    serde_json::to_string(&value).map_err(|_| FAILURE)?
                ])
                .map_err(|_| FAILURE)?;
        }
    }
    tx.execute_batch(
        "DELETE FROM main.checkpoints WHERE NOT (
            key GLOB 'capture-conflict:*' OR key GLOB 'message-alias:*'
            OR key GLOB 'message-version:*' OR key GLOB 'codex:*'
            OR key GLOB 'codex-order:*' OR key GLOB 'codex-meta-rank:*'
            OR key GLOB 'codex-message-rank:*' OR key GLOB 'codex-index:*'
            OR key GLOB 'codex-source-conversations:*' OR key GLOB 'opencode:*'
            OR key GLOB 'cold-markdown:*');
        DELETE FROM main.legacy_job_snapshots;
        DELETE FROM main.sync_jobs;
        DELETE FROM main.source_map;
        DELETE FROM main.source_receipts;
        DELETE FROM main.registered_sources;
        DROP TABLE IF EXISTS main.google_docs_parts;
        DROP TABLE IF EXISTS main.google_docs_publications;
        UPDATE main.segments SET state='retired' WHERE state!='retired';",
    )
    .map_err(|_| FAILURE)?;
    if tx
        .query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
        .map_err(|_| FAILURE)?
        != "ok"
        || tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )
            .map_err(|_| FAILURE)?
    {
        return Err(FAILURE);
    }
    tx.commit().map_err(|_| FAILURE)?;
    db.close().map_err(|_| FAILURE)?;
    Ok(())
}
