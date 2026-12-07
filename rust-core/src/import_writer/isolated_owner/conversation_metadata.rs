//! Metadata-only counterpart to Python Store.conversation_metadata.
//! No message or conflict bodies are read, even for oversized transcripts.

use crate::{CatalogResult, validate_live_owner};
use rusqlite::{Transaction, types::ValueRef};
use serde_json::{Map, Value};

const COLUMNS: [&str; 11] = [
    "id",
    "external_id",
    "platform",
    "account",
    "title",
    "project",
    "models",
    "created_at",
    "updated_at",
    "source_url",
    "revision",
];
const MAX_METADATA_BYTES: usize = 1024 * 1024;

pub(super) fn project(tx: &Transaction<'_>, id: &str) -> CatalogResult<Vec<u8>> {
    validate_live_owner(tx)?;
    let mut stmt = tx
        .prepare("SELECT * FROM main.conversations WHERE id=?1")
        .map_err(|_| "projection_unsupported")?;
    // The Python Store includes every column. Do not silently omit unexpected
    // columns or expose an unknown schema in a protected owner projection.
    if stmt.column_names() != COLUMNS {
        return Err("projection_unsupported");
    }
    let mut rows = stmt.query([id]).map_err(|_| "projection_unsupported")?;
    let row = rows
        .next()
        .map_err(|_| "projection_unsupported")?
        .ok_or("chat_missing")?;
    let mut remaining = MAX_METADATA_BYTES;
    let mut result = Map::new();
    for (index, key) in COLUMNS.iter().enumerate() {
        let value = match row.get_ref(index).map_err(|_| "projection_unsupported")? {
            ValueRef::Text(bytes) if *key != "revision" => {
                remaining = remaining.checked_sub(bytes.len()).ok_or("show_too_large")?;
                if *key == "models" {
                    let models: Value =
                        serde_json::from_slice(bytes).map_err(|_| "projection_unsupported")?;
                    if !models
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string))
                    {
                        return Err("projection_unsupported");
                    }
                    models
                } else {
                    Value::String(
                        std::str::from_utf8(bytes)
                            .map_err(|_| "projection_unsupported")?
                            .to_owned(),
                    )
                }
            }
            ValueRef::Null
                if matches!(
                    *key,
                    "title" | "project" | "created_at" | "updated_at" | "source_url"
                ) =>
            {
                Value::Null
            }
            ValueRef::Integer(revision) if *key == "revision" => Value::from(revision),
            _ => return Err("projection_unsupported"),
        };
        result.insert((*key).to_owned(), value);
    }
    if rows.next().map_err(|_| "projection_unsupported")?.is_some() {
        return Err("projection_unsupported");
    }
    // Escaped JSON can grow beyond its stored byte count. Bound output too.
    let mut output = serde_json::to_vec(&result).map_err(|_| "projection_unsupported")?;
    if output.len() >= MAX_METADATA_BYTES {
        return Err("show_too_large");
    }
    output.push(b'\n');
    Ok(output)
}
