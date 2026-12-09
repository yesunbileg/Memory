//! Finish an already-linked first replacement only when the old source
//! is independently absent. No provider mutation is available here.
use super::{
    BASE, Connection, DbConfig, ExitCode, FAILURE, OpenFlags, OptionalExtension, Packet, Path,
    QUERY_FAILURE, REVISIONS, Transaction, TransactionBehavior, UNCERTAIN, Value, archive_status,
    companions, live_show, lock_named, named_private, open_lock, open_native_cleanup, output,
    params, render, same_directory, schema, suffix, valid_archive, version,
};
use memory_rust_catalog::{
    first_publication_baseline::replacement_snapshot, local_archive_build::original_digest,
    prompt_sync_binding::CLEANUP_COMPLETED_EXIT,
};
use std::{collections::HashSet, ffi::OsStr, fs::File, time::Duration};

const MAX_SNAPSHOT: usize = 2 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
struct Bound {
    segment: String,
    new_job: i64,
    new_id: String,
    old_id: String,
    new_title: String,
    old_title: String,
    new_sha: String,
    old_sha: String,
    original: String,
    created: String,
    new_verified: u64,
    old_verified: u64,
    older_registered: bool,
    prior: String,
    notebook: String,
    storage: String,
    settings: Vec<(String, String)>,
}

