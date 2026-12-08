// Local fence for exactly one Docs create or NotebookLM Drive registration.
// The caller owns all searches, title verification, provider calls, and retry.
use std::{io::Write, path::PathBuf};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{owner_transaction, read_request};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Create,
    Link,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    action: Action,
    segment: String,
    revision: i64,
    part: i64,
    job_id: i64,
    title: String,
    outbound_sha256: String,
    masking_policy: i64,
    docs_binding_sha256: String,
    notebook_binding_sha256: String,
    document_id: Option<String>,
    creating: i64,
    linking: i64,
    written_hash: Option<String>,
    indexed_hash: Option<String>,
    authority_sha256: String,
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone, Debug)]
struct Observed {
    document_id: Option<String>,
    source_id: Option<String>,
    creating: i64,
    linking: i64,
    written_hash: Option<String>,
    indexed_hash: Option<String>,
    docs: String,
    notebook: String,
    approval: Vec<u8>,
    proof: Option<String>,
}

fn verifies_authority(action: &Action, proof: &str, written: Option<&str>) -> bool {
    match action {
        Action::Create => {
            serde_json::from_str::<String>(proof).is_ok_and(|title| !title.is_empty())
        }
        Action::Link => verifies_docs_part_model(proof, written),
    }
}

pub(super) fn verifies_docs_part_model(proof: &str, written: Option<&str>) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(proof) else {
        return false;
    };
    let Some(record) = parsed.as_object().filter(|value| value.len() == 1) else {
        return false;
    };
    let Some((marker, body)) = record
        .get("text")
        .and_then(serde_json::Value::as_str)
        .and_then(|text| text.split_once('\n'))
    else {
        return false;
    };
    marker
        .strip_prefix("Memory publication receipt ")
        .is_some_and(|receipt| {
            receipt.len() == 24
                && receipt
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        && written.is_some_and(|digest| sha(body.as_bytes()) == digest)
}

fn claim(input: &Request) -> Option<&'static str> {
    if input.version != 1
        || input.part < 0
        || input.revision < 1
        || input.job_id < 1
        || input.masking_policy < 1
        || input.linking != 0
        || input.creating != 0
    {
        return None;
    }
    let proof_key = match input.action {
        Action::Create if input.document_id.is_none() => {
            format!("docs-create-name:{}:{}", input.segment, input.part)
        }
        Action::Link if input.written_hash.is_some() => {
            format!(
                "docs-web:{}",
                input.document_id.as_deref().filter(|id| !id.is_empty())?
            )
        }
        _ => return None,
    };
    owner_transaction(&input.archive, input.device, input.inode, |tx| {
        let row = tx.query_row(
            "SELECT p.document_id,p.source_id,p.creating,p.linking,p.written_hash,p.indexed_hash,
                    d.value,n.value,o.snapshot,c.value
             FROM main.google_docs_parts p JOIN main.segments s ON s.id=p.segment_id
             JOIN main.sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
             JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             JOIN main.settings d ON d.key='docs_web_session'
             JOIN main.settings n ON n.key='notebook_id'
             LEFT JOIN main.checkpoints c ON c.key=?8
             WHERE p.segment_id=?1 AND s.revision=?2 AND p.part=?3 AND j.id=?4 AND j.title=?5
               AND o.sha256=?6 AND o.masking_policy=?7 AND s.state IN ('open','sealed')
               AND s.content_hash<>'' AND j.stage IN ('pending','blocked') AND j.new_source_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM main.settings cfg WHERE cfg.key='cold_archive_plan')
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                               WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND NOT EXISTS (
                   SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                   JOIN main.conversations ch ON ch.id=m.conversation_id
                   WHERE sm.segment_id=s.id AND ch.platform='chatgpt'
                     AND substr(ch.external_id,1,4)='dot:')",
            params![input.segment,input.revision,input.part,input.job_id,input.title,
                input.outbound_sha256,input.masking_policy,proof_key],
            |r| Ok(Observed {
                document_id: r.get(0)?, source_id: r.get(1)?, creating: r.get(2)?,
                linking: r.get(3)?, written_hash: r.get(4)?, indexed_hash: r.get(5)?,
                docs: r.get(6)?, notebook: r.get(7)?, approval: r.get(8)?, proof: r.get(9)?,
            }),
        ).optional().ok()?;
        let Some(row) = row else {
            return Some(false);
        };
        let approved = sha(&row.approval);
        if approved != input.outbound_sha256
            || input.title
                != format!(
                    "{}-r{}-{}.md",
                    input.segment,
                    input.revision,
                    &approved[..16]
                )
            || sha(row.docs.as_bytes()) != input.docs_binding_sha256
            || sha(row.notebook.as_bytes()) != input.notebook_binding_sha256
            || row.document_id != input.document_id
            || row.source_id.is_some()
            || row.creating != input.creating
            || row.linking != input.linking
            || row.written_hash != input.written_hash
            || row.indexed_hash != input.indexed_hash
            || row.proof.as_ref().is_none_or(|proof| {
                sha(proof.as_bytes()) != input.authority_sha256
                    || !verifies_authority(&input.action, proof, input.written_hash.as_deref())
            })
        {
            return Some(false);
        }
        let changed = match input.action {
            Action::Create => tx.execute(
                "UPDATE main.google_docs_parts SET creating=1 WHERE segment_id=? AND part=?
                 AND document_id IS NULL AND source_id IS NULL AND creating=0 AND linking=0",
                params![input.segment, input.part],
            ),
            Action::Link => tx.execute(
                "UPDATE main.google_docs_parts SET linking=1 WHERE segment_id=? AND part=?
                 AND document_id=? AND source_id IS NULL AND creating=0 AND linking=0",
                params![input.segment, input.part, input.document_id],
            ),
        }
        .ok()?;
        Some(changed == 1)
    })
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let input = read_request(fd, "/memfd:memory-claim-docs-endpoint (deleted)")?;
    let status = claim(&input)?;
    writeln!(output, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    output.flush().ok()
}
