//! Revalidate one advisory archive-queue entry on a fresh, scoped read transaction.
//! This receipt is not upload authority. Call again after an intervening await;
//! the existing transactional claim must still prove the exact outbound attempt.
use std::{io::Write, path::PathBuf};

use memory_rust_catalog::{
    sync_journal::holds_new_claim,
    sync_queue::{Predispatch, PredispatchFacts, Stage, predispatch},
    valid_archive,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::claim_markdown_wire::{AttemptBinding, unbound};
use super::register_upload_wire::valid_id;

use super::finish_cleanup_wire::{open_scoped_owner, read_request};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    binding: [Option<String>; 5],
    job_id: i64,
    segment: String,
    revision: i64,
}

impl Request {
    fn valid(&self) -> bool {
        self.version == 1
            && self.job_id > 0
            && self.revision > 0
            && (1..=128).contains(&self.segment.len())
            && !self.segment.contains('\0')
            && self.binding[0].as_ref().is_some_and(|s| !s.is_empty())
            && self.binding[1].as_ref().is_some_and(|s| !s.is_empty())
            && self.binding[4].is_none()
    }
}

fn ordinary_scope(tx: &Transaction<'_>, request: &Request) -> Option<()> {
    valid_archive(tx).ok()?;
    let mode: String = tx
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .ok()?;
    if mode != "wal" {
        return None;
    }
    // Same ordinary Markdown admission boundary as archive_queue_wire. A new
    // binding or unsupported archive mode after selection must fail closed.
    for (key, expected) in [
        "notebook_id",
        "archive_instance_id",
        "notebook_identity",
        "storage_path",
        "docs_web_session",
    ]
    .into_iter()
    .zip(&request.binding)
    {
        let actual: Option<String> = tx
            .query_row("SELECT value FROM main.settings WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional()
            .ok()?;
        if &actual != expected {
            return None;
        }
    }
    let excluded: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_plan')
          OR EXISTS(SELECT 1 FROM main.sqlite_schema WHERE
               type='trigger' OR (type='table' AND name IN ('google_docs_parts','google_docs_publications')))
          OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')
          OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')",
        [], |row| row.get(0),
    ).ok()?;
    if excluded {
        return None;
    }
    Some(())
}

fn refresh(tx: &Transaction<'_>, request: &Request) -> Option<Value> {
    ordinary_scope(tx, request)?;
    // The hold is global to every revision of this segment, not merely the
    // IDs selected in the earlier (possibly scoped) batch. Both identity and
    // hold are observed from the same pinned main SQLite snapshot.
    let row: Option<(String, i64, String, bool)> = tx
        .query_row(
            "SELECT j.segment_id,j.revision,j.stage,
              EXISTS(SELECT 1 FROM main.sync_jobs h
                WHERE h.segment_id=j.segment_id AND h.stage='missing')
             FROM main.sync_jobs j WHERE j.id=?1",
            params![request.job_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .ok()?;
    let Some((segment, revision, stage, held)) = row else {
        return Some(json!({"version":1,"status":"stale"}));
    };
    if segment != request.segment || revision != request.revision {
        return Some(json!({"version":1,"status":"stale"}));
    }
    match stage.as_str() {
        "done" | "superseded" => return Some(json!({"version":1,"status":"stale"})),
        "missing" => return Some(json!({"version":1,"status":"held"})),
        "pending" | "blocked" | "uploading" | "uncertain" | "registered" | "processing"
        | "ready" | "cleanup" => {}
        _ => return None,
    }
    if held {
        return Some(json!({"version":1,"status":"held"}));
    }
    // Retry/lineage admission belongs to predispatch; unsent older segment
    // revisions may still need the existing local supersession path.
    Some(json!({"version":1,"status":"eligible",
        "job":[request.job_id,segment,revision],"stage":stage}))
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let request: Request = read_request(fd, "/memfd:memory-archive-queue-refresh (deleted)")?;
    if !request.valid() {
        return None;
    }
    let mut db = open_scoped_owner(&request.archive, request.device, request.inode)?;
    db.execute_batch("PRAGMA query_only=ON").ok()?;
    let tx = db.transaction().ok()?;
    let receipt = refresh(&tx, &request)?;
    // Release the snapshot before sending the advisory receipt. It can never
    // be cached across an await or used in place of the final durable claim.
    tx.commit().ok()?;
    writeln!(output, "{receipt}").ok()?;
    output.flush().ok()
}

// A separate, versioned entry leaves the R46 refresh protocol unchanged.
// No caller-provided hold, dirty, registration, stage or deadline facts.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdmissionRequest {
    job: Request,
    now_bits: u64,
    automatic: bool,
}

// Port the exact ordinary worker's _pending_snapshot_changed predicate.
// The native queue's caller must consume this decision, not recompute it
// with a separately captured Python snapshot. Portable callers retain their
// existing predicate until the leader removes that path.
fn pending_snapshot_changed(tx: &Transaction<'_>, id: i64) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sync_jobs j JOIN main.segments s ON s.id=j.segment_id
         WHERE j.id=?1 AND j.new_source_id IS NULL
           AND j.stage IN ('pending','blocked','superseded')
           AND (j.stage='superseded' OR s.state='retired'
                OR s.revision!=j.revision OR s.content_hash=''))",
        [id],
        |r| r.get(0),
    )
}

