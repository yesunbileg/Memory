// Persist an already observed Markdown failure; never contact a provider.
// Caller must retain its sync lock, refresh the row after any provider cleanup,
// and treat conflict or missing receipt as a hold, not a new send or replay.
use std::{io::Write, path::PathBuf, time::Duration};

use memory_rust_catalog::sync_queue::{Retry, retry};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::append_fresh_wire::{open_gate, pipe_votes};
use super::finish_cleanup_wire::{
    open_scoped_owner, owner_transaction, read_request, scoped_owner_transaction,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    id: i64,
    segment: String,
    revision: i64,
    title: String,
    stage: String,
    attempts: i64,
    deadline_bits: u64,
    error: Option<String>,
    failure_phase: Option<String>,
    source: Option<String>,
    prior_sources: Option<String>,
    old_sources: String,
    failed_at_bits: u64,
    kind: String,
}

// Version 1 remains a bounded legacy rehearsal; its code-only disposition
// cannot be promoted as Python exception-type parity. Version 2 explicitly
// attests caller control flow after cleanup, never a raw exception message.
// The nested witness uses the exact version 1 CAS fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedRequest {
    version: u8,
    witness: Request,
    exception_class: ExceptionClass,
    original_attempts: i64,
    expected_action: String,
    #[serde(default)]
    binding: Option<[Option<String>; 5]>,
    #[serde(default)]
    snapshot_sha: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExceptionClass {
    Ordinary,
    SourceQuota,
    DocsManualReview,
    DocsOther,
    Cancelled,
    SnapshotChanged,
    OutboundConflict,
    SpareSlot,
    DispatchDeferred,
    Unknown,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Packet {
    Legacy(Request),
    Observed(ObservedRequest),
}

fn retry_plan(r: &Request, action: &'static str) -> Option<(Retry, &'static str)> {
    let deadline = f64::from_bits(r.deadline_bits);
    if r.version != 1
        || r.id < 1
        || r.revision < 1
        || r.segment.is_empty()
        || r.title.is_empty()
        || !deadline.is_finite()
        || deadline < 0.0
        || !matches!(
            r.stage.as_str(),
            "pending"
                | "blocked"
                | "uploading"
                | "uncertain"
                | "registered"
                | "processing"
                | "ready"
                | "cleanup"
        )
    {
        return None;
    }
    Some((
        retry(f64::from_bits(r.failed_at_bits), r.attempts).ok()?,
        action,
    ))
}

// Allowlisted diagnostics, not raw exception messages. All Docs diagnostics
// and outbound conflicts stay outside this ordinary Markdown retry wire.
fn admitted(kind: &str) -> bool {
    matches!(
        kind,
        "auth_required"
            | "SourceQuota"
            | "rate_limited"
            | "processing_failed"
            | "not_ready"
            | "timeout"
            | "network_error"
            | "upload_registration_unavailable"
            | "upload_registration_failed"
            | "notebooklm_error"
            | "failed_source_cleanup"
            | "SensitiveData"
            | "SnapshotError"
            | "UploadUncertain"
            | "remote_missing"
            | "ConnectionError"
            | "TimeoutError"
            | "CapacityError"
            | "operation_failed"
    )
}

fn plan(r: &Request) -> Option<(Retry, &'static str)> {
    if !admitted(&r.kind) {
        return None;
    }
    let action = match r.kind.as_str() {
        "auth_required" | "SourceQuota" => "retry_stop",
        _ => "retry_continue",
    };
    retry_plan(r, action)
}

fn prior_excludes_registered_source(r: &Request) -> bool {
    matches!(
        r.prior_sources.as_deref().and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok()),
        Some(ids) if !ids.iter().any(|id| Some(id) == r.source.as_ref())
    )
}

fn bounded_prior_inventory(r: &Request) -> bool {
    let Some(ids) = r
        .prior_sources
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
    else {
        return false;
    };
    let mut seen = std::collections::HashSet::new();
    ids.len() <= 50 && ids.iter().all(|id| !id.is_empty() && seen.insert(id))
}

