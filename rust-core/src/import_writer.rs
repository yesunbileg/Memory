//! Experimental, detached SQLite writer for a deliberately narrow import scope.

use crate::import::{
    ImportError, PreparedConversation, PreparedMessage, prepare_normalized_packet,
};
use crate::storage::aware_timestamp_micros;
use rusqlite::{
    Connection, DatabaseName, ErrorCode, Row, Transaction, TransactionBehavior, params,
    types::ValueRef,
};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachedImportError {
    InvalidInput(ImportError),
    OwnerRequired,
    UnsupportedArchive,
    UnsupportedState,
    RequiresReconciliation,
    Busy,
    Storage,
    CommitUnconfirmed,
}

/// Result of a completed local transaction, not a browser/publisher receipt.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DetachedImportSummary {
    pub inserted: usize,
    pub exact_replays: usize,
    pub appended: usize,
}

type Result<T> = std::result::Result<T, DetachedImportError>;

fn storage(error: rusqlite::Error) -> DetachedImportError {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => DetachedImportError::Busy,
        _ => DetachedImportError::Storage,
    }
}

fn owner(connection: &Connection) -> Result<()> {
    let writable_idle = connection.is_autocommit()
        && !connection
            .is_readonly(DatabaseName::Main)
            .map_err(storage)?;
    if !writable_idle {
        return Err(DetachedImportError::OwnerRequired);
    }
    write_settings(connection, "delete")
}

fn write_settings(connection: &Connection, required_journal: &str) -> Result<()> {
    let journal: String = connection
        .pragma_query_value(Some(DatabaseName::Main), "journal_mode", |r| r.get(0))
        .map_err(storage)?;
    let synchronous: i64 = connection
        .pragma_query_value(Some(DatabaseName::Main), "synchronous", |r| r.get(0))
        .map_err(storage)?;
    let foreign_keys: bool = connection
        .pragma_query_value(None, "foreign_keys", |r| r.get(0))
        .map_err(storage)?;
    let trusted_schema: bool = connection
        .pragma_query_value(None, "trusted_schema", |r| r.get(0))
        .map_err(storage)?;
    if journal != required_journal || synchronous < 2 || !foreign_keys || trusted_schema {
        return Err(DetachedImportError::OwnerRequired);
    }
    Ok(())
}

fn offline_state(tx: &Transaction<'_>) -> Result<()> {
    crate::valid_archive(tx).map_err(|_| DetachedImportError::UnsupportedArchive)?;
    // Fresh local archives only. No segments, provider bindings, receipts,
    // pending work, or nonstandard triggers (including temporary triggers).
    // Match the Python copy preflight for provider backing tables that may
    // remain even after the publishing configuration has been removed.
    let unsupported: bool = tx
        .query_row(
            "SELECT
               EXISTS(SELECT 1 FROM main.settings WHERE key IN
                 ('notebook_id','storage_path','docs_web_session')
                 OR (key='tui_auto_sync' AND value<>'false'))
            OR EXISTS(SELECT 1 FROM main.segments)
            OR EXISTS(SELECT 1 FROM main.source_map)
            OR EXISTS(SELECT 1 FROM main.sync_jobs)
            OR EXISTS(SELECT 1 FROM main.source_receipts)
            OR EXISTS(SELECT 1 FROM main.registered_sources)
            OR EXISTS(SELECT 1 FROM main.outbound_revisions)
            OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
            OR EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger' OR
                  (type='table' AND (name GLOB 'google_docs_*' OR sql LIKE 'CREATE VIRTUAL TABLE%')))
            OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')",
            [],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if unsupported {
        return Err(DetachedImportError::UnsupportedState);
    }
    Ok(())
}

fn model_bytes(models: &[&str]) -> String {
    // Python persists json.dumps(models, ensure_ascii=False) exactly. Preserve
    // comma-space separators so that the existing writer sees no change.
    let values: Vec<_> = models
        .iter()
        .map(|v| serde_json::to_string(v).expect("JSON string serialization is infallible"))
        .collect();
    format!("[{}]", values.join(", "))
}

fn same_text(row: &Row<'_>, column: usize, expected: Option<&str>) -> rusqlite::Result<bool> {
    let actual = row.get_ref(column)?;
    Ok(match (actual, expected) {
        (ValueRef::Text(bytes), Some(text)) => bytes == text.as_bytes(),
        (ValueRef::Null, None) => true,
        _ => false,
    })
}

