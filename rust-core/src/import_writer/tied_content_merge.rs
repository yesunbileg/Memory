//! Synthetic-only tied exact text merge rehearsal. Production continues to
//! defer conflict merges; this isolated transaction does not authorize an
//! archive or enable the bound runtime.

use super::{
    DetachedImportError, Result, all_text, matched_conversation, model_bytes, prepare_packet,
    same_text, storage, version,
};
use crate::storage::aware_timestamp_micros;
use rusqlite::{DatabaseName, Transaction, TransactionState, params, types::ValueRef};
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::{Map, Value, ser::Formatter};
use sha2::{Digest, Sha256};
use std::io::{self, Write};

const RECONCILE: DetachedImportError = DetachedImportError::RequiresReconciliation;
const MAX_ENCODING_BYTES: usize = 16 * 1024 * 1024;
const CONVERSATION: &[&str] = &[
    "title",
    "project",
    "created_at",
    "updated_at",
    "source_url",
    "models",
    "messages",
];
const CONVERSATION_SORTED: &[&str] = &[
    "created_at",
    "messages",
    "models",
    "project",
    "source_url",
    "title",
    "updated_at",
];
const MESSAGE: &[&str] = &[
    "native_id",
    "sequence",
    "role",
    "kind",
    "text",
    "timestamp",
    "updated_at",
    "model",
];
const MESSAGE_SORTED: &[&str] = &[
    "kind",
    "model",
    "native_id",
    "role",
    "sequence",
    "text",
    "timestamp",
    "updated_at",
];

struct Snapshot<'a> {
    raw: &'a Map<String, Value>,
    messages: Vec<Message<'a>>,
    sorted: bool,
}

struct Message<'a> {
    raw: &'a Map<String, Value>,
    sorted: bool,
}

impl Serialize for Snapshot<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(CONVERSATION.len()))?;
        for key in if self.sorted {
            CONVERSATION_SORTED
        } else {
            CONVERSATION
        } {
            if *key == "messages" {
                map.serialize_entry(key, &self.messages)?;
            } else {
                map.serialize_entry(key, self.raw.get(*key).unwrap_or(&Value::Null))?;
            }
        }
        map.end()
    }
}

impl Serialize for Message<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for key in if self.sorted { MESSAGE_SORTED } else { MESSAGE } {
            if let Some(value) = self.raw.get(*key) {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

struct PythonSeparator;
impl Formatter for PythonSeparator {
    fn begin_array_value<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }
    fn begin_object_key<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }
    fn begin_object_value<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }
}