fn admission(tx: &Transaction<'_>, request: &AdmissionRequest) -> Option<Value> {
    let r = &request.job;
    let now = f64::from_bits(request.now_bits);
    if !now.is_finite() || now < 0.0 {
        return None;
    }
    let mut receipt = refresh(tx, r)?;
    if receipt["status"] != "eligible" {
        return Some(receipt);
    }
    let stage = match receipt["stage"].as_str()? {
        "pending" => Stage::Pending,
        "blocked" => Stage::Blocked,
        "uploading" => Stage::Uploading,
        "uncertain" => Stage::Uncertain,
        "registered" => Stage::Registered,
        "processing" => Stage::Processing,
        "ready" => Stage::Ready,
        "cleanup" => Stage::Cleanup,
        _ => return None,
    };
    let (deadline, registered, error, local_only): (f64, bool, Option<String>, bool) = tx
        .query_row(
            "SELECT j.next_attempt,j.new_source_id IS NOT NULL,j.error,
                    EXISTS(SELECT 1 FROM main.segment_messages sm
                      JOIN main.messages m ON m.id=sm.message_id
                      JOIN main.conversations c ON c.id=m.conversation_id
                      WHERE sm.segment_id=j.segment_id AND c.platform='chatgpt'
                        AND substr(c.external_id,1,4)='dot:')
             FROM main.sync_jobs j WHERE j.id=?1",
            [r.job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .ok()?;
    let tentative = matches!(stage, Stage::Pending | Stage::Blocked);
    // Reuse the exact durable ancestor fence used by the transactional
    // upload claim. It includes uncertain sends, unmapped/adopted sources,
    // finalize uncertainty and historical cutover. A01 already rejects
    // archives with cold plans or Docs/cutover state, so no provisional
    // lineage or Docs recovery is interpreted in this ordinary route.
    let lineage_held = !local_only && tentative && holds_new_claim(tx, &r.segment, 4).ok()?;
    let review_required = error.as_deref() == Some("docs_web_reconciliation_required");
    let uncertain_doc = error.as_deref() == Some("docs_web_uncertain");
    // The ordinary scope has no Docs journal. An uncertain Docs error must
    // not be used to bypass a deadline on the native path.
    if uncertain_doc {
        return None;
    }
    let automatic_review = !local_only
        && !lineage_held
        && request.automatic
        && tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sync_jobs WHERE segment_id=?1
            AND error='docs_web_reconciliation_required'
            AND stage NOT IN ('done','superseded','missing'))",
                [&r.segment],
                |row| row.get::<_, bool>(0),
            )
            .ok()?;
    let snapshot_changed = !local_only
        && !lineage_held
        && !review_required
        && !automatic_review
        && tentative
        && !registered
        && deadline > now
        && pending_snapshot_changed(tx, r.job_id).ok()?;
    let action = predispatch(PredispatchFacts {
        stage,
        local_only,
        lineage_held,
        report_cutover: false,
        automatic: request.automatic,
        automatic_review,
        review_required,
        uncertain_doc,
        recoverable_doc: false,
        registered,
        snapshot_changed,
        now,
        deadline,
    })
    .ok()?;
    receipt["action"] = json!(match action {
        Predispatch::Run => "run",
        Predispatch::Defer => "defer",
        Predispatch::ReportLocalOnly => "report_local_only",
        Predispatch::ReportCutover => "report_cutover",
    });
    Some(receipt)
}

