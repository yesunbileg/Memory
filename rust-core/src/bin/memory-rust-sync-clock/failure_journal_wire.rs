// Persist an already observed Markdown failure; never contact a provider.
// Caller must retain its sync lock, refresh the row after any provider cleanup,
// and treat conflict or missing receipt as a hold, not a new send or replay.
use std::{io::Write, path::PathBuf};

use memory_rust_catalog::sync_queue::{Retry, retry};
use rusqlite::{Transaction, params};
use serde::Deserialize;
use serde_json::json;

use super::finish_cleanup_wire::{owner_transaction, read_request};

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

fn plan_observed(r: &ObservedRequest) -> Option<(Retry, &'static str)> {
    if r.version != 2 || r.original_attempts != r.witness.attempts || !admitted(&r.witness.kind) {
        return None;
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

pub(super) fn run(fd: &str, mut out: impl Write) -> Option<()> {
    let packet: Packet = read_request(fd, "/memfd:memory-failure-journal (deleted)")?;
    let (r, (next, action), version) = match &packet {
        Packet::Legacy(r) => (r, plan(r)?, 1),
        Packet::Observed(r) => (&r.witness, plan_observed(r)?, 2),
    };
    let status = owner_transaction(&r.archive, r.device, r.inode, |tx| apply(tx, r, next))?;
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
