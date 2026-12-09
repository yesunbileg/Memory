#![forbid(unsafe_code)]

pub mod archive_clock;
pub mod archive_state_witness;
pub mod archive_status;
#[cfg(unix)]
pub mod backup_archive;
pub mod browser_capture_normalize;
pub mod codex_plugin;
pub mod detector;
#[cfg(target_os = "linux")]
pub mod docs;
#[cfg(target_os = "linux")]
pub mod first_publication_baseline;
pub mod import;
pub mod import_resume;
pub mod import_writer;
#[cfg(target_os = "linux")]
pub mod init_archive;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod isolated_service_read;
#[cfg(target_os = "linux")]
pub mod local_archive_build;
#[cfg(target_os = "linux")]
pub mod local_sync_prequeue;
pub mod mask_migration;
pub mod mcp_configured_inventory;
pub mod mcp_configured_sdk_transport;
pub mod mcp_gateway;
pub mod mcp_input;
pub mod native_discovery_envelope;
pub mod native_messaging;
pub mod outbound_receipts;
pub mod partition;
pub mod privacy;
#[cfg(target_os = "linux")]
pub mod prompt_sync_binding;
pub mod render;
#[cfg(target_os = "linux")]
pub mod restore_archive;
pub mod show;
pub mod storage;
mod structural_ids;
pub mod sync_batch;
pub mod sync_cleanup;
pub mod sync_decision;
pub mod sync_engine;
pub mod sync_journal;
pub mod sync_queue;
pub mod sync_recovery;
#[cfg(target_os = "linux")]
pub mod sync_registered_completion;
pub mod terminal_chat;
pub mod terminal_preview;
#[cfg(target_os = "linux")]
pub mod tracked_sdk_upload;
pub mod tui_progress;

use rusqlite::{Connection, DatabaseName, Transaction, TransactionState};

pub const SCHEMA_VERSION: i64 = 3;
type CatalogResult<T> = Result<T, &'static str>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogCounts {
    pub schema_version: i64,
    pub conversations: i64,
    pub messages: i64,
    pub active_segments: i64,
    pub mapped_sources: i64,
    pub pending_jobs: i64,
}

/// Read Memory v3 counts from an already pinned, read-only WAL transaction.
///
/// The owner must set `trusted_schema=OFF`, open the archive with ordinary
/// SQLite locking (not immutable or nolock), and pin `main` with a real read.
/// This function never opens an archive or controls transaction/sidecar lifetime.
pub fn live_counts(tx: &Transaction<'_>) -> CatalogResult<CatalogCounts> {
    validate_live_owner(tx)?;
    catalog_counts(tx)
}

pub(crate) fn validate_live_owner(tx: &Transaction<'_>) -> CatalogResult<()> {
    if !tx
        .is_readonly(DatabaseName::Main)
        .map_err(|_| "archive_unavailable")?
    {
        return Err("readonly_owner_required");
    }
    if tx.is_autocommit()
        || tx
            .transaction_state(Some(DatabaseName::Main))
            .map_err(|_| "archive_unavailable")?
            != TransactionState::Read
    {
        return Err("snapshot_not_pinned");
    }
    if tx
        .pragma_query_value(None, "trusted_schema", |row| row.get::<_, bool>(0))
        .map_err(|_| "archive_unavailable")?
    {
        return Err("unsafe_owner_settings");
    }
    let journal: String = tx
        .pragma_query_value(Some(DatabaseName::Main), "journal_mode", |row| row.get(0))
        .map_err(|_| "archive_unavailable")?;
    if journal != "wal" {
        return Err("wal_owner_required");
    }
    valid_archive(tx)
}

#[doc(hidden)]
pub fn valid_archive(db: &Connection) -> CatalogResult<()> {
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|_| "not_memory_archive")?;
    if version == 0 {
        return Err("not_memory_archive");
    }
    if version != SCHEMA_VERSION {
        return Err("unsupported_schema");
    }
    let tables: i64 = db
        .query_row(
            "SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name IN (
             'conversations','messages','segments','segment_messages','segment_metadata',
             'segment_parents','source_map','sync_jobs','checkpoints','settings',
             'outbound_revisions','source_receipts','legacy_job_snapshots','registered_sources')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "not_memory_archive")?;
    if tables != 14 {
        return Err("not_memory_archive");
    }
    // The current schema has no SQLite application ID. Its revision migration
    // writes a JSON string of 64 lowercase hexadecimal characters as a receipt
    // marker. Return only its shape check, never the receipt key itself.
    let marker: bool = db
        .query_row(
            r#"SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='receipt_key'
               AND typeof(value)='text' AND length(value)=66
               AND substr(value,1,1)='"' AND substr(value,-1)='"'
               AND substr(value,2,64) NOT GLOB '*[^0-9a-f]*')"#,
            [],
            |row| row.get(0),
        )
        .map_err(|_| "not_memory_archive")?;
    if !marker {
        return Err("not_memory_archive");
    }
    Ok(())
}

#[doc(hidden)]
pub fn catalog_counts(db: &Connection) -> CatalogResult<CatalogCounts> {
    db.query_row(
        "SELECT (SELECT count(*) FROM main.conversations),
              (SELECT count(*) FROM main.messages),
              (SELECT count(*) FROM main.segments WHERE state!='retired'),
              (SELECT count(*) FROM main.source_map),
              (SELECT count(*) FROM main.sync_jobs WHERE stage NOT IN ('done','superseded'))",
        [],
        |row| {
            Ok(CatalogCounts {
                schema_version: SCHEMA_VERSION,
                conversations: row.get(0)?,
                messages: row.get(1)?,
                active_segments: row.get(2)?,
                mapped_sources: row.get(3)?,
                pending_jobs: row.get(4)?,
            })
        },
    )
    .map_err(|_| "not_memory_archive")
}