fn plan_observed(r: &ObservedRequest) -> Option<(Retry, &'static str)> {
    if !matches!(
        (r.version, r.binding.as_ref()),
        (2, None) | (3..=8, Some(_))
    ) || r.original_attempts != r.witness.attempts
        || !admitted(&r.witness.kind)
        || matches!(r.version, 6..=8) != r.snapshot_sha.is_some()
        || r.snapshot_sha.as_ref().is_some_and(|sha| {
            sha.len() != 64
                || !sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        })
    {
        return None;
    }
    if let Some(binding) = &r.binding {
        if binding[0].as_ref().is_none_or(String::is_empty)
            || binding[1].as_ref().is_none_or(String::is_empty)
            || binding[4].is_some()
            || (r.version < 6 && r.witness.source.as_ref().is_none_or(String::is_empty))
            || !matches!(&r.exception_class, ExceptionClass::Ordinary)
            || !matches!(
                r.witness.kind.as_str(),
                "timeout"
                    | "not_ready"
                    | "remote_missing"
                    | "UploadUncertain"
                    | "TimeoutError"
                    | "network_error"
                    | "ConnectionError"
                    | "rate_limited"
                    | "auth_required"
            )
            || !matches!(serde_json::from_str::<Vec<String>>(&r.witness.old_sources), Ok(ids) if ids.is_empty())
        {
            return None;
        }
    }
    match r.version {
        3 if r.witness.stage != "cleanup"
            || r.witness.failure_phase.is_some()
            || matches!(
                r.witness.kind.as_str(),
                "not_ready" | "remote_missing" | "UploadUncertain"
            ) =>
        {
            return None;
        }
        4 if r.witness.stage != "processing"
            || r.witness.failure_phase.as_deref() != Some("readiness")
            || matches!(
                r.witness.kind.as_str(),
                "TimeoutError" | "ConnectionError" | "remote_missing" | "UploadUncertain"
            )
            || !prior_excludes_registered_source(&r.witness) =>
        {
            return None;
        }
        5 if r.witness.stage != "ready"
            || r.witness.failure_phase.is_some()
            || r.witness.kind != "remote_missing"
            || !prior_excludes_registered_source(&r.witness) =>
        {
            return None;
        }
        6 | 8
            if r.witness.stage != "uncertain"
                || r.witness.source.is_some()
                || r.witness.failure_phase.is_some()
                || r.witness.kind != "UploadUncertain"
                || !bounded_prior_inventory(&r.witness) =>
        {
            return None;
        }
        7 if !matches!(r.witness.stage.as_str(), "pending" | "blocked")
            || r.witness.source.is_some()
            || r.witness.prior_sources.is_some()
            || r.witness.failure_phase.is_some()
            || r.witness.old_sources != "[]"
            || !matches!(
                r.witness.kind.as_str(),
                "timeout"
                    | "TimeoutError"
                    | "network_error"
                    | "ConnectionError"
                    | "rate_limited"
                    | "auth_required"
            ) =>
        {
            return None;
        }
        _ => {}
    }
    // Python checks the actual exception class for SourceQuota, not the
    // normalized diagnostic. Auth is code-based after cleanup. The caller
    // must attest both its observed class/control flow and expected action;
    // this process cannot independently inspect a Python exception.
    let action = match r.exception_class {
        ExceptionClass::SourceQuota => "retry_stop",
        ExceptionClass::Ordinary if r.witness.kind == "auth_required" => "retry_stop",
        ExceptionClass::Ordinary => "retry_continue",
        _ => return None,
    };
    if r.expected_action != action {
        return None;
    }
    retry_plan(&r.witness, action)
}

fn apply(tx: &Transaction<'_>, r: &Request, next: Retry) -> Option<bool> {
    let has_docs: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                           WHERE type='table' AND name='google_docs_parts')",
            [],
            |row| row.get(0),
        )
        .ok()?;
    if has_docs
        && tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.google_docs_parts WHERE segment_id=?)",
                [&r.segment],
                |row| row.get::<_, bool>(0),
            )
            .ok()?
    {
        return Some(false);
    }
    let changed = tx
        .execute(
            "UPDATE main.sync_jobs AS j SET attempts=?13,next_attempt=?14,error=?15
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
               AND j.stage=?5 AND j.attempts=?6 AND j.next_attempt=?7
               AND j.error IS ?8 AND j.failure_phase IS ?9
               AND j.new_source_id IS ?10 AND j.prior_source_ids IS ?11
               AND j.old_source_ids=?12
               AND NOT EXISTS (SELECT 1 FROM main.settings
                               WHERE key IN ('docs_web_session','cold_archive_plan'))
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                               WHERE h.segment_id=j.segment_id AND h.stage='missing')",
            params![
                r.id,
                r.segment,
                r.revision,
                r.title,
                r.stage,
                r.attempts,
                f64::from_bits(r.deadline_bits),
                r.error,
                r.failure_phase,
                r.source,
                r.prior_sources,
                r.old_sources,
                next.attempts,
                next.next_attempt,
                r.kind
            ],
        )
        .ok()?;
    Some(changed == 1)
}