/// Admission is an observation, not an upload claim. A missing capability,
/// malformed response or changed witness must hold the admitted native batch.
pub(super) fn run_admission(fd: &str, mut output: impl Write) -> Option<()> {
    let request: AdmissionRequest =
        read_request(fd, "/memfd:memory-archive-queue-admission (deleted)")?;
    if !request.job.valid() {
        return None;
    }
    let mut db = open_scoped_owner(&request.job.archive, request.job.device, request.job.inode)?;
    db.execute_batch("PRAGMA query_only=ON").ok()?;
    let tx = db.transaction().ok()?;
    let receipt = admission(&tx, &request)?;
    tx.commit().ok()?;
    writeln!(output, "{receipt}").ok()?;
    output.flush().ok()
}

// Local post-dispatch and restart observation. The parent supplies only the
// exact attempt witness it already owns and the outcome of its await, not
// durable stage, ownership or success facts. No result permits a new send.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RunOutcome {
    ReturnedComplete,
    ReturnedDeferred,
    Unconfirmed,
    Cancelled,
    Restart,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunResultRequest {
    job: Request,
    title: String,
    snapshot_sha256: String,
    #[serde(deserialize_with = "required_nullable")]
    prior_sources: Option<String>,
    old_sources: String,
    #[serde(deserialize_with = "required_nullable")]
    source: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    attempt_binding: Option<AttemptBinding>,
    outcome: RunOutcome,
}

// Missing witness keys are protocol errors; explicit null means known absent.
fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

