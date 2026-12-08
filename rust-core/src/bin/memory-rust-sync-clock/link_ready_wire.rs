// Persists a provider-readiness observation already obtained by the locked
// publisher. No provider awaits, callbacks, or remote mutations here.
use std::{io::Write, path::PathBuf, time::Duration};

use memory_rust_catalog::outbound_receipts::{attest_source, known_policy};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::append_fresh_wire::{open_gate, pipe_votes};
use super::finish_cleanup_wire::{
    open_scoped_owner, owner_transaction, read_request, scoped_owner_transaction,
};

#[path = "../../native_sync_recovery/resume_ambiguous.rs"]
mod resume_ambiguous;
use resume_ambiguous::{Attempt, Outcome, ResumeProof, prepare_sealed};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    job_id: i64,
    segment: String,
    revision: i64,
    title: String,
    source: String,
    old_sources: String,
    prior_sources: Option<String>,
    status: String,
    failure_phase: Option<String>,
    error: Option<String>,
    attempts: i64,
    retry_bits: u64,
    observed_bits: u64,
    mapped_source: Option<String>,
    mapped_revision: Option<i64>,
    masking_policy: i64,
    #[serde(default)]
    resume: Option<ResumeProof>,
    #[serde(default)]
    binding: Option<[Option<String>; 5]>,
}

