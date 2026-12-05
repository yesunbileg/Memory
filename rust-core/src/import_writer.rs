//! Experimental, detached SQLite writer for a deliberately narrow import scope.

use crate::import::{
    ImportError, PreparedConversation, PreparedMessage, prepare_normalized_packet,
};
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
                  (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))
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

fn matched_conversation_revision(
    tx: &Transaction<'_>,
    c: &PreparedConversation<'_>,
    models: &str,
) -> Result<Option<i64>> {
    let mut statement = tx
        .prepare_cached(
            "SELECT id, external_id, platform, account, title, project,
                         created_at, updated_at, source_url, models, revision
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
            c.updated_at,
            c.source_url,
            Some(models),
        ],
    )
    .map_err(storage)?;
    let revision: i64 = row.get(10).map_err(storage)?;
    if !same || revision < 1 || rows.next().map_err(storage)?.is_some() {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    Ok(Some(revision))
}

fn matched_prefix_len(tx: &Transaction<'_>, c: &PreparedConversation<'_>) -> Result<usize> {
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
    for (idx, m) in c.messages.iter().enumerate() {
        let Some(row) = rows.next().map_err(storage)? else {
            return Ok(idx);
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
                version(c, m),
            ],
        )
        .map_err(storage)?
            || row.get::<_, i64>(9).map_err(storage)? != m.sequence
        {
            return Err(DetachedImportError::RequiresReconciliation);
        }
    }
    if rows.next().map_err(storage)?.is_some() {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    Ok(c.messages.len())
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
        match matched_conversation_revision(tx, c, &models)? {
            Some(revision) => {
                let prefix = matched_prefix_len(tx, c)?;
                if prefix == c.messages.len() {
                    summary.exact_replays += 1;
                } else {
                    let next = revision
                        .checked_add(1)
                        .ok_or(DetachedImportError::RequiresReconciliation)?;
                    insert_message_suffix(tx, c, prefix)?;
                    tx.execute(
                        "UPDATE main.conversations SET revision=?1 WHERE id=?2",
                        params![next, c.id],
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
/// transcript must contain every stored message and version checkpoint as an
/// unchanged, dense prefix. A nonempty suffix inserts new rows and advances the
/// local revision once. Edits, truncated snapshots, changed metadata or versions,
/// conflicting identities and alternates abort the entire packet.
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
