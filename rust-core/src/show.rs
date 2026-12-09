//! Full legacy show projection from an already pinned, read-only WAL owner.
//! This module never opens a database, advances a snapshot or produces output.

use crate::{CatalogResult, validate_live_owner};
use rusqlite::{Row, Statement, Transaction, params, types::ValueRef};
use serde_json::{Map, Value};
use std::{io, str};

#[path = "catalog_views/pretty_show.rs"]
mod pretty_show;
pub use pretty_show::project as live_show_pretty;

const MAX_ID_BYTES: usize = 1024;
const MAX_COLUMNS: usize = 128;
const MAX_MESSAGES: usize = 25_000;
const MAX_STORED_JSON_BYTES: usize = 1024 * 1024;
const MAX_CONFLICTS: usize = 256;
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;

const TOO_LARGE: &str = "show_too_large";
const INVALID_ARCHIVE: &str = "not_memory_archive";
const UNSUPPORTED: &str = "unsupported_show_value";

struct Budget(usize);

impl Budget {
    fn charge(&mut self, size: usize) -> CatalogResult<()> {
        self.0 = self.0.checked_sub(size).ok_or(TOO_LARGE)?;
        Ok(())
    }
}

/// Count the actual encoded length too: escaping can expand a single raw byte
/// into six JSON bytes. Do not allocate a second serialized copy.
impl io::Write for Budget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.charge(bytes.len()).map_err(io::Error::other)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn columns(stmt: &Statement<'_>) -> CatalogResult<Vec<String>> {
    if stmt.column_count() > MAX_COLUMNS {
        return Err(TOO_LARGE);
    }
    Ok(stmt.column_names().into_iter().map(str::to_owned).collect())
}

fn read_row(
    row: &Row<'_>,
    columns: &[String],
    budget: &mut Budget,
) -> CatalogResult<Map<String, Value>> {
    let mut item = Map::new();
    for (i, name) in columns.iter().enumerate() {
        // Reserve for per-value allocations as well as the raw strings.
        budget.charge(name.len() + 24)?;
        let value = match row.get_ref(i).map_err(|_| INVALID_ARCHIVE)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(v) => Value::from(v),
            ValueRef::Real(v) => Value::Number(serde_json::Number::from_f64(v).ok_or(UNSUPPORTED)?),
            ValueRef::Text(v) => {
                budget.charge(v.len())?;
                Value::String(str::from_utf8(v).map_err(|_| UNSUPPORTED)?.to_owned())
            }
            ValueRef::Blob(_) => return Err(UNSUPPORTED),
        };
        item.insert(name.clone(), value);
    }
    Ok(item)
}

fn without_lossy_json_numbers(value: &Value) -> bool {
    match value {
        // Actual v3 models and capture-alternate checkpoints store strings,
        // nulls and integral message sequences. Reject floating JSON (which
        // can also be an out-of-range integer after serde_json parsing)
        // instead of silently rounding a manually edited archive value.
        Value::Number(n) => !n.is_f64(),
        Value::Array(items) => items.iter().all(without_lossy_json_numbers),
        Value::Object(items) => items.values().all(without_lossy_json_numbers),
        _ => true,
    }
}

fn stored_json(bytes: &[u8]) -> CatalogResult<Value> {
    // Bound any one JSON cell before expanding its nested arrays and maps.
    if bytes.len() > MAX_STORED_JSON_BYTES {
        return Err(TOO_LARGE);
    }
    let value: Value = serde_json::from_slice(bytes).map_err(|_| UNSUPPORTED)?;
    if without_lossy_json_numbers(&value) {
        Ok(value)
    } else {
        Err(UNSUPPORTED)
    }
}