fn transition(
    input: &Request,
    checkpoint_only: bool,
    adopted_notebook: Option<&str>,
    scoped: Option<(
        &mut Connection,
        &mut dyn FnMut(&Transaction<'_>) -> Option<bool>,
    )>,
) -> Option<&'static str> {
    let observed = f64::from_bits(input.observed_bits);
    let deadline = f64::from_bits(input.retry_bits);
    if !matches!(
        (
            input.version,
            input.resume.is_some(),
            input.binding.is_some(),
            adopted_notebook
        ),
        (1, false, false, _) | (2, true, false, None) | (3 | 4, false, true, None)
    ) || (input.resume.is_some()
        && (checkpoint_only
            || adopted_notebook.is_some()
            || !known_policy(input.masking_policy)
            || input.old_sources != "[]"
            || input.mapped_source.is_some()
            || input.prior_sources.is_none()))
        || input.job_id < 1
        || input.revision < 1
        || !known_policy(input.masking_policy)
        || input.source.is_empty()
        || input.title.is_empty()
        || input.attempts < 0
        || !deadline.is_finite()
        || deadline < 0.0
        || !observed.is_finite()
        || observed < 0.0
        || input.mapped_source.is_some() != input.mapped_revision.is_some()
        || (input.resume.is_none()
            && !matches!(
                (
                    input.status.as_str(),
                    input.failure_phase.as_deref(),
                    checkpoint_only
                ),
                ("ready", None, false)
                    | ("processing", Some("finalize_uncertain"), false)
                    | ("processing", Some("readiness"), true)
            ))
        || (input.version == 4) != scoped.is_some()
    {
        return None;
    }

    let (conn, mut guard) = match scoped {
        Some((conn, guard)) => (Some(conn), Some(guard)),
        None => (None, None),
    };
    let operation = |tx: &Transaction<'_>| {
        if let Some(guard) = guard.as_deref_mut() {
            if !guard(tx)? {
                return Some(false);
            }
        }
        if let Some(binding) = &input.binding {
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
                let observed: Option<String> = tx
                    .query_row(
                        "SELECT value FROM main.settings WHERE key=?1",
                        [key],
                        |row| row.get(0),
                    )
                    .optional()
                    .ok()?;
                if &observed != expected {
                    return Some(false);
                }
            }
        }
        let tagged: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.checkpoints
              WHERE key='markdown-attempt-binding:'||?1)",
                [input.job_id],
                |r| r.get(0),
            )
            .ok()?;
        if tagged != input.resume.is_some() {
            return Some(false);
        }
        if let Some(notebook) = adopted_notebook {
            if super::claim_markdown_wire::notebook_digest(tx)? != notebook
                || !tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM main.checkpoints
                         WHERE key='source-adoption:'||? AND value='discovered')
                     AND NOT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?)",
                        params![input.source, input.source],
                        |row| row.get::<_, bool>(0),
                    )
                    .ok()?
            {
                return Some(false);
            }
        }
        let expected: Option<(String, Vec<u8>)> = tx.query_row(
            "SELECT o.sha256,CASE WHEN ?14 THEN X'' ELSE o.snapshot END FROM main.sync_jobs j
             JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
             JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
               AND j.new_source_id=?5 AND j.old_source_ids=?6 AND j.prior_source_ids IS ?7
               AND j.stage=?8 AND j.failure_phase IS ?9 AND j.error IS ?10
               AND j.attempts=?11 AND j.next_attempt=?12 AND o.masking_policy=?13
               AND s.state IN ('open','sealed') AND s.content_hash<>''
               AND NOT EXISTS (SELECT 1 FROM main.settings cfg
                               WHERE cfg.key IN ('docs_web_session','cold_archive_plan'))
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                               WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND (EXISTS (SELECT 1 FROM main.registered_sources reg WHERE reg.source_id=j.new_source_id)
                    OR EXISTS (SELECT 1 FROM main.checkpoints c
                               WHERE c.key='source-adoption:'||j.new_source_id AND c.value='discovered')
                    OR EXISTS (SELECT 1 FROM main.source_receipts r
                               WHERE r.source_id=j.new_source_id AND r.segment_id=j.segment_id
                                 AND r.revision=j.revision AND r.masking_policy=o.masking_policy AND r.sha256=o.sha256))
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs another
                               WHERE another.new_source_id=j.new_source_id AND another.id!=j.id)
               AND NOT EXISTS (SELECT 1 FROM main.source_map other
                               WHERE other.source_id=j.new_source_id AND other.segment_id!=j.segment_id)
               AND NOT EXISTS (SELECT 1 FROM main.source_receipts other
                               WHERE other.source_id=j.new_source_id
                                 AND (other.segment_id!=j.segment_id OR other.revision!=j.revision))
               AND NOT EXISTS (SELECT 1 FROM main.checkpoints c
                               WHERE c.key='docs-link-ownership:'||j.new_source_id)
               AND NOT EXISTS (
                   SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                   JOIN main.conversations c ON c.id=m.conversation_id
                   WHERE sm.segment_id=j.segment_id AND c.platform='chatgpt'
                     AND substr(c.external_id,1,4)='dot:')",
            params![input.job_id, input.segment, input.revision, input.title,
                input.source, input.old_sources, input.prior_sources, input.status, input.failure_phase,
                input.error, input.attempts, deadline, input.masking_policy, checkpoint_only],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().ok()?;
        let Some((sha, bytes)) = expected else {
            return Some(false);
        };
        if sha.len() != 64
            || !sha
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || (!checkpoint_only && format!("{:x}", Sha256::digest(&bytes)) != sha)
            || input.title != format!("{}-r{}-{}.md", input.segment, input.revision, &sha[..16])
        {
            return Some(false);
        }

        let old_map: Option<(String, i64)> = tx
            .query_row(
                "SELECT source_id,revision FROM main.source_map WHERE segment_id=?",
                [&input.segment],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()?;
        if old_map
            .as_ref()
            .map(|(source, revision)| (source, *revision))
            != input.mapped_source.as_ref().zip(input.mapped_revision)
        {
            return Some(false);
        }
        if let Some(proof) = &input.resume {
            let attempt = Attempt {
                archive_instance: &proof.archive_instance,
                job: input.job_id,
                segment: &input.segment,
                revision: input.revision,
                title: &input.title,
                source: &input.source,
                stage: &input.status,
                phase: input.failure_phase.as_deref(),
                error: input.error.as_deref(),
                attempts: input.attempts,
                retry: deadline,
                prior: input.prior_sources.as_deref()?,
                sha: &sha,
                bytes: &bytes,
                adopted: proof.adopted,
            };
            match prepare_sealed(tx, &attempt, proof, observed).ok()? {
                Outcome::Held => return Some(false),
                Outcome::Prepared | Outcome::AlreadyPrepared => (),
            }
            // No separately visible ready stage or phase clearing. The
            // existing three writes below and phase repair commit together.
        }
        if checkpoint_only {
            // Keep the prior durable readiness checkpoint, even if the
            // separate linkage transaction is later interrupted or conflicts.
            return Some(tx.execute(
                "UPDATE main.sync_jobs SET stage='ready',error=NULL,failure_phase=NULL WHERE id=?",
                [input.job_id],
            ).ok()? == 1);
        }
        if !attest_source(
            tx, &input.source, &input.segment, input.revision, input.masking_policy, &sha, observed,
        ).ok()?
            || tx.execute(
                "INSERT OR REPLACE INTO main.source_map(segment_id,source_id,revision) VALUES(?,?,?)",
                params![input.segment, input.source, input.revision],
            ).ok()? != 1
            || tx.execute(
                "UPDATE main.sync_jobs SET stage='cleanup',error=NULL,failure_phase=NULL WHERE id=?",
                [input.job_id],
            ).ok()? != 1
        {
            // All three writes are required. Any partial execution rolls back.
            return None;
        }
        Some(true)
    };
    if let Some(conn) = conn {
        scoped_owner_transaction(conn, &input.archive, input.device, input.inode, operation)
    } else {
        owner_transaction(&input.archive, input.device, input.inode, operation)
    }
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let mut input: Request = read_request(fd, "/memfd:memory-link-ready (deleted)")?;
    let status = if input.resume.is_none()
        && input.status == "processing"
        && input.failure_phase.as_deref() == Some("readiness")
    {
        match transition(&input, true, None, None)? {
            "committed" => {
                input.status = "ready".to_owned();
                input.failure_phase = None;
                input.error = None;
                transition(&input, false, None, None)?
            }
            conflict => conflict,
        }
    } else {
        transition(&input, false, None, None)?
    };
    writeln!(output, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    output.flush().ok()
}

