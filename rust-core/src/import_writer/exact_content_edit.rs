//! One exact, clock-proven existing-browser text replacement. No admission
//! for a service or activation is implied. This is exercised only by tests.

use super::{
    DetachedBrowserReceipt, DetachedImportError, Result, all_text, matched_conversation,
    model_bytes, prepare_packet, require_no_alternate, same_text, storage, version,
};
use crate::storage::aware_timestamp_micros;
use rusqlite::{DatabaseName, Transaction, TransactionState, params, types::ValueRef};
use serde_json::Value;

const RECONCILE: DetachedImportError = DetachedImportError::RequiresReconciliation;

/// Apply a single proved edit inside the owner's existing write transaction.
/// Callers must roll back on every error. No path/identity admission, commit,
/// fallback, sync, publish, or provider interaction is performed here.
pub(super) fn apply_reviewed_bound_content_edit(
    tx: &Transaction<'_>,
    normalized: &[Value],
) -> Result<DetachedBrowserReceipt> {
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
    let unsafe_schema: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
           WHERE type='trigger' OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))
           OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')",
            [],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if unsafe_schema {
        return Err(DetachedImportError::UnsupportedState);
    }

    let records = prepare_packet(normalized)?;
    let [conversation] = records.as_slice() else {
        return Err(RECONCILE);
    };
    if !matches!(conversation.platform, "chatgpt" | "claude" | "gemini") {
        return Err(RECONCILE);
    }

    require_no_alternate(tx, &conversation.id)?;
    let matched = matched_conversation(tx, conversation, &model_bytes(&conversation.models))?
        .filter(|existing| !existing.clock_advanced)
        .ok_or(RECONCILE)?;
    let next = matched.revision.checked_add(1).ok_or(RECONCILE)?;

    let (message, version_writes) = {
        let mut rows_query = tx
            .prepare(
                "SELECT m.id,m.native_id,m.role,m.kind,m.timestamp,m.model,m.text,
                    m.content_hash,m.sequence,v.value
             FROM main.messages m
             LEFT JOIN main.checkpoints v ON v.key='message-version:' || m.id
             WHERE m.conversation_id=?1 ORDER BY m.sequence",
            )
            .map_err(storage)?;
        let mut rows = rows_query.query([&conversation.id]).map_err(storage)?;
        let mut target = None;
        let mut version_writes = Vec::new();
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
                let clock = version(conversation, message);
                if !same_text(row, 7, Some(&message.content_hash)).map_err(storage)?
                    || !same_text(row, 9, clock).map_err(storage)?
                {
                    return Err(RECONCILE);
                }
                if let Some(clock) = clock {
                    version_writes.push((&message.id, clock));
                }
                continue;
            }
            // Require an existing, explicit aware version witness and a
            // strictly newer per-message clock (no metadata-clock inference).
            // Equal timestamps belong to Python's conflict retention path.
            let older = match row.get_ref(9).map_err(storage)? {
                ValueRef::Text(bytes) => std::str::from_utf8(bytes)
                    .ok()
                    .and_then(aware_timestamp_micros),
                _ => None,
            }
            .ok_or(RECONCILE)?;
            let proposed = message.updated_at.ok_or(RECONCILE)?;
            if aware_timestamp_micros(proposed).is_none_or(|new| new <= older)
                || target.is_some()
                || !matches!(row.get_ref(6).map_err(storage)?, ValueRef::Text(bytes)
                    if std::str::from_utf8(bytes).is_ok())
                || !matches!(row.get_ref(7).map_err(storage)?, ValueRef::Text(bytes)
                    if bytes.len() == 64 && bytes.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)))
                || same_text(row, 7, Some(&message.content_hash)).map_err(storage)?
            {
                return Err(RECONCILE);
            }
            target = Some(message);
            version_writes.push((&message.id, proposed));
        }
        if rows.next().map_err(storage)?.is_some() {
            return Err(RECONCILE);
        }
        (target.ok_or(RECONCILE)?, version_writes)
    };
    if tx
        .execute(
            "UPDATE main.messages SET text=?1,content_hash=?2 WHERE id=?3 AND conversation_id=?4",
            params![
                message.text,
                message.content_hash,
                message.id,
                conversation.id
            ],
        )
        .map_err(storage)?
        != 1
    {
        return Err(RECONCILE);
    }
    // Match Python's REPLACE in message order. Even an unchanged sibling
    // with an equal, proved clock is replaced by Python, changing its rowid.
    for (id, clock) in version_writes {
        tx.execute(
            "INSERT OR REPLACE INTO main.checkpoints(key,value) VALUES (?1,?2)",
            params![format!("message-version:{id}"), clock],
        )
        .map_err(storage)?;
    }
    // A content edit dirties the local cache of every containing segment,
    // including sealed/retired ones. Immutable outbound bytes, aliases,
    // provider receipts and job journals are intentionally not written.
    tx.execute(
        "UPDATE main.segments SET content_hash='' WHERE id IN (
            SELECT segment_id FROM main.segment_messages WHERE message_id=?1)",
        [&message.id],
    )
    .map_err(storage)?;
    if tx
        .execute(
            "UPDATE main.conversations SET revision=?1 WHERE id=?2 AND revision=?3",
            params![next, conversation.id, matched.revision],
        )
        .map_err(storage)?
        != 1
    {
        return Err(RECONCILE);
    }
    tx.execute(
        "UPDATE main.segments SET content_hash='' WHERE state='open' AND id IN (
             SELECT sm.segment_id FROM main.segment_messages sm
             JOIN main.messages m ON m.id=sm.message_id WHERE m.conversation_id=?1)",
        [&conversation.id],
    )
    .map_err(storage)?;
    Ok(DetachedBrowserReceipt {
        conversations: 1,
        created: 0,
        updated: 1,
        unchanged: 0,
    })
}