fn id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn eligible(tx: &Transaction<'_>) -> Result<Option<Bound>, &'static str> {
    valid_archive(tx)?;
    let reference = Connection::open_in_memory().map_err(|_| QUERY_FAILURE)?;
    reference.execute_batch(BASE).map_err(|_| QUERY_FAILURE)?;
    reference
        .execute_batch(REVISIONS)
        .map_err(|_| QUERY_FAILURE)?;
    if schema(tx).map_err(|_| QUERY_FAILURE)? != schema(&reference).map_err(|_| QUERY_FAILURE)? {
        return Ok(None);
    }
    let option = |key| archive_status::optional_setting(tx, key).ok_or(QUERY_FAILURE);
    let Some(notebook) =
        option("notebook_id")?.and_then(|v| v.as_str().filter(|s| id(s)).map(str::to_owned))
    else {
        return Ok(None);
    };
    let Some(storage) = option("storage_path")?.and_then(|v| {
        v.as_str()
            .filter(|s| Path::new(s).is_absolute() && s.len() <= 4096 && !s.contains('\0'))
            .map(str::to_owned)
    }) else {
        return Ok(None);
    };
    if !option("archive_instance_id")?
        .as_ref()
        .and_then(Value::as_str)
        .is_some_and(|s| {
            s.len() == 32
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        })
    {
        return Ok(None);
    }
    let settings = tx
        .prepare(
            "SELECT key,value FROM main.settings WHERE key IN
         ('notebook_id','archive_instance_id','notebook_identity','notebook_login_profile',
          'storage_path','receipt_key','sync_preflight_errors','tui_auto_sync')
         ORDER BY key COLLATE BINARY",
        )
        .map_err(|_| QUERY_FAILURE)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|_| QUERY_FAILURE)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| QUERY_FAILURE)?;
    let found = tx.query_row(
        "SELECT s.id,j.id,j.new_source_id,h.new_source_id,j.title,h.title,n.sha256,o.sha256,
                s.content_hash,s.created_at,r.verified_at,p.verified_at,
                EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=h.new_source_id),
                j.prior_source_ids,n.snapshot,o.snapshot,j.old_source_ids
           FROM main.segments s JOIN main.sync_jobs j ON j.segment_id=s.id AND j.revision=2
           JOIN main.sync_jobs h ON h.segment_id=s.id AND h.revision=1
           JOIN main.source_map m ON m.segment_id=s.id AND m.revision=2 AND m.source_id=j.new_source_id
           JOIN main.source_receipts r ON r.segment_id=s.id AND r.revision=2 AND r.source_id=j.new_source_id
           JOIN main.source_receipts p ON p.segment_id=s.id AND p.revision=1 AND p.source_id=h.new_source_id
           JOIN main.outbound_revisions n ON n.segment_id=s.id AND n.revision=2 AND n.sha256=r.sha256
                   AND n.masking_policy=r.masking_policy
           JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=1 AND o.sha256=p.sha256
                   AND o.masking_policy=p.masking_policy
          WHERE s.revision=2 AND s.state IN ('open','sealed')
            AND j.stage='cleanup' AND j.error IS NULL AND j.failure_phase IS NULL
            AND j.attempts=0 AND j.next_attempt=0 AND j.id>h.id AND h.id>0
            AND h.stage='done' AND h.error IS NULL AND h.failure_phase IS NULL
            AND h.old_source_ids='[]' AND h.attempts BETWEEN 0 AND 65535 AND h.next_attempt=0
            AND r.remote_state='ready' AND p.remote_state='ready'
            AND r.masking_policy=3 AND p.masking_policy=3
            AND typeof(n.snapshot)='blob' AND length(n.snapshot) BETWEEN 1 AND ?1
            AND typeof(o.snapshot)='blob' AND length(o.snapshot) BETWEEN 1 AND ?1
            AND (SELECT count(*) FROM main.segments)=1 AND (SELECT count(*) FROM main.sync_jobs)=2
            AND (SELECT count(*) FROM main.source_map)=1 AND (SELECT count(*) FROM main.source_receipts)=2
            AND (SELECT count(*) FROM main.outbound_revisions)=2
            AND EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=j.new_source_id)
            AND NOT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id NOT IN (j.new_source_id,h.new_source_id))
            AND NOT EXISTS(SELECT 1 FROM main.checkpoints c WHERE NOT EXISTS(
                SELECT 1 FROM main.messages msg WHERE c.key='message-version:'||msg.id))
            AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names')
                OR (key='sync_preflight_errors' AND value!='[]')
                OR (key='tui_auto_sync' AND value NOT IN ('null','false')))
            AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
            AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
            AND NOT EXISTS(SELECT 1 FROM main.messages msg LEFT JOIN main.conversations c ON c.id=msg.conversation_id
                WHERE c.id IS NULL OR (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                OR NOT EXISTS(SELECT 1 FROM main.segment_messages sm JOIN main.segment_metadata f
                   ON f.segment_id=sm.segment_id AND f.conversation_id=c.id
                   WHERE sm.segment_id=s.id AND sm.message_id=msg.id))",
        [MAX_SNAPSHOT], |r| Ok((
            Bound{segment:r.get(0)?,new_job:r.get(1)?,new_id:r.get(2)?,old_id:r.get(3)?,
                new_title:r.get(4)?,old_title:r.get(5)?,new_sha:r.get(6)?,old_sha:r.get(7)?,
                original:r.get(8)?,created:r.get(9)?,new_verified:r.get::<_,f64>(10)?.to_bits(),
                old_verified:r.get::<_,f64>(11)?.to_bits(),older_registered:r.get(12)?,prior:r.get(13)?,
                notebook,storage,settings},
            r.get::<_,Vec<u8>>(14)?,r.get::<_,Vec<u8>>(15)?,r.get::<_,String>(16)?
        )),
    ).optional().map_err(|_| QUERY_FAILURE)?;
    let Some((b, new, old, old_sources)) = found else {
        return Ok(None);
    };
    let prior: Vec<String> = match serde_json::from_str(&b.prior) {
        Ok(prior) => prior,
        Err(_) => return Ok(None),
    };
    if !id(&b.new_id)
        || !id(&b.old_id)
        || b.new_id == b.old_id
        || !b
            .segment
            .strip_prefix("SEG-")
            .is_some_and(|s| (3..=18).contains(&s.len()) && s.bytes().all(|d| d.is_ascii_digit()))
        || [b.new_verified, b.old_verified]
            .into_iter()
            .map(f64::from_bits)
            .any(|v| !v.is_finite() || v < 0.0)
        || serde_json::to_string(&[&b.old_id]).ok().as_deref() != Some(old_sources.as_str())
        || prior.len() >= 49
        || prior.iter().collect::<HashSet<_>>().len() != prior.len()
        || prior.iter().any(|s| !id(s) || *s == b.new_id)
        || !prior.contains(&b.old_id)
        || original_digest(tx, &b.segment, &b.created).as_deref() != Some(b.original.as_str())
        || !replacement_snapshot(tx, &b.segment, 2, &b.new_title, &b.new_sha, &new)
        || !replacement_snapshot(tx, &b.segment, 1, &b.old_title, &b.old_sha, &old)
    {
        return Ok(None);
    }
    Ok(Some(b))
}

#[derive(PartialEq, Eq)]
enum Inventory {
    Absent,
    Present,
}

fn observe(data: &Value, b: &Bound) -> Option<Inventory> {
    let rows = data.as_array()?;
    if rows.len() > 50 {
        return None;
    }
    let (mut old, mut new, mut seen) = (false, false, HashSet::new());
    for row in rows {
        let row = row.as_object()?;
        let source = row.get("id")?.as_str()?;
        if !id(source)
            || !seen.insert(source)
            || row
                .keys()
                .any(|k| !matches!(k.as_str(), "id" | "title" | "ready" | "drive_document_id"))
            || !matches!(row.get("title"), Some(Value::String(_) | Value::Null))
            || row.get("ready").and_then(Value::as_bool).is_none()
            || row.get("drive_document_id").is_some_and(|v| !v.is_string())
        {
            return None;
        }
        if source == b.old_id {
            if row["ready"] != Value::Bool(true)
                || row["title"].as_str() != Some(&b.old_title)
                || row.contains_key("drive_document_id")
            {
                return None;
            }
            old = true;
        }
        if source == b.new_id {
            new = row["ready"] == Value::Bool(true)
                && row["title"].as_str() == Some(&b.new_title)
                && !row.contains_key("drive_document_id");
        }
    }
    if !new {
        return None;
    }
    Some(if old {
        Inventory::Present
    } else {
        Inventory::Absent
    })
}