fn registered_readiness(tx: &Transaction<'_>, r: &Request) -> Option<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?3)
         AND EXISTS(SELECT 1 FROM main.segments s JOIN main.outbound_revisions o
           ON o.segment_id=s.id AND o.revision=s.revision
           WHERE s.id=?1 AND s.revision=?2 AND s.state IN ('open','sealed') AND o.masking_policy=3)
         AND NOT EXISTS(SELECT 1 FROM main.source_map WHERE source_id=?3 OR segment_id=?1)
         AND NOT EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=?3)
         AND NOT EXISTS(SELECT 1 FROM main.sync_jobs WHERE new_source_id=?3 AND id!=?4)
         AND NOT EXISTS(SELECT 1 FROM main.checkpoints
            WHERE key IN ('markdown-attempt-binding:'||?4, 'source-adoption:'||?3,
                          'docs-link-ownership:'||?3))",
        params![r.segment, r.revision, r.source, r.id],
        |row| row.get(0),
    )
    .ok()
}

pub(super) fn run(fd: &str, mut out: impl Write) -> Option<()> {
    let packet: Packet = read_request(fd, "/memfd:memory-failure-journal (deleted)")?;
    let (r, (next, action), version, binding) = match &packet {
        Packet::Legacy(r) => (r, plan(r)?, 1, None),
        Packet::Observed(r) => (&r.witness, plan_observed(r)?, r.version, r.binding.as_ref()),
    };
    if matches!(version, 7 | 8) {
        return None; // Requires the causally fenced two-vote writer below.
    }
    let status = owner_transaction(&r.archive, r.device, r.inode, |tx| {
        apply_packet(tx, &packet, r, next, version, binding)
    })?;
    let reply = if status == "committed" {
        json!({
            "version": version, "status": status, "action": action,
            "attempts": next.attempts, "next_bits": next.next_attempt.to_bits()
        })
    } else {
        json!({"version": version, "status": status})
    };
    writeln!(out, "{reply}").ok()?;
    out.flush().ok()
}