fn all_text(row: &Row<'_>, values: &[Option<&str>]) -> rusqlite::Result<bool> {
    for (column, value) in values.iter().enumerate() {
        if !same_text(row, column, *value)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn version<'a>(
    conversation: &PreparedConversation<'a>,
    message: &PreparedMessage<'a>,
) -> Option<&'a str> {
    [
        message.updated_at,
        conversation.updated_at,
        message.timestamp,
    ]
    .into_iter()
    .flatten()
    .find(|clock| !clock.is_empty())
}

struct ExistingConversation {
    revision: i64,
    clock_advanced: bool,
    advanced_from: Option<String>,
}

fn matched_conversation(
    tx: &Transaction<'_>,
    c: &PreparedConversation<'_>,
    models: &str,
) -> Result<Option<ExistingConversation>> {
    let mut statement = tx
        .prepare_cached(
            "SELECT id, external_id, platform, account, title, project,
                         created_at, source_url, models, revision, updated_at
                         FROM main.conversations WHERE id=?1
                         OR (platform=?2 AND account=?3 AND external_id=?4)",
        )
        .map_err(storage)?;
    let mut rows = statement
        .query(params![c.id, c.platform, c.account, c.external_id])
        .map_err(storage)?;
    let Some(row) = rows.next().map_err(storage)? else {
        return Ok(None);
    };
    let same = all_text(
        row,
        &[
            Some(&c.id),
            Some(c.external_id),
            Some(c.platform),
            Some(c.account),
            c.title,
            c.project,
            c.created_at,
            c.source_url,
            Some(models),
        ],
    )
    .map_err(storage)?;
    let revision: i64 = row.get(9).map_err(storage)?;
    let stored_update: Option<String> = row.get(10).map_err(storage)?;
    if !same || revision < 1 || rows.next().map_err(storage)?.is_some() {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    let clock_advanced = stored_update.as_deref() != c.updated_at;
    let advanced_from = if clock_advanced {
        let old = stored_update.filter(|clock| !clock.is_empty());
        let Some(new) = c.updated_at.and_then(aware_timestamp_micros) else {
            return Err(DetachedImportError::RequiresReconciliation);
        };
        if old
            .as_deref()
            .is_some_and(|clock| aware_timestamp_micros(clock).is_none_or(|value| new <= value))
        {
            return Err(DetachedImportError::RequiresReconciliation);
        }
        old
    } else {
        None
    };
    Ok(Some(ExistingConversation {
        revision,
        clock_advanced,
        advanced_from,
    }))
}

struct Prefix<'a> {
    length: usize,
    advance_versions: Vec<&'a str>,
    restore_versions: Vec<(&'a str, &'a str)>,
}