impl RunResultRequest {
    fn valid(&self) -> bool {
        self.job.valid()
            && !self.title.is_empty()
            && self.title.len() <= 1024
            && !self.title.chars().any(char::is_control)
            && self.snapshot_sha256.len() == 64
            && self
                .snapshot_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && self.source.as_deref().is_none_or(valid_id)
            && serde_json::from_str::<Vec<String>>(&self.old_sources).is_ok_and(|ids| {
                ids.len() <= 50
                    && ids
                        .iter()
                        .all(|id| valid_id(id) && Some(id) != self.source.as_ref())
                    && ids.iter().collect::<std::collections::HashSet<_>>().len() == ids.len()
            })
            && self.prior_sources.as_deref().is_none_or(|raw| {
                serde_json::from_str::<Vec<String>>(raw).is_ok_and(|ids| {
                    ids.len() <= 50
                        && ids
                            .iter()
                            .all(|id| valid_id(id) && Some(id) != self.source.as_ref())
                        && ids.iter().collect::<std::collections::HashSet<_>>().len() == ids.len()
                })
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryState {
    Unknown,
    Held,
    Unstarted,
    Superseded,
    ObserveUncertain,
    ObserveRegistered,
    Cleanup,
    Completed,
}

impl RecoveryState {
    fn wire(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Held => "held",
            Self::Unstarted => "unstarted",
            Self::Superseded => "superseded",
            Self::ObserveUncertain => "observe_uncertain",
            Self::ObserveRegistered => "observe_registered",
            Self::Cleanup => "cleanup",
            Self::Completed => "completed",
        }
    }
}

fn recovery_state(tx: &Transaction<'_>, input: &RunResultRequest) -> Option<RecoveryState> {
    use RecoveryState::*;
    let r = &input.job;
    ordinary_scope(tx, r)?;
    // Include terminal rows: A01 deliberately excludes them for dispatch,
    // but this observer must distinguish exact durable completion from loss.
    let row = tx.query_row(
        "SELECT j.stage,j.new_source_id,j.prior_source_ids,j.old_source_ids,
                j.failure_phase,j.error,j.next_attempt,j.attempts,
                s.revision=j.revision AND s.state IN ('open','sealed') AND s.content_hash<>'',
                EXISTS(SELECT 1 FROM main.sync_jobs h WHERE h.segment_id=j.segment_id AND h.stage='missing')
                OR EXISTS(SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                    JOIN main.conversations c ON c.id=m.conversation_id WHERE sm.segment_id=j.segment_id
                    AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:'),
                o.snapshot,o.sha256,o.masking_policy
         FROM main.sync_jobs j JOIN main.segments s ON s.id=j.segment_id
         LEFT JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
         WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4",
        params![r.job_id,r.segment,r.revision,input.title],
        |row| Ok((row.get::<_, String>(0)?,row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,row.get::<_, Option<String>>(5)?,
            row.get::<_, f64>(6)?,row.get::<_, i64>(7)?,row.get::<_, bool>(8)?,
            row.get::<_, bool>(9)?,row.get::<_, Option<Vec<u8>>>(10)?,
            row.get::<_, Option<String>>(11)?,row.get::<_, Option<i64>>(12)?)),
    ).optional().ok()?;
    let Some((
        stage,
        source,
        prior,
        old,
        phase,
        error,
        deadline,
        attempts,
        current,
        held,
        raw,
        sha,
        policy,
    )) = row
    else {
        return Some(Unknown);
    };
    if held || stage == "missing" {
        return Some(Held);
    }
    // Exact identity, including retained R44 marker and pre-send inventory.
    // A newly appeared/disappeared marker or source is NOT equivalent to the
    // earlier witness. The caller may not synthesize a new witness to bless it.
    if source != input.source
        || prior != input.prior_sources
        || old != input.old_sources
        || attempts < 0
        || !deadline.is_finite()
        || deadline < 0.0
        // Observe historical policy 3 without relabeling it; fresh claims use 4.
        || !matches!(policy, Some(3 | 4))
        || sha.as_deref() != Some(input.snapshot_sha256.as_str())
        || !raw.is_some_and(|bytes| {
            !bytes.is_empty() && format!("{:x}", Sha256::digest(&bytes)) == input.snapshot_sha256
        })
    {
        return Some(Unknown);
    }
    let bound = input.attempt_binding.is_some();
    if let Some(binding) = &input.attempt_binding {
        if old != "[]"
            || !binding.matches_claim(
                r.job_id,
                &r.segment,
                r.revision,
                &input.title,
                &input.snapshot_sha256,
                policy?,
            )?
            || !binding.current(tx, r.job_id, true)?
        {
            return Some(Unknown);
        }
    } else if !unbound(tx, r.job_id)? {
        return Some(Unknown);
    }
    if !current && stage != "superseded" {
        return Some(Unknown);
    }
    if source.is_none() {
        let publication_exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.source_map WHERE segment_id=?1 AND revision=?2)
                OR EXISTS(SELECT 1 FROM main.source_receipts WHERE segment_id=?1 AND revision=?2)",
                params![r.segment, r.revision],
                |row| row.get(0),
            )
            .ok()?;
        if publication_exists {
            return Some(Unknown);
        }
        return Some(
            match (
                stage.as_str(),
                prior.is_some(),
                bound,
                phase.as_deref(),
                error.as_deref(),
            ) {
                ("pending" | "blocked", false, false, None, None) if old == "[]" => Unstarted,
                ("superseded", false, false, None, None) if old == "[]" => Superseded,
                ("uploading" | "uncertain" | "pending" | "blocked", true, _, _, _) => {
                    ObserveUncertain
                }
                _ => Unknown,
            },
        );
    }
    // An observed source is not an upload permission. Check local ownership
    // and exact ready mapping before reporting cleanup/completion. Do not
    // mistake registration alone for a successful finalization.
    if prior.is_none() {
        return Some(Unknown);
    }
    let (registered,adopted,mapped,attested,collision): (bool,bool,bool,bool,bool) = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?1),
                EXISTS(SELECT 1 FROM main.checkpoints WHERE key='source-adoption:'||?1 AND value='discovered'),
                EXISTS(SELECT 1 FROM main.source_map WHERE source_id=?1 AND segment_id=?2 AND revision=?3),
                EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=?1 AND segment_id=?2 AND revision=?3
                    AND masking_policy=?6 AND sha256=?4 AND remote_state='ready'
                    AND typeof(verified_at) IN ('real','integer') AND verified_at>=0
                    AND verified_at<=1.7976931348623157e308),
                EXISTS(SELECT 1 FROM main.sync_jobs WHERE new_source_id=?1 AND id<>?5)
                OR EXISTS(SELECT 1 FROM main.source_map WHERE source_id=?1 AND (segment_id<>?2 OR revision<>?3))
                OR EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=?1 AND
                    (segment_id<>?2 OR revision<>?3 OR masking_policy<>?6 OR sha256<>?4 OR remote_state<>'ready'))
                OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key='docs-link-ownership:'||?1)",
        params![source,r.segment,r.revision,input.snapshot_sha256,r.job_id,policy?],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
    ).ok()?;
    if collision || (registered && adopted) || mapped != attested {
        return Some(Unknown);
    }
    if mapped && attested {
        return Some(
            match (stage.as_str(), phase.as_deref(), error.as_deref(), deadline) {
                ("done", None, None, 0.0) => Completed,
                ("cleanup", None, _, _) => Cleanup,
                _ => Unknown,
            },
        );
    }
    if !registered && !adopted {
        return Some(Unknown);
    }
    Some(match (stage.as_str(), phase.as_deref()) {
        ("uploading" | "uncertain" | "pending" | "blocked", _)
        | (_, Some("finalize_uncertain")) => ObserveUncertain,
        ("registered" | "processing" | "ready", None | Some("readiness")) => ObserveRegistered,
        _ => Unknown,
    })
}