fn apply_packet(
    tx: &Transaction<'_>,
    packet: &Packet,
    r: &Request,
    next: Retry,
    version: u8,
    binding: Option<&[Option<String>; 5]>,
) -> Option<bool> {
    if let Some(binding) = binding {
        for (key, expected) in [
            "notebook_id",
            "archive_instance_id",
            "notebook_identity",
            "storage_path",
            "docs_web_session",
        ]
        .into_iter()
        .zip(binding)
        {
            let actual: Option<String> = tx
                .query_row(
                    "SELECT value FROM main.settings WHERE key=?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()
                .ok()?;
            if &actual != expected {
                return Some(false);
            }
        }
        let matching: bool = if matches!(version, 6..=8) {
            let Packet::Observed(observed) = packet else {
                return None;
            };
            let digest = observed.snapshot_sha.as_ref()?;
            let raw: Option<Vec<u8>> = tx.query_row(
                "SELECT o.snapshot FROM main.segments s JOIN main.outbound_revisions o
                     ON o.segment_id=s.id AND o.revision=s.revision
                 WHERE s.id=?1 AND s.revision=?2 AND s.state IN ('open','sealed')
                     AND o.masking_policy=3 AND o.sha256=?5
                     AND printf('%s-r%d-%s.md',s.id,s.revision,substr(o.sha256,1,16))=?4
                     AND NOT EXISTS(SELECT 1 FROM main.source_map WHERE segment_id=?1)
                     AND NOT EXISTS(SELECT 1 FROM main.source_receipts WHERE segment_id=?1)
                     AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key='markdown-attempt-binding:'||?3)
                     AND (?6!=7 OR (
                       NOT EXISTS(SELECT 1 FROM main.sync_jobs j WHERE j.segment_id=s.id
                          AND (j.stage IN ('missing','uploading','uncertain','registered','processing','ready','cleanup')
                               OR j.new_source_id IS NOT NULL OR j.prior_source_ids IS NOT NULL
                               OR j.old_source_ids!='[]' OR j.failure_phase IS NOT NULL))
                       AND NOT EXISTS(SELECT 1 FROM main.sync_jobs j JOIN main.checkpoints c
                          ON c.key IN ('markdown-attempt-binding:'||j.id,'markdown-upload-name:'||j.id)
                          WHERE j.segment_id=s.id)
                       AND NOT EXISTS(SELECT 1 FROM main.segment_parents WHERE segment_id=s.id)
                       AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                          JOIN main.messages m ON m.id=sm.message_id
                          JOIN main.conversations c ON c.id=m.conversation_id
                          WHERE sm.segment_id=s.id AND c.platform='chatgpt'
                            AND substr(c.external_id,1,4)='dot:')
                       AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table'
                          AND name IN ('google_docs_parts','google_docs_publications'))
                       AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')
                       AND NOT EXISTS(SELECT 1 FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')
                     ))",
                params![r.segment, r.revision, r.id, r.title, digest, version], |row| row.get(0),
            ).optional().ok()?;
            raw.is_some_and(|bytes| format!("{:x}", Sha256::digest(bytes)) == *digest)
        } else if version >= 4 {
            registered_readiness(tx, r)?
        } else {
            tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.source_map m
               JOIN main.source_receipts r USING(source_id, segment_id, revision)
               JOIN main.outbound_revisions o USING(segment_id, revision)
               JOIN main.segments s ON s.id=m.segment_id AND s.revision=m.revision
               WHERE m.segment_id=?1 AND m.revision=?2 AND m.source_id=?3
               AND s.state IN ('open','sealed') AND r.remote_state='ready'
               AND r.masking_policy=3 AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256)
               AND NOT EXISTS(SELECT 1 FROM main.checkpoints
                 WHERE key IN ('markdown-attempt-binding:'||?4, 'source-adoption:'||?3,
                               'docs-link-ownership:'||?3))",
                params![r.segment, r.revision, r.source, r.id],
                |row| row.get(0),
            )
            .ok()?
        };
        if !matching {
            return Some(false);
        }
    }
    apply(tx, r, next)
}

