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