fn matched_prefix<'a>(
    tx: &Transaction<'_>,
    c: &'a PreparedConversation<'_>,
    clock_advanced: bool,
    advanced_from: Option<&str>,
) -> Result<Prefix<'a>> {
    // A complete row, order, and stored source clock must match, not only a
    // digest. This cannot turn an existing changed transcript into a replay.
    let mut query = tx
        .prepare_cached(
            "SELECT m.id, m.native_id, m.role, m.kind, m.text, m.timestamp, m.model,
                  m.content_hash, v.value, m.sequence
                 FROM main.messages m
                 LEFT JOIN main.checkpoints v ON v.key='message-version:' || m.id
                 WHERE m.conversation_id=?1 ORDER BY m.sequence",
        )
        .map_err(storage)?;
    let mut rows = query.query([&c.id]).map_err(storage)?;
    let mut advance_versions = Vec::new();
    let mut restore_versions = Vec::new();
    for (idx, m) in c.messages.iter().enumerate() {
        let Some(row) = rows.next().map_err(storage)? else {
            return Ok(Prefix {
                length: idx,
                advance_versions,
                restore_versions,
            });
        };
        if !all_text(
            row,
            &[
                Some(&m.id),
                Some(m.native_id),
                Some(m.role),
                Some(m.kind),
                Some(m.text),
                m.timestamp,
                m.model,
                Some(&m.content_hash),
            ],
        )
        .map_err(storage)?
            || row.get::<_, i64>(9).map_err(storage)? != m.sequence
        {
            return Err(DetachedImportError::RequiresReconciliation);
        }
        let incoming_version = version(c, m);
        if !same_text(row, 8, incoming_version).map_err(storage)? {
            // A legacy row can lack the checkpoint entirely. Store.ingest
            // then compares against the old conversation clock, or the
            // retained message timestamp if there was no conversation clock.
            // With a fully identical row and unchanged conversation clock
            // those witnesses are exact, so restore only that same clock.
            let fallback = c
                .updated_at
                .filter(|clock| !clock.is_empty())
                .or(m.timestamp);
            let checkpoint_missing = !clock_advanced && same_text(row, 8, None).map_err(storage)?;
            if let Some(incoming) =
                incoming_version.filter(|clock| checkpoint_missing && fallback == Some(*clock))
            {
                restore_versions.push((m.id.as_str(), incoming));
                continue;
            }
            // Store.ingest advances existing fallback versions when the
            // conversation clock advances, even though content hashes stay
            // unchanged. Only the exact old-to-new pair is admissible here.
            if !clock_advanced
                || incoming_version != c.updated_at
                // If there was no conversation clock, Python could fall
                // back to the retained message timestamp instead. Do not
                // infer the old version for a dated or mismatched prefix.
                || (advanced_from.is_none() && m.timestamp.is_some_and(|clock| !clock.is_empty()))
                || !same_text(row, 8, advanced_from).map_err(storage)?
            {
                return Err(DetachedImportError::RequiresReconciliation);
            }
            advance_versions.push(m.id.as_str());
        }
    }
    if rows.next().map_err(storage)?.is_some() {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    Ok(Prefix {
        length: c.messages.len(),
        advance_versions,
        restore_versions,
    })
}

fn require_no_alternate(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let prefix = format!("capture-conflict:{id}:");
    let upper = format!("{prefix}~");
    let alternate: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key>=?1 AND key<?2)",
            [&prefix, &upper],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if alternate {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    Ok(())
}

fn insert_conversation(
    tx: &Transaction<'_>,
    c: &PreparedConversation<'_>,
    models: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO main.conversations
         (id,external_id,platform,account,title,project,created_at,updated_at,source_url,models,revision)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1)",
        params![
            c.id, c.external_id, c.platform, c.account, c.title, c.project,
            c.created_at, c.updated_at, c.source_url, models,
        ],
    ).map_err(storage)?;
    Ok(())
}

fn insert_message_suffix(
    tx: &Transaction<'_>,
    c: &PreparedConversation<'_>,
    start: usize,
) -> Result<()> {
    let mut dangling = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?1)")
        .map_err(storage)?;
    let mut messages = tx
        .prepare_cached(
            "INSERT INTO main.messages
         (id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        )
        .map_err(storage)?;
    let mut checkpoints = tx
        .prepare_cached("INSERT INTO main.checkpoints (key,value) VALUES (?1,?2)")
        .map_err(storage)?;
    for m in &c.messages[start..] {
        let key = format!("message-version:{}", m.id);
        if dangling
            .query_row([&key], |r| r.get::<_, bool>(0))
            .map_err(storage)?
        {
            return Err(DetachedImportError::RequiresReconciliation);
        }
        messages
            .execute(params![
                m.id,
                c.id,
                m.native_id,
                m.sequence,
                m.role,
                m.kind,
                m.text,
                m.timestamp,
                m.model,
                m.content_hash,
            ])
            .map_err(storage)?;
        if let Some(clock) = version(c, m) {
            checkpoints.execute([&key, clock]).map_err(storage)?;
        }
    }
    Ok(())
}

fn prepare_packet(normalized: &[Value]) -> Result<Vec<PreparedConversation<'_>>> {
    let conversations =
        prepare_normalized_packet(normalized).map_err(DetachedImportError::InvalidInput)?;
    for c in &conversations {
        let unique_models: HashSet<_> = c.models.iter().collect();
        if unique_models.len() != c.models.len()
            || c.messages
                .iter()
                .enumerate()
                .any(|(i, m)| i64::try_from(i + 1) != Ok(m.sequence))
        {
            return Err(DetachedImportError::RequiresReconciliation);
        }
    }
    Ok(conversations)
}

