//! A complete CLI sync over one existing mapped cleanup job. Rust owns all
//! effects except the fixed installed SDK worker's read inventory/readiness.
use super::{
    BASE, FAILURE, QUERY_FAILURE, REVISIONS, directory, live_show,
    local_sync_stale::{companions, named_private, version, work_file},
    lock_named, open_lock, output, private, same_directory, schema, suffix,
};
use memory_rust_catalog::{
    archive_status,
    mcp_configured_inventory::observe_inventory,
    mcp_configured_sdk_transport::TransportError,
    prompt_sync_binding::{CLEANUP_COMPLETED_EXIT, Packet},
    sync_queue::{Dispatch, Stage, dispatch, retry},
    valid_archive,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, config::DbConfig,
    params,
};
use rustix::{
    fs::{self as rx, AtFlags},
    io::Errno,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    os::unix::fs::MetadataExt,
    path::Path,
    process::ExitCode,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[path = "local_sync_replacement_cleanup.rs"]
mod replacement;

// The cleanup state machine consumes only typed native provider evidence.
// A production transport must authenticate the notebook and retain a single
// verified session; absent that capability, refuse before provider effects.
trait CleanupTransport {
    fn cleanup_inventory(&mut self, sequence: u8) -> Result<Value, TransportError>;
    fn cleanup_wait(&mut self) -> Result<(), TransportError>;
    fn finish_cleanup(&mut self) -> Result<(), TransportError>;
}

fn open_native_cleanup(
    _notebook: &str,
    _storage: Option<&str>,
    _source: &str,
    _timeout: Duration,
) -> Result<Box<dyn CleanupTransport>, TransportError> {
    Err(TransportError::Provider(
        "native_sync_transport_unavailable",
    ))
}

const MAX_BYTES: usize = 16 * 1024 * 1024;
const UNCERTAIN: &[u8] = b"{\"error\": {\"code\": \"native_cleanup_unconfirmed\", \"message\": \"Cleanup could not be confirmed. The archive is retained.\"}}\n";

#[derive(PartialEq, Eq)]
struct Job {
    id: i64,
    segment: String,
    revision: i64,
    title: String,
    source: String,
    bytes: Vec<u8>,
    verified_bits: u64,
    attempts: i64,
    next_bits: u64,
    notebook: String,
    storage: Option<String>,
    binding: Vec<(String, String)>,
}

fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn eligible(tx: &Transaction<'_>) -> Result<Option<Job>, &'static str> {
    valid_archive(tx)?;
    let reference = Connection::open_in_memory().map_err(|_| QUERY_FAILURE)?;
    reference.execute_batch(BASE).map_err(|_| QUERY_FAILURE)?;
    reference
        .execute_batch(REVISIONS)
        .map_err(|_| QUERY_FAILURE)?;
    if schema(tx).map_err(|_| QUERY_FAILURE)? != schema(&reference).map_err(|_| QUERY_FAILURE)? {
        return Ok(None);
    }
    let notebook = archive_status::optional_setting(tx, "notebook_id").ok_or(QUERY_FAILURE)?;
    let storage = archive_status::optional_setting(tx, "storage_path").ok_or(QUERY_FAILURE)?;
    let instance =
        archive_status::optional_setting(tx, "archive_instance_id").ok_or(QUERY_FAILURE)?;
    let Some(notebook) =
        notebook.and_then(|n| n.as_str().filter(|n| identifier(n)).map(str::to_owned))
    else {
        return Ok(None);
    };
    if !instance
        .as_ref()
        .and_then(Value::as_str)
        .is_some_and(identifier)
    {
        return Ok(None);
    }
    let storage = match storage {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if Path::new(&s).is_absolute() && !s.contains('\0') => Some(s),
        _ => return Ok(None),
    };
    let binding = tx.prepare(
        "SELECT key,value FROM main.settings WHERE key IN
         ('notebook_id','archive_instance_id','notebook_identity','storage_path','docs_web_session') ORDER BY key",
    ).map_err(|_| QUERY_FAILURE)?.query_map([],|r| Ok((r.get(0)?,r.get(1)?)))
        .map_err(|_| QUERY_FAILURE)?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_| QUERY_FAILURE)?;
    let candidate = tx.query_row(
        "SELECT j.id,j.segment_id,j.revision,j.title,j.new_source_id,o.snapshot,o.sha256,r.verified_at,j.attempts,j.next_attempt
         FROM main.sync_jobs j JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
         JOIN main.source_map m ON m.segment_id=j.segment_id AND m.revision=j.revision AND m.source_id=j.new_source_id
         JOIN main.source_receipts r ON r.source_id=m.source_id AND r.segment_id=m.segment_id AND r.revision=m.revision
         JOIN main.outbound_revisions o ON o.segment_id=r.segment_id AND o.revision=r.revision AND o.sha256=r.sha256
             AND o.masking_policy=r.masking_policy
         WHERE j.stage='cleanup' AND j.attempts BETWEEN 0 AND 65535 AND j.next_attempt>=0
           AND (j.error IS NULL OR j.error IN ('timeout','auth_required','rate_limited','network_error',
               'not_ready','notebooklm_error','remote_missing','processing_failed'))
           AND j.failure_phase IS NULL AND j.old_source_ids='[]'
           AND j.id>0 AND j.revision>0 AND s.state IN ('open','sealed') AND s.content_hash<>''
           AND r.masking_policy=3 AND r.remote_state='ready' AND length(o.snapshot) BETWEEN 1 AND ?1
           AND (SELECT count(*) FROM main.sync_jobs)=1 AND (SELECT count(*) FROM main.segments)=1
           AND (SELECT count(*) FROM main.source_map)=1 AND (SELECT count(*) FROM main.source_receipts)=1
           AND NOT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id!=j.new_source_id)
           AND NOT EXISTS(SELECT 1 FROM main.messages msg JOIN main.conversations c ON c.id=msg.conversation_id
                WHERE (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:') OR NOT EXISTS(
                   SELECT 1 FROM main.segment_messages sm WHERE sm.segment_id=s.id AND sm.message_id=msg.id))
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
           AND NOT EXISTS(SELECT 1 FROM main.checkpoints c WHERE NOT EXISTS(
               SELECT 1 FROM main.messages msg WHERE c.key='message-version:'||msg.id))
           AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names'))",
        [MAX_BYTES],
        |r| Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,String>(3)?,
                r.get::<_,String>(4)?,r.get::<_,Vec<u8>>(5)?,r.get::<_,String>(6)?,r.get::<_,f64>(7)?,r.get::<_,i64>(8)?,r.get::<_,f64>(9)?)),
    ).optional().map_err(|_| QUERY_FAILURE)?;
    let Some((id, segment, revision, title, source, bytes, sha, verified, attempts, next)) =
        candidate
    else {
        return Ok(None);
    };
    if !verified.is_finite()
        || verified < 0.0
        || !next.is_finite()
        || next < 0.0
        || next > 253_402_300_799.0
        || !identifier(&source)
        || !segment.strip_prefix("SEG-").is_some_and(|id| {
            (1..=18).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
        })
        || sha.len() != 64
        || format!("{:x}", Sha256::digest(&bytes)) != sha
        || title != format!("{segment}-r{revision}-{}.md", &sha[..16])
    {
        return Ok(None);
    }
    Ok(Some(Job {
        id,
        segment,
        revision,
        title,
        source,
        bytes,
        verified_bits: verified.to_bits(),
        attempts,
        next_bits: next.to_bits(),
        notebook,
        storage,
        binding,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Evidence {
    Missing,
    Unready,
    Ready,
}

fn inventory(value: &Value, source: &str) -> Option<Evidence> {
    let rows = value.as_array()?;
    if rows.len() > 1024 {
        return None;
    }
    let mut seen = HashSet::new();
    let mut evidence = Evidence::Missing;
    for row in rows {
        let map = row.as_object()?;
        let id = map.get("id")?.as_str()?;
        if id.is_empty() || id.contains('\0') || !seen.insert(id) {
            return None;
        }
        if map
            .keys()
            .any(|k| !matches!(k.as_str(), "id" | "title" | "ready" | "drive_document_id"))
            || !matches!(map.get("title"), Some(Value::String(_) | Value::Null))
            || !matches!(map.get("ready"), Some(Value::Bool(_)))
            || map.get("drive_document_id").is_some_and(|d| !d.is_string())
        {
            return None;
        }
        if id == source {
            evidence = if map["ready"] == Value::Bool(true) {
                Evidence::Ready
            } else {
                Evidence::Unready
            };
        }
    }
    Some(evidence)
}

fn now() -> Option<f64> {
    Some(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64(),
    )
}

#[derive(Serialize)]
struct Block<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    segment_id: Option<&'a str>,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_attempt: Option<f64>,
}

#[derive(Serialize)]
struct Report<'a> {
    completed: u8,
    deferred: u8,
    blocked: Vec<Block<'a>>,
}

fn render(
    tx: &Transaction<'_>,
    completed: bool,
    deferred: bool,
    block: Option<Block<'_>>,
) -> Option<Vec<u8>> {
    let status = archive_status::cli_pretty(tx, false).ok()?;
    let indent = std::str::from_utf8(&status)
        .ok()?
        .trim_end()
        .replace('\n', "\n  ");
    let prefix = serde_json::to_string_pretty(&Report {
        completed: u8::from(completed),
        deferred: u8::from(deferred),
        blocked: block.into_iter().collect(),
    })
    .ok()?;
    Some(
        format!(
            "{},\n  \"status\": {indent}\n}}\n",
            prefix.strip_suffix("\n}")?
        )
        .into_bytes(),
    )
}

fn ephemeral_block(code: &str) -> Block<'_> {
    Block {
        segment_id: None,
        reason: code,
        attempts: None,
        next_attempt: None,
    }
}

