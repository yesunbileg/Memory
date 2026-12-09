// The SDK has obtained a provider ID, but cannot send body bytes until this
// local claim is committed or Python proves the identical durable registration.
use std::{io::Write, path::PathBuf};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{owner_transaction, read_request, scoped_owner_transaction};

#[derive(Deserialize)]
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
    submitted_name: String,
    source: String,
    old_sources: String,
    prior_sources: String,
    #[serde(deserialize_with = "sha_string")]
    snapshot_sha256: String,
    masking_policy: i64,
    attempts: i64,
    retry_bits: u64,
    error: Option<String>,
}

fn sha_string<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let text = String::deserialize(de)?;
    if text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(text)
    } else {
        Err(serde::de::Error::custom("invalid hash"))
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    id.len() <= 128
        && bytes.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && bytes.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn register(
    input: &Request,
    notebook_sha: Option<&str>,
    attempt_binding: Option<&super::claim_markdown_wire::AttemptBinding>,
) -> Option<&'static str> {
    register_with(None, input, notebook_sha, attempt_binding, |_| Some(true))
}

fn register_with(
    database: Option<&mut Connection>,
    input: &Request,
    notebook_sha: Option<&str>,
    attempt_binding: Option<&super::claim_markdown_wire::AttemptBinding>,
    verify: impl FnOnce(&Transaction<'_>) -> Option<bool>,
) -> Option<&'static str> {
    let deadline = f64::from_bits(input.retry_bits);
    let prior: Vec<String> = serde_json::from_str(&input.prior_sources).ok()?;
    let precedents = prior.iter().collect::<std::collections::HashSet<_>>();
    if input.version != 1
        || input.job_id < 1
        || input.revision < 1
        || input.masking_policy < 1
        || input.attempts < 0
        || !deadline.is_finite()
        || deadline < 0.0
        || !valid_id(&input.source)
        || precedents.len() != prior.len()
        || prior.len() > 50
        || prior.iter().any(|id| !valid_id(id))
        || precedents.contains(&input.source)
        || input.title
            != format!(
                "{}-r{}-{}.md",
                input.segment,
                input.revision,
                &input.snapshot_sha256[..16]
            )
    {
        return None;
    }
    let mutate = |tx: &Transaction<'_>| {
        if !verify(tx)? {
            return Some(false);
        }
        let bound = match attempt_binding {
            Some(binding) => {
                binding.matches_claim(
                    input.job_id,
                    &input.segment,
                    input.revision,
                    &input.title,
                    &input.snapshot_sha256,
                    input.masking_policy,
                )? && binding.current(tx, input.job_id, true)?
            }
            None => super::claim_markdown_wire::unbound(tx, input.job_id)?,
        };
        if !bound {
            return Some(false);
        }
        if let Some(expected) = notebook_sha {
            let current = super::claim_markdown_wire::notebook_digest(tx)?;
            if current != expected
                || !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.segments
                       WHERE id=?1 AND revision=?2 AND state IN ('open','sealed') AND content_hash<>'')
                     AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                       ('cold_archive_enabled','notebook_source_names'))",
                    params![input.segment, input.revision],
                    |row| row.get::<_, bool>(0),
                ).ok()?
            {
                return Some(false);
            }
        }
        let selected: Option<Vec<u8>> = tx
            .query_row(
                "SELECT o.snapshot FROM main.sync_jobs j
             JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
               AND j.stage='uploading' AND j.new_source_id IS NULL AND j.failure_phase IS NULL
               AND j.old_source_ids=?5 AND j.prior_source_ids=?6
               AND o.masking_policy=?7 AND o.sha256=?8 AND j.attempts=?9
               AND j.next_attempt=?10 AND j.error IS ?11
               AND ?12 = COALESCE(
                   NULLIF((SELECT json_extract(c.value, '$') FROM main.checkpoints c
                           WHERE c.key='markdown-upload-name:' || j.id), ''), j.title)
               AND NOT EXISTS (SELECT 1 FROM main.settings cfg
                               WHERE cfg.key IN ('docs_web_session','cold_archive_plan'))
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                               WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND NOT EXISTS (
                   SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                   JOIN main.conversations c ON c.id=m.conversation_id
                   WHERE sm.segment_id=j.segment_id AND c.platform='chatgpt'
                     AND substr(c.external_id,1,4)='dot:')",
                params![
                    input.job_id,
                    input.segment,
                    input.revision,
                    input.title,
                    input.old_sources,
                    input.prior_sources,
                    input.masking_policy,
                    input.snapshot_sha256,
                    input.attempts,
                    deadline,
                    input.error,
                    input.submitted_name,
                ],
                |row| row.get(0),
            )
            .optional()
            .ok()?;
        let Some(snapshot) = selected else {
            return Some(false);
        };
        if format!("{:x}", Sha256::digest(&snapshot)) != input.snapshot_sha256 {
            return Some(false);
        }
        let reserved: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.source_map WHERE source_id=?1)
                    OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE new_source_id=?1)
                    OR EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?1)
                    OR EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=?1)
                    OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key='source-adoption:'||?1
                                                               OR key='docs-link-ownership:'||?1)",
                [&input.source],
                |r| r.get(0),
            )
            .ok()?;
        if reserved {
            return Some(false);
        }
        if tx
            .execute(
                "INSERT INTO main.registered_sources VALUES(?)",
                [&input.source],
            )
            .ok()?
            != 1
            || tx
                .execute(
                    "UPDATE main.sync_jobs SET new_source_id=? WHERE id=?",
                    params![input.source, input.job_id],
                )
                .ok()?
                != 1
        {
            // A partial local write must not commit; dropping the owner's
            // transaction rolls it back before returning any receipt.
            return None;
        }
        Some(true)
    };
    match database {
        Some(database) => {
            scoped_owner_transaction(database, &input.archive, input.device, input.inode, mutate)
        }
        None => owner_transaction(&input.archive, input.device, input.inode, mutate),
    }
}

