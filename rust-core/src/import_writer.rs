//! SQLite writes for a deliberately narrow normalized import scope.

#[cfg(target_os = "linux")]
pub mod isolated_owner;

#[cfg(target_os = "linux")]
#[path = "import_writer/canonical_live.rs"]
mod canonical_live;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use canonical_live::apply_admitted_live_rows;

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

// Owns neither connection nor commit. Callers establish their own boundary,
// verify the archive, and retain the transaction until success or rollback.
fn apply_prepared(
    tx: &Transaction<'_>,
    conversations: &[PreparedConversation<'_>],
) -> Result<DetachedImportSummary> {
    offline_state(tx)?;
    apply_exact_prepared_rows(tx, conversations)
}

// Core does not authorize archive state. Production callers always enter
// through apply_prepared; the synthetic bound test deliberately does not.
fn apply_exact_prepared_rows(
    tx: &Transaction<'_>,
    conversations: &[PreparedConversation<'_>],
) -> Result<DetachedImportSummary> {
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

/// A fingerprint observed by the caller around capture of one explicitly
/// selected OpenCode source. The caller owns source selection and stability
/// checks; this token is not evidence that the source still exists.
pub struct DetachedOpenCodeCheckpoint<'a> {
    pub account: &'a str,
    pub selected_path: &'a std::path::Path,
    pub expected: Option<&'a str>,
    pub fingerprint: &'a str,
}

/// Apply an OpenCode insert/exact-prefix append and advance its source ledger
/// in one detached transaction. Same fingerprint is an unchanged source
/// (including a retry after a lost successful response); another observed
/// value causes reconciliation without writing. The caller must satisfy
/// all the same ownership constraints as [apply_detached_import].
pub fn apply_detached_opencode_source(
    connection: &mut Connection,
    normalized: &[Value],
    checkpoint: DetachedOpenCodeCheckpoint<'_>,
) -> Result<Option<DetachedImportSummary>> {
    use rusqlite::{OptionalExtension, types::Value as SqlValue};

    let valid_hash = |value: &str| {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    let path = checkpoint
        .selected_path
        .to_str()
        .filter(|value| {
            checkpoint.selected_path.is_absolute() && value.len() <= 8192 && !value.contains('\0')
        })
        .ok_or(DetachedImportError::RequiresReconciliation)?;
    if checkpoint.account.is_empty()
        || checkpoint.account.len() > 1024
        || checkpoint.account.contains('\0')
        || !valid_hash(checkpoint.fingerprint)
        || checkpoint.expected.is_some_and(|value| !valid_hash(value))
    {
        return Err(DetachedImportError::RequiresReconciliation);
    }

    let key = format!("opencode:{}:{path}", checkpoint.account);
    owner(connection)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    offline_state(&tx)?;
    let stored: Option<SqlValue> = tx
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1 COLLATE BINARY",
            [&key],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let observed = match &stored {
        None => None,
        Some(SqlValue::Text(value)) => Some(value.as_str()),
        Some(_) => return Err(DetachedImportError::RequiresReconciliation),
    };
    if observed == Some(checkpoint.fingerprint) {
        tx.rollback().map_err(storage)?;
        return Ok(None);
    }
    if observed != checkpoint.expected {
        return Err(DetachedImportError::RequiresReconciliation);
    }

    let conversations = prepare_packet(normalized)?;
    if conversations
        .iter()
        .any(|record| record.platform != "opencode" || record.account != checkpoint.account)
    {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    let summary = apply_prepared(&tx, &conversations)?;
    tx.execute(
        "INSERT OR REPLACE INTO main.checkpoints (key,value) VALUES (?1,?2)",
        params![key, checkpoint.fingerprint],
    )
    .map_err(storage)?;
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(Some(summary))
}

/// Counts for the supported exact subset of browser save_packet. A value is
/// returned only after the detached transaction commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetachedBrowserReceipt {
    pub conversations: usize,
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
}

/// Commit already verified and normalized browser records to the intended
/// detached archive. Authentication and browser principal isolation belong to
/// the caller; this is not a replacement for the native host input boundary.
/// Existing conflicting snapshots must still be reconciled by the previous
/// writer before this route can be activated.
pub fn apply_detached_browser_packet(
    connection: &mut Connection,
    archive_instance: &str,
    normalized: &[Value],
) -> Result<DetachedBrowserReceipt> {
    browser_packet(
        connection,
        archive_instance,
        normalized,
        "delete",
        || Ok(()),
    )
}

fn browser_packet(
    connection: &mut Connection,
    archive_instance: &str,
    normalized: &[Value],
    required_journal: &str,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<DetachedBrowserReceipt> {
    use rusqlite::{OptionalExtension, types::Value as SqlValue};

    if archive_instance.len() != 32
        || !archive_instance
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    let conversations = prepare_packet(normalized)?;
    if conversations
        .iter()
        .any(|record| !matches!(record.platform, "chatgpt" | "claude" | "gemini"))
    {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    if !connection.is_autocommit()
        || connection
            .is_readonly(DatabaseName::Main)
            .map_err(storage)?
    {
        return Err(DetachedImportError::OwnerRequired);
    }
    write_settings(connection, required_journal)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    offline_state(&tx)?;
    let setting: Option<SqlValue> = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key='archive_instance_id' COLLATE BINARY",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    if !matches!(setting, Some(SqlValue::Text(text))
        if serde_json::from_str::<String>(&text).ok().as_deref() == Some(archive_instance))
    {
        // Unlike Store.archive_instance_id() this route never initializes an
        // identity. A packet may not bind itself to an uninitialized copy.
        return Err(DetachedImportError::RequiresReconciliation);
    }
    let summary = apply_prepared(&tx, &conversations)?;
    before_commit()?;
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(DetachedBrowserReceipt {
        conversations: conversations.len(),
        created: summary.inserted,
        updated: summary.appended,
        unchanged: summary.exact_replays,
    })
}

#[cfg(target_os = "linux")]
use crate::browser_capture_normalize::GeminiCaptureMode;

/// Same-owner browser write after its origin, exact packet, account and
/// cooperative path fence are independently admitted by the normal host.
/// A portable result is returned only when no transaction was opened or an
/// explicit rollback succeeded. The selected route cannot retry a commit.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn apply_ordinary_local_browser_packet(
    connection: &mut Connection,
    archive_instance: &str,
    normalized: &[Value],
    fence: impl Fn() -> Result<()>,
) -> std::result::Result<Option<DetachedBrowserReceipt>, OrdinaryBrowserError> {
    apply_ordinary_browser_rows(
        connection,
        archive_instance,
        normalized,
        None,
        GeminiCaptureMode::Stable,
        fence,
    )
}

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn apply_ordinary_local_gemini_packet(
    connection: &mut Connection,
    archive_instance: &str,
    capture: &crate::browser_capture_normalize::OrdinaryGeminiCapture,
    fence: impl Fn() -> Result<()>,
) -> std::result::Result<Option<DetachedBrowserReceipt>, OrdinaryBrowserError> {
    let (bound_archive, account, rows, mode) = capture.admitted();
    if bound_archive != archive_instance {
        return Err(OrdinaryBrowserError::ArchiveChanged);
    }
    apply_ordinary_browser_rows(
        connection,
        archive_instance,
        rows,
        Some(account),
        mode,
        fence,
    )
}

#[cfg(target_os = "linux")]
fn apply_ordinary_browser_rows(
    connection: &mut Connection,
    archive_instance: &str,
    normalized: &[Value],
    gemini_account: Option<&str>,
    mode: GeminiCaptureMode,
    fence: impl Fn() -> Result<()>,
) -> std::result::Result<Option<DetachedBrowserReceipt>, OrdinaryBrowserError> {
    use DetachedImportError as E;
    use OrdinaryBrowserError as Browser;
    use rusqlite::{OptionalExtension, types::Value as SqlValue};
    if archive_instance.len() != 32
        || !archive_instance
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(Browser::ArchiveChanged);
    }
    let conversations = match prepare_packet(normalized) {
        Ok(rows) => rows,
        Err(E::RequiresReconciliation | E::InvalidInput(_)) => return Ok(None),
        Err(_) => return Err(Browser::Unavailable),
    };
    if conversations.iter().any(|record| {
        if let Some(account) = gemini_account {
            return record.platform != "gemini" || record.account != account;
        }
        !matches!(record.platform, "chatgpt" | "claude")
            || !record
                .account
                .strip_prefix("browser-principal-v1:")
                .is_some_and(|id| {
                    id.len() == 64
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
    }) {
        return Ok(None);
    }
    if !connection.is_autocommit()
        || connection
            .is_readonly(DatabaseName::Main)
            .map_err(|_| Browser::Unavailable)?
    {
        return Err(Browser::Unavailable);
    }
    write_settings(connection, "wal").map_err(|_| Browser::Unavailable)?;
    fence().map_err(|_| Browser::ArchiveChanged)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| match storage(error) {
            E::Busy => Browser::Busy,
            _ => Browser::Unavailable,
        })?;
    let outcome =
        (|| {
            let identity: Option<SqlValue> = tx.query_row(
            "SELECT value FROM main.settings WHERE key='archive_instance_id' COLLATE BINARY",
            [], |row| row.get(0),
        ).optional().map_err(|_| Browser::Unavailable)?;
            if !matches!(identity, Some(SqlValue::Text(text))
            if serde_json::from_str::<String>(&text).ok().as_deref() == Some(archive_instance))
            {
                return Err(Browser::ArchiveChanged);
            }
            fence().map_err(|_| Browser::ArchiveChanged)?;
            // A very narrow configured-but-unused NotebookLM archive is
            // also local-only for ordinary stable ChatGPT, one verified Dot
            // room, a single verified Claude account, or a stable-ID Gemini
            // batch under one selected account projection. The direct
            // parsers check the exact URLs and existing account namespaces;
            // positional and session-fallback Gemini scopes stay unchanged.
            // All branches retain the same exact-schema, disabled-publication,
            // no-provider-effects witness before and after the row transaction.
            let allowed_configured_capture = conversations.first().is_some_and(|first| match first
                .platform
            {
                "chatgpt" if first.external_id.starts_with("dot:") => conversations.len() == 1,
                "chatgpt" => conversations.iter().all(|record| {
                    record.platform == "chatgpt" && !record.external_id.starts_with("dot:")
                }),
                "claude" => conversations
                    .iter()
                    .all(|record| record.platform == "claude" && record.account == first.account),
                "gemini" => {
                    gemini_account == Some(first.account)
                        && mode == GeminiCaptureMode::Stable
                        && first.account.starts_with("gemini-account-")
                        && conversations.iter().all(|record| {
                            record.platform == "gemini" && record.account == first.account
                        })
                }
                _ => false,
            });
            let configured = match offline_state(&tx) {
                Ok(()) => None,
                Err(E::UnsupportedState) if allowed_configured_capture => Some(
                    opencode_configured_local::snapshot(&tx, true).map_err(|error| {
                        if error == E::RequiresReconciliation {
                            Browser::NeedsPortable
                        } else {
                            Browser::Unavailable
                        }
                    })?,
                ),
                Err(E::UnsupportedArchive | E::UnsupportedState) => {
                    return Err(Browser::NeedsPortable);
                }
                Err(_) => return Err(Browser::Unavailable),
            };
            let result = match mode {
                GeminiCaptureMode::Stable => {
                    if ordinary_dot_edit(&tx, normalized, &conversations)
                        .map_err(|_| Browser::Unavailable)?
                    {
                        Ok(DetachedImportSummary {
                            inserted: 0,
                            appended: 1,
                            exact_replays: 0,
                        })
                    } else {
                        apply_exact_prepared_rows(&tx, &conversations)
                    }
                }
                GeminiCaptureMode::PositionalReplay => {
                    prove_exact_browser_replays(&tx, &conversations)
                }
                GeminiCaptureMode::PositionalFirst => {
                    insert_or_replay_positional_capture(&tx, &conversations)
                }
            }
            .map_err(|error| match error {
                E::UnsupportedArchive
                | E::UnsupportedState
                | E::RequiresReconciliation
                | E::InvalidInput(_) => Browser::NeedsPortable,
                _ => Browser::Unavailable,
            })?;
            if let Some(scope) = configured.as_deref() {
                opencode_configured_local::witness(&tx, scope, false)
                    .map_err(|_| Browser::Unavailable)?;
            }
            fence().map_err(|_| Browser::ArchiveChanged)?;
            Ok(result)
        })();
    let counts = match outcome {
        Ok(counts) => counts,
        Err(error) => {
            tx.rollback().map_err(|_| Browser::Unconfirmed)?;
            fence().map_err(|_| Browser::ArchiveChanged)?;
            return if error == Browser::NeedsPortable {
                Ok(None)
            } else {
                Err(error)
            };
        }
    };
    tx.commit().map_err(|_| Browser::Unconfirmed)?;
    fence().map_err(|_| Browser::Unconfirmed)?;
    Ok(Some(DetachedBrowserReceipt {
        conversations: conversations.len(),
        created: counts.inserted,
        updated: counts.appended,
        unchanged: counts.exact_replays,
    }))
}

// A single visible Dot message carries its own stable ID and update clock.
// Other provider/account shapes, clock-ties, reorder and batch edits retain
// their established writer until independently qualified.
#[cfg(target_os = "linux")]
fn ordinary_dot_edit(
    tx: &Transaction<'_>,
    normalized: &[Value],
    conversations: &[PreparedConversation<'_>],
) -> Result<bool> {
    let [conversation] = conversations else {
        return Ok(false);
    };
    if conversation.platform != "chatgpt"
        || !conversation.external_id.starts_with("dot:")
        || !conversation
            .messages
            .iter()
            .any(|message| message.updated_at.is_some())
    {
        return Ok(false);
    }
    tx.execute_batch("SAVEPOINT ordinary_dot_exact_edit")
        .map_err(storage)?;
    match exact_content_edit::apply_reviewed_bound_content_edit(tx, normalized) {
        Ok(receipt)
            if receipt.conversations == 1
                && receipt.updated == 1
                && receipt.created == 0
                && receipt.unchanged == 0 =>
        {
            tx.execute_batch("RELEASE ordinary_dot_exact_edit")
                .map_err(storage)?;
            Ok(true)
        }
        Ok(_) => Err(DetachedImportError::CommitUnconfirmed),
        Err(error) => {
            tx.execute_batch(
                "ROLLBACK TO ordinary_dot_exact_edit; RELEASE ordinary_dot_exact_edit",
            )
            .map_err(storage)?;
            match error {
                DetachedImportError::RequiresReconciliation => Ok(false),
                other => Err(other),
            }
        }
    }
}

// Do not let the general append path infer a correspondence for positions.
#[cfg(target_os = "linux")]
fn insert_or_replay_positional_capture(
    tx: &Transaction<'_>,
    conversations: &[PreparedConversation<'_>],
) -> Result<DetachedImportSummary> {
    let mut summary = DetachedImportSummary::default();
    let mut seen = HashSet::new();
    for c in conversations {
        if !seen.insert(c.id.as_str()) {
            return Err(DetachedImportError::RequiresReconciliation);
        }
        require_no_alternate(tx, &c.id)?;
        let models = model_bytes(&c.models);
        if let Some(existing) = matched_conversation(tx, c, &models)? {
            prove_exact_browser_replay(tx, c, existing)?;
            summary.exact_replays += 1;
            continue;
        }
        let orphaned: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.messages WHERE conversation_id=?1)",
                [&c.id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if orphaned {
            return Err(DetachedImportError::RequiresReconciliation);
        }
        insert_conversation(tx, c, &models)?;
        insert_message_suffix(tx, c, 0)?;
        summary.inserted += 1;
    }
    Ok(summary)
}

#[cfg(target_os = "linux")]
fn prove_exact_browser_replay(
    tx: &Transaction<'_>,
    conversation: &PreparedConversation<'_>,
    existing: ExistingConversation,
) -> Result<()> {
    if existing.clock_advanced {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    let prefix = matched_prefix(tx, conversation, false, None)?;
    if prefix.length != conversation.messages.len()
        || !prefix.advance_versions.is_empty()
        || !prefix.restore_versions.is_empty()
    {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    Ok(())
}

// Positional source IDs can shift when history changes. Never infer a row
// correspondence or create even a stable-ID sibling from a positional batch:
// the entire archived snapshot and its exact clocks must already exist.
#[cfg(target_os = "linux")]
fn prove_exact_browser_replays(
    tx: &Transaction<'_>,
    conversations: &[PreparedConversation<'_>],
) -> Result<DetachedImportSummary> {
    for c in conversations {
        require_no_alternate(tx, &c.id)?;
        let existing = matched_conversation(tx, c, &model_bytes(&c.models))?
            .ok_or(DetachedImportError::RequiresReconciliation)?;
        prove_exact_browser_replay(tx, c, existing)?;
    }
    Ok(DetachedImportSummary {
        exact_replays: conversations.len(),
        ..DetachedImportSummary::default()
    })
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrdinaryBrowserError {
    ArchiveChanged,
    NeedsPortable,
    Busy,
    Unavailable,
    Unconfirmed,
}

// Activated only by the independently guarded ordinary Dot owner above.
#[cfg(any(target_os = "linux", test))]
#[path = "import_writer/exact_content_edit.rs"]
mod exact_content_edit;

#[cfg(test)]
#[path = "import_writer/tied_content_merge.rs"]
mod tied_content_merge;

// Admission prerequisite only: no production bound owner enablement.
#[cfg(test)]
#[path = "import_writer/bound_binding_guard.rs"]
mod bound_binding_guard;

#[cfg(test)]
#[path = "import_writer/bound_receipt_review.rs"]
mod bound_receipt_review;

#[cfg(test)]
#[path = "import_writer/reviewed_bound_pipeline.rs"]
mod reviewed_bound_pipeline;

#[cfg(target_os = "linux")]
#[doc(hidden)]
#[path = "codex_first_rollout.rs"]
pub mod codex_first_rollout;

#[cfg(target_os = "linux")]
#[path = "codex_rollout_decode.rs"]
pub mod codex_rollout_decode;

#[cfg(target_os = "linux")]
#[path = "opencode_json_rollout.rs"]
pub mod opencode_json_rollout;

#[cfg(target_os = "linux")]
#[path = "opencode_json_decode.rs"]
pub mod opencode_json_decode;

#[cfg(target_os = "linux")]
#[path = "opencode_sqlite_decode.rs"]
mod opencode_sqlite_decode;

#[cfg(target_os = "linux")]
#[path = "opencode_directory_select.rs"]
pub mod opencode_directory_select;

#[cfg(target_os = "linux")]
#[path = "opencode_mixed_write.rs"]
pub mod opencode_mixed_write;

#[cfg(target_os = "linux")]
#[path = "opencode_configured_local.rs"]
mod opencode_configured_local;

#[cfg(target_os = "linux")]
#[path = "import_writer/local_lifecycle_hook.rs"]
pub mod local_lifecycle_hook;

#[cfg(target_os = "linux")]
#[path = "import_writer/lifecycle_codex_index.rs"]
mod lifecycle_codex_index;

#[cfg(target_os = "linux")]
#[path = "import_writer/indexed_codex_refresh.rs"]
mod indexed_codex_refresh;
