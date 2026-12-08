//! Unified bound browser transaction candidate exercised only in tests.
//! Production remains behind its reviewed offline admission.

use super::{
    DetachedBrowserReceipt, DetachedImportError, Result, apply_exact_prepared_rows,
    exact_content_edit::apply_reviewed_bound_content_edit, matched_conversation, matched_prefix,
    model_bytes, prepare_packet, require_no_alternate, storage,
    tied_content_merge::apply_reviewed_bound_tie, version,
};
use rusqlite::{Transaction, params};
use serde_json::Value;

const RECONCILE: DetachedImportError = DetachedImportError::RequiresReconciliation;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Resolved {
    Append(DetachedBrowserReceipt),
    Edit(DetachedBrowserReceipt),
    Tie { retained: bool },
}

pub(super) fn append(tx: &Transaction<'_>, normalized: &[Value]) -> Result<DetachedBrowserReceipt> {
    let records = prepare_packet(normalized)?;
    let [c] = records.as_slice() else {
        return Err(RECONCILE);
    };
    if !matches!(c.platform, "chatgpt" | "claude" | "gemini") {
        return Err(RECONCILE);
    }
    require_no_alternate(tx, &c.id)?;
    matched_conversation(tx, c, &model_bytes(&c.models))?
        .filter(|m| !m.clock_advanced)
        .ok_or(RECONCILE)?;
    let prior = matched_prefix(tx, c, false, None)?;
    if prior.length == 0
        || prior.length + 1 != c.messages.len()
        || !prior.advance_versions.is_empty()
        || !prior.restore_versions.is_empty()
        // Exact rowid parity leads this narrow case to permit only a
        // clock-free suffix; prior proved clocks are rewritten in order.
        || version(c, &c.messages[prior.length]).is_some()
    {
        return Err(RECONCILE);
    }
    let outcome = apply_exact_prepared_rows(tx, &records)?;
    if (outcome.inserted, outcome.appended, outcome.exact_replays) != (0, 1, 0) {
        return Err(RECONCILE);
    }
    for message in &c.messages[..prior.length] {
        if let Some(clock) = version(c, message) {
            tx.execute(
                "INSERT OR REPLACE INTO main.checkpoints(key,value) VALUES (?1,?2)",
                params![format!("message-version:{}", message.id), clock],
            )
            .map_err(storage)?;
        }
    }
    tx.execute(
        "UPDATE main.segments SET content_hash='' WHERE state='open' AND id IN (
            SELECT sm.segment_id FROM main.segment_messages sm
            JOIN main.messages m ON m.id=sm.message_id WHERE m.conversation_id=?1)",
        [&c.id],
    )
    .map_err(storage)?;
    Ok(DetachedBrowserReceipt {
        conversations: 1,
        created: 0,
        updated: 1,
        unchanged: 0,
    })
}

fn try_case<T>(tx: &Transaction<'_>, apply: impl FnOnce() -> Result<T>) -> Result<Option<T>> {
    tx.execute_batch("SAVEPOINT memory_reviewed_bound_candidate")
        .map_err(storage)?;
    match apply() {
        Ok(value) => {
            tx.execute_batch("RELEASE memory_reviewed_bound_candidate")
                .map_err(storage)?;
            Ok(Some(value))
        }
        Err(error) => {
            tx.execute_batch(
                "ROLLBACK TO memory_reviewed_bound_candidate;
                 RELEASE memory_reviewed_bound_candidate",
            )
            .map_err(storage)?;
            if error == RECONCILE {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

/// Exactly one authenticated normalized capture, within the binding-checked
/// caller's immediate transaction. Each declined candidate rolls back before
/// the next candidate may inspect rows; storage errors never take another route.
pub(super) fn apply_reviewed_bound_browser(
    tx: &Transaction<'_>,
    normalized: &[Value],
) -> Result<Resolved> {
    if let Some(receipt) = try_case(tx, || append(tx, normalized))? {
        return Ok(Resolved::Append(receipt));
    }
    if let Some(receipt) = try_case(tx, || apply_reviewed_bound_content_edit(tx, normalized))? {
        return Ok(Resolved::Edit(receipt));
    }
    if let Some(retained) = try_case(tx, || apply_reviewed_bound_tie(tx, normalized))? {
        return Ok(Resolved::Tie { retained });
    }
    Err(RECONCILE)
}