fn run_result(tx: &Transaction<'_>, input: &RunResultRequest) -> Option<Value> {
    use RecoveryState::*;
    let state = recovery_state(tx, input)?;
    // Missing or unconfirmed result, cancellation and restart end this
    // batch even if an exact durable commit is later observed. The next
    // ordinary run must enter the existing recovery/claim route afresh.
    let proceed = match input.outcome {
        RunOutcome::ReturnedComplete => state == Completed,
        RunOutcome::ReturnedDeferred => {
            matches!(state, Unstarted | Superseded | ObserveRegistered | Cleanup)
        }
        RunOutcome::Unconfirmed | RunOutcome::Cancelled | RunOutcome::Restart => false,
    };
    Some(
        json!({"version":1,"job":[input.job.job_id,input.job.segment,input.job.revision],
        "state":state.wire(),"decision":if proceed {"continue"} else {"stop"}}),
    )
}

/// No mutation, provider callback, or fresh-claim permission. A missing or
/// malformed status receipt must stop the admitted native batch as well.
pub(super) fn run_result_status(fd: &str, mut output: impl Write) -> Option<()> {
    let request: RunResultRequest = read_request(fd, "/memfd:memory-archive-run-result (deleted)")?;
    if !request.valid() {
        return None;
    }
    let mut db = open_scoped_owner(&request.job.archive, request.job.device, request.job.inode)?;
    db.execute_batch("PRAGMA query_only=ON").ok()?;
    let tx = db.transaction().ok()?;
    let receipt = run_result(&tx, &request)?;
    tx.commit().ok()?;
    writeln!(output, "{receipt}").ok()?;
    output.flush().ok()
}