pub(super) fn run(
    path: &Path,
    packet: Option<&Packet>,
    parent: &File,
    parent_path: &Path,
    leaf: &OsStr,
    identity: (u64, u64),
    uid: u32,
) -> Option<ExitCode> {
    let job = match live_show::inspect_cli_owner_at(path, identity, eligible) {
        Some(Ok(Some(job))) => job,
        _ => return None,
    };
    enum Outcome {
        Finished(ExitCode),
        PreEffectRefusal,
    }
    let attempt = || -> Option<Outcome> {
        let lock_leaf = suffix(leaf, ".sync.lock");
        let lock = open_lock(parent, &lock_leaf, uid)?;
        let sidecar_before = companions(parent, leaf, uid)?;
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .ok()?;
        db.busy_timeout(Duration::from_millis(250)).ok()?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .ok()?;
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
        )
        .ok()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .ok()?;
        let fences = companions(parent, leaf, uid)??;
        let owner = || {
            same_directory(parent, parent_path)
                && named_private(parent, leaf, uid).ok() == Some(Some(identity))
                && lock_named(parent, &lock_leaf, &lock, uid)
                && companions(parent, leaf, uid) == Some(Some(fences))
        };
        if sidecar_before.is_some_and(|old| old != fences)
            || !owner()
            || packet.is_some_and(|p| !p.matches_tx(&tx))
            || eligible(&tx).ok().flatten().as_ref() != Some(&job)
            || tx
                .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                .ok()
                .as_deref()
                != Some("wal")
        {
            return None;
        }
        let generation = version(&tx)?;
        tx.rollback().ok()?;
        if !owner() || version(&db) != Some(generation) {
            return None;
        }
        let mut sdk = match open_native_cleanup(
            &job.notebook,
            Some(&job.storage),
            &job.new_id,
            Duration::from_secs(75),
        ) {
            Ok(session) => session,
            Err(_) => {
                return Some(Outcome::Finished(output(
                    super::super::first_dispatch::NATIVE_UNAVAILABLE,
                    ExitCode::FAILURE,
                )));
            }
        };
        let first = observe(&sdk.cleanup_inventory(2).ok()?, &job)?;
        if !owner() || version(&db) != Some(generation) {
            return None;
        }
        let second = observe(&sdk.cleanup_inventory(3).ok()?, &job)?;
        sdk.finish_cleanup().ok()?;
        if !owner() || version(&db) != Some(generation) {
            return None;
        }
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .ok()?;
        if !owner()
            || version(&tx) != Some(generation)
            || eligible(&tx).ok().flatten().as_ref() != Some(&job)
            || packet.is_some_and(|p| !p.matches_tx(&tx))
        {
            return None;
        }
        if first != second {
            return None; // Mixed presence/absence never grants completion.
        }
        if first == Inventory::Present {
            // Both complete strict reads, same SDK, exact old and new ready.
            // The child is closed and no local or provider mutation occurred.
            tx.rollback().ok()?;
            return (owner() && version(&db) == Some(generation))
                .then_some(Outcome::PreEffectRefusal);
        }
        if tx
            .execute(
                "UPDATE main.sync_jobs SET stage='done'
            WHERE id=?1 AND new_source_id=?2 AND stage='cleanup' AND prior_source_ids=?3",
                params![job.new_job, job.new_id, job.prior],
            )
            .ok()
            != Some(1)
        {
            return None;
        }
        let result = render(&tx, true, false, None)?;
        if !owner() || version(&tx) != Some(generation) || tx.commit().is_err() {
            return None;
        }
        if !owner() || version(&db) != Some(generation) {
            return None;
        }
        Some(Outcome::Finished(if packet.is_some() {
            ExitCode::from(CLEANUP_COMPLETED_EXIT)
        } else {
            output(&result, ExitCode::SUCCESS)
        }))
    };
    match attempt() {
        Some(Outcome::Finished(exit)) => Some(exit),
        Some(Outcome::PreEffectRefusal) => Some(output(
            super::super::first_dispatch::NATIVE_UNAVAILABLE,
            ExitCode::FAILURE,
        )),
        None => Some(output(
            if packet.is_some() { FAILURE } else { UNCERTAIN },
            ExitCode::FAILURE,
        )),
    }
}