/// Return the unredacted local JSON shape of Python Store.get_conversation.
///
/// The caller supplies a validated, pinned read-only WAL transaction and must
/// keep the output local. All legacy conversation/message columns are retained;
/// messages sort by sequence and optional snapshot_conflicts by checkpoint key.
/// Unsupported data and row/response limits return content-free error codes,
/// never a partial view. The existing CLI does not call this function.
pub fn live_show(tx: &Transaction<'_>, id: &str) -> CatalogResult<Value> {
    let projection = project_value(tx, id)?;
    serde_json::to_writer(Budget(MAX_JSON_BYTES), &projection.value).map_err(|_| TOO_LARGE)?;
    Ok(projection.value)
}

struct Projection {
    value: Value,
    conversation_columns: Vec<String>,
    message_columns: Vec<String>,
    models_json: String,
    conflicts_json: Vec<String>,
}

fn project_value(tx: &Transaction<'_>, id: &str) -> CatalogResult<Projection> {
    validate_live_owner(tx)?;
    if id.len() > MAX_ID_BYTES {
        return Err("invalid_show_id");
    }
    let mut budget = Budget(MAX_JSON_BYTES);
    let mut statement = tx
        .prepare("SELECT * FROM main.conversations WHERE id=?1")
        .map_err(|_| INVALID_ARCHIVE)?;
    let conversation_columns = columns(&statement)?;
    let mut rows = statement.query([id]).map_err(|_| INVALID_ARCHIVE)?;
    let first = rows
        .next()
        .map_err(|_| INVALID_ARCHIVE)?
        .ok_or("chat_missing")?;
    let mut result = read_row(first, &conversation_columns, &mut budget)?;
    if rows.next().map_err(|_| INVALID_ARCHIVE)?.is_some() {
        return Err(INVALID_ARCHIVE);
    }
    let Some(Value::String(models)) = result.remove("models") else {
        return Err(UNSUPPORTED);
    };
    result.insert("models".into(), stored_json(models.as_bytes())?);

    let mut statement = tx
        .prepare("SELECT * FROM main.messages WHERE conversation_id=?1 ORDER BY sequence LIMIT ?2")
        .map_err(|_| INVALID_ARCHIVE)?;
    let message_columns = columns(&statement)?;
    let mut rows = statement
        .query(params![id, (MAX_MESSAGES + 1) as i64])
        .map_err(|_| INVALID_ARCHIVE)?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next().map_err(|_| INVALID_ARCHIVE)? {
        if messages.len() == MAX_MESSAGES {
            return Err(TOO_LARGE);
        }
        budget.charge(16)?;
        messages.push(Value::Object(read_row(row, &message_columns, &mut budget)?));
    }
    result.insert("messages".into(), Value::Array(messages));

    let prefix = format!("capture-conflict:{id}:");
    let upper = format!("{prefix}~");
    let mut statement = tx
        .prepare(
            "SELECT value FROM main.checkpoints WHERE key>=?1 AND key<?2 ORDER BY key LIMIT ?3",
        )
        .map_err(|_| INVALID_ARCHIVE)?;
    let mut rows = statement
        .query(params![prefix, upper, (MAX_CONFLICTS + 1) as i64])
        .map_err(|_| INVALID_ARCHIVE)?;
    let mut conflicts = Vec::new();
    let mut conflicts_json = Vec::new();
    while let Some(row) = rows.next().map_err(|_| INVALID_ARCHIVE)? {
        if conflicts.len() == MAX_CONFLICTS {
            return Err(TOO_LARGE);
        }
        let ValueRef::Text(bytes) = row.get_ref(0).map_err(|_| INVALID_ARCHIVE)? else {
            return Err(UNSUPPORTED);
        };
        budget.charge(16)?;
        budget.charge(bytes.len())?;
        conflicts.push(stored_json(bytes)?);
        conflicts_json.push(str::from_utf8(bytes).map_err(|_| UNSUPPORTED)?.to_owned());
    }
    if !conflicts.is_empty() {
        result.insert("snapshot_conflicts".into(), Value::Array(conflicts));
    }
    Ok(Projection {
        value: Value::Object(result),
        conversation_columns,
        message_columns,
        models_json: models,
        conflicts_json,
    })
}
