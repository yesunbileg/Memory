// Persists a provider-readiness observation already obtained by the locked
// publisher. No provider awaits, callbacks, or remote mutations here.
use std::{io::Write, path::PathBuf};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{owner_transaction, read_request};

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
}

fn transition(
    input: &Request,
    checkpoint_only: bool,
    adopted_notebook: Option<&str>,
) -> Option<&'static str> {
    let observed = f64::from_bits(input.observed_bits);
    let deadline = f64::from_bits(input.retry_bits);
    if input.version != (if input.resume.is_some() { 2 } else { 1 })
        || (input.resume.is_some() && (checkpoint_only || adopted_notebook.is_some()
            || input.masking_policy != 3 || input.old_sources != "[]"
            || input.mapped_source.is_some() || input.prior_sources.is_none()))
        || input.job_id < 1
        || input.revision < 1
        || input.masking_policy < 1
        || input.source.is_empty()
        || input.title.is_empty()
        || input.attempts < 0
        || !deadline.is_finite()
        || deadline < 0.0
        || !observed.is_finite()
        || observed < 0.0
        || input.mapped_source.is_some() != input.mapped_revision.is_some()
        || (input.resume.is_none() && !matches!(
            (
                input.status.as_str(),
                input.failure_phase.as_deref(),
                checkpoint_only
            ),
            ("ready", None, false)
                | ("processing", Some("finalize_uncertain"), false)
                | ("processing", Some("readiness"), true)
        ))
    {
        return None;
    }

    owner_transaction(&input.archive, input.device, input.inode, |tx| {
        let tagged: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints
              WHERE key='markdown-attempt-binding:'||?1)",
            [input.job_id],
            |r| r.get(0),
        ).ok()?;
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
        if tx.execute(
            "INSERT OR REPLACE INTO main.source_receipts
             (source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state)
             VALUES(?,?,?,?,?,?,'ready')",
            params![input.source, input.segment, input.revision, input.masking_policy, sha, observed],
        ).ok()? != 1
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
    })
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let mut input: Request = read_request(fd, "/memfd:memory-link-ready (deleted)")?;
    let status =
        if input.resume.is_none() && input.status == "processing"
            && input.failure_phase.as_deref() == Some("readiness") {
            match transition(&input, true, None)? {
                "committed" => {
                    input.status = "ready".to_owned();
                    input.failure_phase = None;
                    input.error = None;
                    transition(&input, false, None)?
                }
                conflict => conflict,
            }
        } else {
            transition(&input, false, None)?
        };
    writeln!(output, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    output.flush().ok()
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
    if input.resume.is_some() || input.archive != archive
        || (input.device, input.inode) != identity
        || input.job_id != job_id
        || input.source != source
        || input.status != "processing"
        || input.failure_phase.as_deref() != Some("finalize_uncertain")
    {
        return None;
    }
    transition(&input, false, Some(notebook_sha))
}