pub(super) fn run_bound(fd: &str, gate: &str, mut out: impl Write) -> Option<()> {
    let mut input: Request = read_request(fd, "/memfd:memory-link-ready (deleted)")?;
    if input.version != 4 {
        return None;
    }
    let gate = pipe_votes(open_gate(gate)?)?;
    let mut db = open_scoped_owner(&input.archive, input.device, input.inode)?;
    let mut start = None;
    let current = |tx: &Transaction<'_>| {
        tx.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
            .ok()
    };
    let checkpoint =
        input.status == "processing" && input.failure_phase.as_deref() == Some("readiness");
    let first = transition(
        &input,
        checkpoint,
        None,
        Some((&mut db, &mut |tx| {
            start = Some(current(tx)?);
            out.write_all(b"P").ok()?;
            out.flush().ok()?;
            Some(gate.recv_timeout(Duration::from_secs(1)).ok()? == b'C')
        })),
    )?;
    if first != "committed" {
        return None;
    }
    if checkpoint {
        // Keep the separately durable ready checkpoint, without accepting
        // provider readiness on a different connection generation at linkage.
        input.status = "ready".to_owned();
        input.failure_phase = None;
        input.error = None;
        let status = transition(
            &input,
            false,
            None,
            Some((&mut db, &mut |tx| Some(Some(current(tx)?) == start))),
        )?;
        if status != "committed" {
            return None;
        }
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

pub(super) fn adopt_followup(
    fd: &str,
    archive: &std::path::Path,
    identity: (u64, u64),
    job_id: i64,
    source: &str,
    notebook_sha: &str,
) -> Option<&'static str> {
    let input: Request = read_request(fd, "/memfd:memory-link-ready (deleted)")?;
    if input.version != 1
        || input.resume.is_some()
        || input.archive != archive
        || (input.device, input.inode) != identity
        || input.job_id != job_id
        || input.source != source
        || input.status != "processing"
        || input.failure_phase.as_deref() != Some("finalize_uncertain")
    {
        return None;
    }
    transition(&input, false, Some(notebook_sha), None)
}