// Owns neither connection nor commit. In production this is private to the
// validated DELETE transaction below; only synthetic unit tests borrow WAL.
fn apply_prepared(
    tx: &Transaction<'_>,
    conversations: &[PreparedConversation<'_>],
) -> Result<DetachedImportSummary> {
    offline_state(tx)?;
    let mut summary = DetachedImportSummary::default();
    for c in conversations {
        require_no_alternate(tx, &c.id)?;
        let models = model_bytes(&c.models);
        match matched_conversation(tx, c, &models)? {
            Some(existing) => {
                let prefix = matched_prefix(
                    tx,
                    c,
                    existing.clock_advanced,
                    existing.advanced_from.as_deref(),
                )?;
                if !prefix.restore_versions.is_empty() {
                    let mut insert = tx
                        .prepare_cached("INSERT INTO main.checkpoints (key,value) VALUES (?1,?2)")
                        .map_err(storage)?;
                    for (id, clock) in prefix.restore_versions {
                        insert
                            .execute(params![format!("message-version:{id}"), clock])
                            .map_err(storage)?;
                    }
                }
                if prefix.length == c.messages.len() {
                    if existing.clock_advanced {
                        // This operation counts only strict suffix appends,
                        // not metadata-only updates.
                        return Err(DetachedImportError::RequiresReconciliation);
                    }
                    summary.exact_replays += 1;
                } else {
                    let next = existing
                        .revision
                        .checked_add(1)
                        .ok_or(DetachedImportError::RequiresReconciliation)?;
                    insert_message_suffix(tx, c, prefix.length)?;
                    if !prefix.advance_versions.is_empty() {
                        let mut write = tx
                            .prepare_cached(if existing.advanced_from.is_some() {
                                "UPDATE main.checkpoints SET value=?1 WHERE key=?2 AND value=?3"
                            } else {
                                "INSERT INTO main.checkpoints (value,key) VALUES (?1,?2)"
                            })
                            .map_err(storage)?;
                        for id in prefix.advance_versions {
                            let key = format!("message-version:{id}");
                            let written = if let Some(old) = &existing.advanced_from {
                                write.execute(params![c.updated_at, key, old])
                            } else {
                                write.execute(params![c.updated_at, key])
                            }
                            .map_err(storage)?;
                            if written != 1 {
                                return Err(DetachedImportError::RequiresReconciliation);
                            }
                        }
                    }
                    tx.execute(
                        "UPDATE main.conversations SET revision=?1,updated_at=?2 WHERE id=?3",
                        params![next, c.updated_at, c.id],
                    )
                    .map_err(storage)?;
                    summary.appended += 1;
                }
            }
            None => {
                insert_conversation(tx, c, &models)?;
                insert_message_suffix(tx, c, 0)?;
                summary.inserted += 1;
            }
        }
    }
    Ok(summary)
}

/// Atomically import already normalized, alias-free insert, exact replay,
/// or exact-prefix append records into a trusted, private *detached* Memory v3 archive.
///
/// The caller owns the closed copy and must open it with normal SQLite
/// locking, read-write, DELETE journaling, synchronous FULL or EXTRA,
/// foreign keys on and trusted schema off. Do not use alongside Python or
/// another writer, on an original archive, or for an externally supplied DB.
/// The helper does not accept a database path, initialize/migrate anything,
/// touch publication state, or send external/production receipts.
///
/// An existing conversation must have exactly matching metadata and the incoming
/// transcript must contain every stored message as an unchanged, dense prefix.
/// A nonempty suffix advances the local revision once, and may advance a supported
/// timezone-aware conversation clock and exactly matching fallback versions.
/// If an identical legacy row has no version checkpoint, its exact retained
/// fallback clock can be restored without a revision change. An exact replay
/// may therefore repair checkpoints without changing rows or identities.
/// A previously undated prefix may acquire inherited versions only when no
/// prior message timestamp or checkpoint competes with the first aware clock.
/// Edits, truncated snapshots, other metadata/version changes, conflicting
/// identities and alternates abort the entire packet.
/// Neither a failed/unsupported call nor a commit-unconfirmed outcome is a
/// receipt or permission to fall back to a second writer on the same archive.
pub fn apply_detached_import(
    connection: &mut Connection,
    normalized: &[Value],
) -> Result<DetachedImportSummary> {
    let conversations = prepare_packet(normalized)?;
    owner(connection)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    let summary = apply_prepared(&tx, &conversations)?;
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(summary)
}

#[cfg(test)]
#[path = "import_writer_wal_tests.rs"]
mod synthetic_wal_tests;