pub(super) fn run_bound(fd: &str, gate: &str, mut out: impl Write) -> Option<()> {
    let packet: Packet = read_request(fd, "/memfd:memory-failure-journal (deleted)")?;
    let Packet::Observed(observed) = &packet else {
        return None;
    };
    if !matches!(observed.version, 7 | 8) {
        return None;
    }
    let (next, _) = plan_observed(observed)?;
    let r = &observed.witness;
    let gate = pipe_votes(open_gate(gate)?)?;
    let mut db = open_scoped_owner(&r.archive, r.device, r.inode)?;
    let mut start = None;
    let status = scoped_owner_transaction(&mut db, &r.archive, r.device, r.inode, |tx| {
        start = Some(
            tx.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
                .ok()?,
        );
        out.write_all(b"P").ok()?;
        out.flush().ok()?;
        if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'C' {
            return None;
        }
        apply_packet(
            tx,
            &packet,
            r,
            next,
            observed.version,
            observed.binding.as_ref(),
        )
    })?;
    if status != "committed" {
        return None;
    }
    out.write_all(b"K").ok()?;
    out.flush().ok()?;
    if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'F' {
        return None;
    }
    let generation: i64 = db
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .ok()?;
    if start != Some(generation) {
        return None;
    }
    out.write_all(b"A").ok()?;
    out.flush().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn request(stage: &str) -> Request {
        Request {
            version: 1,
            archive: PathBuf::new(),
            device: 0,
            inode: 0,
            id: 1,
            segment: "SEG-001".into(),
            revision: 2,
            title: "fixture".into(),
            stage: stage.into(),
            attempts: 2,
            deadline_bits: 0.0_f64.to_bits(),
            error: None,
            failure_phase: Some("finalize_uncertain".into()),
            source: Some("fake-source".into()),
            prior_sources: Some("[]".into()),
            old_sources: "[\"fake-old\"]".into(),
            failed_at_bits: 10.25_f64.to_bits(),
            kind: "UploadUncertain".into(),
        }
    }

    fn fixture(r: &Request) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE settings(key TEXT PRIMARY KEY);
             CREATE TABLE sync_jobs(id INTEGER PRIMARY KEY, segment_id TEXT, revision INTEGER,
                title TEXT, stage TEXT, attempts INTEGER, next_attempt REAL, error TEXT,
                failure_phase TEXT, new_source_id TEXT, prior_source_ids TEXT, old_source_ids TEXT);
             CREATE TABLE source_map(source_id TEXT PRIMARY KEY);
             INSERT INTO source_map VALUES('fake-old');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO sync_jobs VALUES(?1,?2,?3,?4,?5,?6,0,NULL,?7,?8,?9,?10)",
            params![
                r.id,
                r.segment,
                r.revision,
                r.title,
                r.stage,
                r.attempts,
                r.failure_phase,
                r.source,
                r.prior_sources,
                r.old_sources
            ],
        )
        .unwrap();
        db
    }

    fn write(db: &mut Connection, r: &Request) -> bool {
        let (next, _) = plan(r).unwrap();
        let tx = db.transaction().unwrap();
        let applied = apply(&tx, r, next).unwrap();
        tx.commit().unwrap();
        applied
    }

    #[test]
    fn retry_preserves_recovery_and_cleanup_witness_and_is_single_use() {
        for stage in [
            "uploading",
            "uncertain",
            "registered",
            "processing",
            "ready",
            "cleanup",
        ] {
            let r = request(stage);
            let mut db = fixture(&r);
            assert!(write(&mut db, &r));
            assert!(!write(&mut db, &r)); // duplicate or lost acknowledgement
            let actual = db
                .query_row(
                    "SELECT stage,attempts,next_attempt,error,failure_phase,new_source_id,
                        prior_source_ids,old_source_ids FROM sync_jobs",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, f64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, String>(7)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(
                actual,
                (
                    stage.to_owned(),
                    3,
                    130.25,
                    r.kind,
                    r.failure_phase,
                    r.source,
                    r.prior_sources,
                    r.old_sources
                )
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM source_map", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
        }
    }

    #[test]
    fn exact_deadline_and_batch_stop() {
        let mut r = request("pending");
        r.kind = "SourceQuota".into();
        r.attempts = 7;
        let (next, action) = plan(&r).unwrap();
        assert_eq!(action, "retry_stop");
        assert_eq!(next.attempts, 8);
        assert_eq!(next.next_attempt.to_bits(), 3610.25_f64.to_bits());
        r.attempts = i64::MAX;
        assert!(plan(&r).is_none());
    }

    #[test]
    fn stale_row_missing_segment_and_docs_hold_refuse_without_journal_change() {
        let r = request("processing");
        for sql in [
            "UPDATE sync_jobs SET new_source_id='other'",
            "UPDATE sync_jobs SET stage='done'",
            "INSERT INTO sync_jobs(id,segment_id,stage) VALUES(2,'SEG-001','missing')",
            "INSERT INTO settings VALUES('cold_archive_plan')",
            "INSERT INTO settings VALUES('docs_web_session')",
            "CREATE TABLE google_docs_parts(segment_id TEXT); INSERT INTO google_docs_parts VALUES('SEG-001')",
        ] {
            let mut db = fixture(&r);
            db.execute_batch(sql).unwrap();
            assert!(!write(&mut db, &r), "{sql}");
            assert_eq!(
                db.query_row("SELECT attempts FROM sync_jobs WHERE id=1", [], |row| row
                    .get::<_, i64>(
                    0
                ))
                .unwrap(),
                2
            );
        }
    }

    #[test]
    fn cancelled_manual_review_terminal_and_untrusted_diagnostic_have_no_plan() {
        for kind in [
            "CancelledError",
            "docs_web_reconciliation_required",
            "raw provider text",
        ] {
            let mut r = request("processing");
            r.kind = kind.into();
            assert!(plan(&r).is_none());
        }
        for stage in ["done", "superseded", "missing"] {
            assert!(plan(&request(stage)).is_none());
        }
    }

    #[test]
    fn abandoned_transaction_leaves_same_retry_eligible() {
        let r = request("uncertain");
        let mut db = fixture(&r);
        {
            let tx = db.transaction().unwrap();
            assert_eq!(apply(&tx, &r, plan(&r).unwrap().0), Some(true));
        } // rollback before receipt
        assert!(write(&mut db, &r));
        assert!(!write(&mut db, &r));
    }
}
