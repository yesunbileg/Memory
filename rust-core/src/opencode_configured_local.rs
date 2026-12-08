//! One closed local-only import scope for an explicitly disabled NotebookLM
//! configuration. Never reusable as provider identity or publication authority.

use super::{DetachedImportError, Result, storage};
use rusqlite::{Connection, Transaction};
use sha2::{Digest, Sha256};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
const BASE: &str = include_str!("../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../src/ai_memory/archive-schema-revisions.sql");

fn schema(db: &Connection) -> Result<Vec<(String, String, String, Option<String>)>> {
    let mut statement = db
        .prepare(
            "SELECT type,name,tbl_name,CASE WHEN length(sql)>16384 THEN '' ELSE sql END
         FROM main.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY LIMIT 100",
        )
        .map_err(storage)?;
    let rows = statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(storage)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(storage)
}

fn binding_id(value: &str) -> bool {
    value
        .strip_prefix('"')
        .and_then(|c| c.strip_suffix('"'))
        .is_some_and(|v| {
            let bytes = v.as_bytes();
            (1..=128).contains(&bytes.len())
                && bytes[0].is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
}

fn hex_setting(value: &str, width: usize) -> bool {
    value
        .strip_prefix('"')
        .and_then(|c| c.strip_suffix('"'))
        .is_some_and(|v| {
            v.len() == width
                && v.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

pub(super) fn verify_canonical_schema(tx: &Transaction<'_>) -> Result<()> {
    crate::valid_archive(tx).map_err(|_| NO)?;
    let canonical = Connection::open_in_memory().map_err(storage)?;
    canonical.execute_batch(BASE).map_err(storage)?;
    canonical.execute_batch(REVISIONS).map_err(storage)?;
    if schema(tx)? != schema(&canonical)? {
        return Err(NO);
    }
    Ok(())
}

pub(super) fn witness(tx: &Transaction<'_>, expected: &str, verify_schema: bool) -> Result<()> {
    if snapshot(tx, verify_schema)? != expected {
        return Err(NO);
    }
    Ok(())
}

/// Capture only from a caller-owned read/write transaction; claiming the
/// digest never authorizes provider sync or substitutes for the writer lease.
pub(super) fn snapshot(tx: &Transaction<'_>, verify_schema: bool) -> Result<String> {
    if verify_schema {
        verify_canonical_schema(tx)?;
    }
    let effects: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.segments)
           OR EXISTS(SELECT 1 FROM main.segment_messages)
           OR EXISTS(SELECT 1 FROM main.segment_metadata)
           OR EXISTS(SELECT 1 FROM main.segment_parents)
           OR EXISTS(SELECT 1 FROM main.source_map)
           OR EXISTS(SELECT 1 FROM main.sync_jobs)
           OR EXISTS(SELECT 1 FROM main.source_receipts)
           OR EXISTS(SELECT 1 FROM main.registered_sources)
           OR EXISTS(SELECT 1 FROM main.outbound_revisions)
           OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           OR EXISTS(SELECT 1 FROM temp.sqlite_schema)",
            [],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if effects {
        return Err(NO);
    }
    let mut settings = tx
        .prepare(
            "SELECT key,CASE WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=256
          THEN value END FROM main.settings ORDER BY key COLLATE BINARY LIMIT 7",
        )
        .map_err(storage)?;
    let mut rows = settings.query([]).map_err(storage)?;
    let mut digest = Sha256::new_with_prefix(b"memory-configured-local-scope-v1\0");
    let (mut bound, mut app_key, mut disabled) = (false, false, false);
    while let Some(row) = rows.next().map_err(storage)? {
        let key: String = row.get(0).map_err(storage)?;
        let value: Option<String> = row.get(1).map_err(storage)?;
        let value = value.ok_or(NO)?;
        match key.as_str() {
            "archive_instance_id" if hex_setting(&value, 32) => {}
            "receipt_key" if hex_setting(&value, 64) => app_key = true,
            "notebook_id" if binding_id(&value) => bound = true,
            "tui_auto_sync" if value == "false" => disabled = true,
            // Collector may create the empty ledger; no failed-source state
            // or remote history is ever coalesced or repaired here.
            "import_failures" if value == "[]" => continue,
            _ => return Err(NO),
        }
        for bytes in [key.as_bytes(), value.as_bytes()] {
            digest.update((bytes.len() as u64).to_be_bytes());
            digest.update(bytes);
        }
    }
    if !bound || !app_key || !disabled {
        return Err(NO);
    }
    Ok(format!("{:x}", digest.finalize()))
}