// The native orchestrator has already admitted the typed claim. Reuse
// the exact registration transaction; do not invent a second identity gate.
pub(super) fn register_first_claim(
    database: &mut Connection,
    claim: &super::claim_markdown_wire::Claim,
    source: &str,
    verify: impl FnOnce(&Transaction<'_>) -> Option<bool>,
) -> Option<&'static str> {
    register_with(
        Some(database),
        &Request {
            version: 1,
            archive: claim.archive.clone(),
            device: claim.device,
            inode: claim.inode,
            job_id: claim.job_id,
            segment: claim.segment.clone(),
            revision: claim.revision,
            title: claim.title.clone(),
            submitted_name: claim.title.clone(),
            source: source.into(),
            old_sources: claim.old_sources.clone(),
            prior_sources: claim.prior_sources.clone(),
            snapshot_sha256: claim.snapshot_sha256.clone(),
            masking_policy: claim.masking_policy,
            attempts: 0,
            retry_bits: 0f64.to_bits(),
            error: None,
        },
        Some(&claim.notebook_sha256),
        None,
        verify,
    )
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let input = read_request(fd, "/memfd:memory-register-upload (deleted)")?;
    let status = register(&input, None, None)?;
    writeln!(output, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    output.flush().ok()
}

pub(super) fn after_claim(
    fd: &str,
    archive: &std::path::Path,
    identity: (u64, u64),
    job_id: i64,
    notebook_sha: &str,
    attempt_binding: Option<&super::claim_markdown_wire::AttemptBinding>,
) -> Option<(&'static str, String)> {
    let input: Request = read_request(fd, "/memfd:memory-register-upload (deleted)")?;
    if input.archive != archive || (input.device, input.inode) != identity || input.job_id != job_id
    {
        return None;
    }
    let status = register(&input, Some(notebook_sha), attempt_binding)?;
    Some((status, input.source))
}