pub(super) fn run(path: &Path) -> Option<ExitCode> {
    run_bound(path, None)
}

pub(super) fn run_bound(path: &Path, packet: Option<&Packet>) -> Option<ExitCode> {
    let uid = rustix::process::geteuid().as_raw();
    let meta = path.symlink_metadata().ok()?;
    if uid == 0 || !private(&meta, uid) {
        return None;
    }
    let parent_path = path.parent()?;
    let parent = directory(parent_path, uid)?;
    let leaf = path.file_name()?;
    let identity = (meta.dev(), meta.ino());
    if packet.is_some_and(|p| p.path() != path || p.identity() != identity) {
        return Some(output(FAILURE, ExitCode::FAILURE));
    }
    if let Some(exit) = replacement::run(path, packet, &parent, parent_path, leaf, identity, uid) {
        return Some(exit);
    }
    // A cleanup may already have committed its SQLite approval without ever
    // writing a work file. Decline only genuine missing directories, before
    // opening SQLite, acquiring a lease, or contacting the provider. Remember
    // a present unsafe path and refuse it only for a qualified mapped job.
    let workspace_leaf = suffix(leaf, ".files");
    let workspace_path = path.with_file_name(&workspace_leaf);
    let work_path = workspace_path.join("sync");
    let paths = (|| {
        match rx::statat(&parent, &workspace_leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) if same_directory(&parent, parent_path) => return Ok(None),
            Ok(_) => (),
            Err(error) => return Err(error),
        }
        let workspace = directory(&workspace_path, uid).ok_or(Errno::PERM)?;
        match rx::statat(&workspace, "sync", AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT)
                if same_directory(&parent, parent_path)
                    && same_directory(&workspace, &workspace_path) =>
            {
                return Ok(None);
            }
            Ok(_) => (),
            Err(error) => return Err(error),
        }
        let work = directory(&work_path, uid).ok_or(Errno::PERM)?;
        if !work.metadata().is_ok_and(|m| m.mode() & 0o7777 == 0o700) {
            return Err(Errno::PERM);
        }
        Ok(Some((workspace, work)))
    })();
    if matches!(paths, Ok(None)) {
        return None;
    }
    let initial_companions = companions(&parent, leaf, uid)?;
    let job = match live_show::inspect_cli_owner_at(path, identity, eligible) {
        Some(Ok(Some(job))) => job,
        _ => return None,
    };
    let failed = || Some(output(FAILURE, ExitCode::FAILURE));
    let uncertain = || Some(output(UNCERTAIN, ExitCode::FAILURE));
    let Ok(Some((workspace, work))) = paths else {
        return failed();
    };
    let lock_leaf = suffix(leaf, ".sync.lock");
    let Some(lock) = open_lock(&parent, &lock_leaf, uid) else {
        return failed();
    };
    let base_owner = || {
        same_directory(&parent, parent_path)
            && named_private(&parent, leaf, uid).ok() == Some(Some(identity))
            && lock_named(&parent, &lock_leaf, &lock, uid)
    };
    if !base_owner() {
        return failed();
    }
    let mut db = match Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ) {
        Ok(db) => db,
        Err(_) => return failed(),
    };
    if db.busy_timeout(Duration::from_millis(250)).is_err()
        || db
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .is_err()
        || db
            .execute_batch(
                "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
            )
            .is_err()
    {
        return failed();
    }
    let local_deadline = Instant::now() + Duration::from_secs(145);
    db.progress_handler(1000, Some(move || Instant::now() >= local_deadline));
    let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) else {
        return failed();
    };
    let Some(Some(sidecars)) = companions(&parent, leaf, uid) else {
        return failed();
    };
    let owner = || {
        base_owner()
            && same_directory(&workspace, &workspace_path)
            && same_directory(&work, &work_path)
            && companions(&parent, leaf, uid) == Some(Some(sidecars))
    };
    if initial_companions.is_some_and(|old| old != sidecars)
        || !owner()
        || packet.is_some_and(|p| !p.matches_tx(&tx))
        || eligible(&tx).ok().flatten().as_ref() != Some(&job)
        || tx
            .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .ok()
            .as_deref()
            != Some("wal")
    {
        return failed();
    }
    let Some(generation) = version(&tx) else {
        return failed();
    };
    let Ok(file) = work_file(&work, &job.title, &job.bytes, uid) else {
        return failed();
    };
    if tx.rollback().is_err() || !owner() || version(&db) != Some(generation) {
        return failed();
    }

    let mut session = match open_native_cleanup(
        &job.notebook,
        job.storage.as_deref(),
        &job.source,
        Duration::from_secs(140),
    ) {
        Ok(value) => value,
        Err(_) => {
            return Some(output(
                super::first_dispatch::NATIVE_UNAVAILABLE,
                ExitCode::FAILURE,
            ));
        }
    };
    let first = session.cleanup_inventory(2).and_then(|data| {
        let observed = inventory(&data, &job.source).ok_or(TransportError::Uncertain)?;
        Ok((data, observed))
    });
    let Some(time) = now() else {
        return uncertain();
    };
    let deferred = dispatch(
        Stage::Cleanup,
        time,
        f64::from_bits(job.next_bits),
        true,
        false,
        false,
    )
    .ok()
        == Some(Dispatch::Deferred);
    if matches!(&first, Ok((_, Evidence::Missing))) || (first.is_ok() && deferred) {
        if session.finish_cleanup().is_err() {
            return uncertain();
        }
    }
    let finish = |tx: Transaction<'_>, complete: bool, defer: bool, block, preflight: &str| {
        tx.execute("INSERT INTO main.settings(key,value) VALUES('sync_preflight_errors',?1)
              ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE settings.value IS NOT excluded.value",
              [preflight]).ok()?;
        let report = render(&tx, complete, defer, block)?;
        if !owner() || version(&tx) != Some(generation) || tx.commit().is_err() || !owner() {
            return None;
        }
        Some(report)
    };
    let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) else {
        return uncertain();
    };
    if !owner() || version(&tx) != Some(generation) || packet.is_some_and(|p| !p.matches_tx(&tx)) {
        return uncertain();
    }
    let (data, observed) = match first {
        // A transport error is unknown, never an absence observation.
        Err(error) => {
            let code = error.code();
            let setting = serde_json::json!([{"reason":code}]).to_string();
            let Some(result) = finish(tx, false, false, Some(ephemeral_block(code)), &setting)
            else {
                return uncertain();
            };
            return if version(&db) == Some(generation) {
                Some(output(&result, ExitCode::FAILURE))
            } else {
                uncertain()
            };
        }
        Ok(value) => value,
    };
    if observe_inventory(&tx, &data, time).is_err() {
        return uncertain();
    }
    if observed == Evidence::Missing || deferred {
        let Some(result) = finish(tx, false, observed != Evidence::Missing, None, "[]") else {
            return uncertain();
        };
        return if version(&db) == Some(generation) {
            Some(output(&result, ExitCode::FAILURE))
        } else {
            uncertain()
        };
    }
    if !owner()
        || version(&tx) != Some(generation)
        || tx.commit().is_err()
        || !owner()
        || version(&db) != Some(generation)
    {
        return uncertain();
    }

    // A successful first observation may update the receipt; it cannot
    // substitute for the fresh cleanup list on the same authenticated context.
    let second = session.cleanup_inventory(3).and_then(|data| {
        let observed = inventory(&data, &job.source).ok_or(TransportError::Uncertain)?;
        Ok((data, observed))
    });
    if !owner() || version(&db) != Some(generation) {
        return uncertain();
    }
    let mut failure = match &second {
        Err(error) => Some(error.code()),
        Ok((_, Evidence::Missing)) => Some("remote_missing"),
        _ => None,
    };
    let mut rechecked = false;
    let mut failed_wait = false;
    if matches!(&second, Ok((_, Evidence::Unready))) {
        match session.cleanup_wait() {
            Ok(()) => rechecked = true,
            // Record the second read as unready so an earlier ready receipt
            // cannot authorize retrieval; this cleanup-only owner may not
            // detach or enqueue a replacement after a failed processing wait.
            Err(TransportError::Provider("processing_failed")) => {
                failure = Some("processing_failed");
                failed_wait = true;
            }
            Err(error) => failure = Some(error.code()),
        }
    }
    if (second.is_ok() && !matches!(&second, Ok((_, Evidence::Unready)))) || rechecked {
        if session.finish_cleanup().is_err() {
            return uncertain();
        }
    }
    if !owner() || version(&db) != Some(generation) {
        return uncertain();
    }
    let Some(time) = now() else {
        return uncertain();
    };
    let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) else {
        return uncertain();
    };
    if !owner() || version(&tx) != Some(generation) || packet.is_some_and(|p| !p.matches_tx(&tx)) {
        return uncertain();
    }

    if let Some(code) = failure {
        if let Ok((data, observed)) = &second {
            // A definite missing source uses the existing omission journal;
            // a failed wait retains the map but removes its ready authority.
            if (*observed == Evidence::Missing || failed_wait)
                && observe_inventory(&tx, data, time).is_err()
            {
                return uncertain();
            }
        }
        let Ok(next) = retry(time, job.attempts) else {
            return uncertain();
        };
        if tx
            .execute(
                "UPDATE main.sync_jobs SET attempts=?1,next_attempt=?2,error=?3
            WHERE id=?4 AND new_source_id=?5 AND stage IN ('cleanup','missing')",
                params![next.attempts, next.next_attempt, code, job.id, job.source],
            )
            .ok()
            != Some(1)
        {
            return uncertain();
        }
        let block = Block {
            segment_id: Some(&job.segment),
            reason: code,
            attempts: Some(next.attempts),
            next_attempt: Some(next.next_attempt),
        };
        let Some(result) = finish(tx, false, false, Some(block), "[]") else {
            return uncertain();
        };
        return if version(&db) == Some(generation) {
            eprintln!(
                "Sync {}: {}; retry at {:.0} (attempt {})",
                job.segment, code, next.next_attempt, next.attempts
            );
            Some(output(&result, ExitCode::FAILURE))
        } else {
            uncertain()
        };
    }

    if work_file(&work, &job.title, &job.bytes, uid).ok() != Some(file) || !owner() {
        return uncertain();
    }
    if tx.execute(
         "UPDATE main.source_receipts SET remote_state='ready',verified_at=?1
          WHERE source_id=?2 AND segment_id=?3 AND revision=?4 AND remote_state!='ready'",
        params![time,job.source,job.segment,job.revision],
    ).is_err() || tx.execute(
         "UPDATE main.sync_jobs SET stage='done',error=NULL,failure_phase=NULL,next_attempt=0
          WHERE id=?1 AND stage='cleanup' AND new_source_id=?2
            AND EXISTS(SELECT 1 FROM main.source_map m JOIN main.source_receipts r
                USING(source_id,segment_id,revision)
                WHERE m.source_id=?2 AND m.segment_id=?3 AND m.revision=?4
                      AND r.remote_state='ready' AND r.masking_policy=3)",
        params![job.id,job.source,job.segment,job.revision],
    ).ok()!=Some(1) { return uncertain(); }
    let Some(result) = finish(tx, true, false, None, "[]") else {
        return uncertain();
    };
    if !owner() || version(&db) != Some(generation) {
        return uncertain();
    }
    if let Some(id) = file {
        if work_file(&work, &job.title, &job.bytes, uid).ok() != Some(Some(id))
            || rx::unlinkat(&work, job.title.as_str(), AtFlags::empty()).is_err()
            || work.sync_all().is_err()
            || !owner()
            || version(&db) != Some(generation)
        {
            return uncertain();
        }
    }
    if packet.is_some() {
        // In the private prompt worker, only confirmed completed=1 emits
        // this result. It conveys no upload bytes or progress counters.
        Some(ExitCode::from(CLEANUP_COMPLETED_EXIT))
    } else {
        Some(output(&result, ExitCode::SUCCESS))
    }
}