#[derive(Default)]
struct Bounded(Vec<u8>);
impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_ENCODING_BYTES - self.0.len() {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serializable(value: &Value) -> bool {
    match value {
        Value::Null | Value::String(_) => true,
        Value::Number(n) => n.is_i64(),
        Value::Array(terms) => terms.iter().all(Value::is_string),
        _ => false,
    }
}

fn encode(raw: &Map<String, Value>, sorted: bool) -> Result<Vec<u8>> {
    if CONVERSATION
        .iter()
        .filter(|key| **key != "messages")
        .any(|key| raw.get(*key).is_some_and(|value| !serializable(value)))
    {
        return Err(RECONCILE);
    }
    let messages = raw
        .get("messages")
        .and_then(Value::as_array)
        .ok_or(RECONCILE)?
        .iter()
        .map(|message| {
            let raw = message.as_object().ok_or(RECONCILE)?;
            if MESSAGE
                .iter()
                .any(|key| raw.get(*key).is_some_and(|value| !serializable(value)))
            {
                return Err(RECONCILE);
            }
            Ok(Message { raw, sorted })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut sink = Bounded::default();
    Snapshot {
        raw,
        messages,
        sorted,
    }
    .serialize(&mut serde_json::Serializer::with_formatter(
        &mut sink,
        PythonSeparator,
    ))
    .map_err(|_| RECONCILE)?;
    Ok(sink.0)
}

/// Return whether one new alternate was retained. Same-byte replay returns
/// false but still denotes a capture conflict to the caller. No segment cache
/// or canonical message is changed. Caller owns commit/rollback.
pub(super) fn apply_reviewed_bound_tie(tx: &Transaction<'_>, normalized: &[Value]) -> Result<bool> {
    if tx.is_readonly(DatabaseName::Main).map_err(storage)?
        || tx
            .transaction_state(Some(DatabaseName::Main))
            .map_err(storage)?
            != TransactionState::Write
    {
        return Err(DetachedImportError::OwnerRequired);
    }
    super::write_settings(tx, "wal")?;
    crate::valid_archive(tx).map_err(|_| DetachedImportError::UnsupportedArchive)?;
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
           WHERE type='trigger' OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))
         OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?
    {
        return Err(DetachedImportError::UnsupportedState);
    }

    let records = prepare_packet(normalized)?;
    let [conversation] = records.as_slice() else {
        return Err(RECONCILE);
    };
    if !matches!(conversation.platform, "chatgpt" | "claude" | "gemini") {
        return Err(RECONCILE);
    }
    let known = matched_conversation(tx, conversation, &model_bytes(&conversation.models))?
        .filter(|matched| !matched.clock_advanced)
        .ok_or(RECONCILE)?;
    let mut statement = tx.prepare(
        "SELECT m.id,m.native_id,m.role,m.kind,m.timestamp,m.model,m.text,m.content_hash,m.sequence,v.value
           FROM main.messages m
           LEFT JOIN main.checkpoints v ON v.key='message-version:' || m.id
           WHERE m.conversation_id=?1 ORDER BY m.sequence",
    ).map_err(storage)?;
    let mut rows = statement.query([&conversation.id]).map_err(storage)?;
    let mut tied_edit = false;
    for message in &conversation.messages {
        let row = rows.next().map_err(storage)?.ok_or(RECONCILE)?;
        if !all_text(
            row,
            &[
                Some(&message.id),
                Some(message.native_id),
                Some(message.role),
                Some(message.kind),
                message.timestamp,
                message.model,
            ],
        )
        .map_err(storage)?
            || row.get::<_, i64>(8).map_err(storage)? != message.sequence
        {
            return Err(RECONCILE);
        }
        if same_text(row, 6, Some(message.text)).map_err(storage)? {
            // Only clock-free siblings are admitted: Python otherwise may
            // REPLACE their checkpoints even on an unchanged conflict replay.
            if version(conversation, message).is_some()
                || !same_text(row, 9, None).map_err(storage)?
                || !same_text(row, 7, Some(&message.content_hash)).map_err(storage)?
            {
                return Err(RECONCILE);
            }
            continue;
        }
        let clock = message.updated_at.ok_or(RECONCILE)?;
        if tied_edit
            || aware_timestamp_micros(clock).is_none()
            || !same_text(row, 9, Some(clock)).map_err(storage)?
            || !matches!(row.get_ref(6).map_err(storage)?, ValueRef::Text(text)
                if std::str::from_utf8(text).is_ok())
        {
            return Err(RECONCILE);
        }
        tied_edit = true;
    }
    if !tied_edit || rows.next().map_err(storage)?.is_some() {
        return Err(RECONCILE);
    }
    drop(rows);
    drop(statement);

    let raw = normalized[0].as_object().ok_or(RECONCILE)?;
    let sha = format!("{:x}", Sha256::digest(encode(raw, true)?));
    let stored = String::from_utf8(encode(raw, false)?).map_err(|_| RECONCILE)?;
    let prefix = format!("capture-conflict:{}:", conversation.id);
    let upper = format!("{prefix}~");
    let key = format!("{prefix}{sha}");
    let mut alternatives = tx
        .prepare("SELECT key,value FROM main.checkpoints WHERE key>=?1 AND key<?2 LIMIT 2")
        .map_err(storage)?;
    let mut rows = alternatives.query([&prefix, &upper]).map_err(storage)?;
    if let Some(row) = rows.next().map_err(storage)? {
        if !all_text(row, &[Some(&key), Some(&stored)]).map_err(storage)?
            || rows.next().map_err(storage)?.is_some()
        {
            return Err(RECONCILE);
        }
        return Ok(false);
    }
    drop(rows);
    drop(alternatives);

    let next = known.revision.checked_add(1).ok_or(RECONCILE)?;
    if tx
        .execute(
            "INSERT INTO main.checkpoints(key,value) VALUES (?1,?2)",
            params![key, stored],
        )
        .map_err(storage)?
        != 1
        || tx
            .execute(
                "UPDATE main.conversations SET revision=?1 WHERE id=?2 AND revision=?3",
                params![next, conversation.id, known.revision],
            )
            .map_err(storage)?
            != 1
    {
        return Err(RECONCILE);
    }
    Ok(true)
}
