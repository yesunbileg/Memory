// Persist local binding only after the caller independently matched the exact
// NotebookLM source ID and Drive document ID. Never calls either provider.
use std::{io::Write, path::PathBuf};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    claim_docs_endpoint_wire::verifies_docs_part_model,
    finish_cleanup_wire::{owner_transaction, read_request},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    segment: String,
    revision: i64,
    part: i64,
    job_id: i64,
    title: String,
    outbound_sha256: String,
    masking_policy: i64,
    docs_binding_sha256: String,
    notebook_binding_sha256: String,
    document_id: String,
    source_id: String,
    linking: i64,
    written_hash: String,
    indexed_hash: Option<String>,
    journal_sha256: String,
    retained_receipt_sha256: Option<String>,
}

#[derive(Debug)]
struct Observed {
    document: String,
    source: Option<String>,
    creating: i64,
    linking: i64,
    written: Option<String>,
    indexed: Option<String>,
    docs: String,
    notebook: String,
    approval: Vec<u8>,
    journal: String,
    retained: Option<String>,
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn link(input: &Request) -> Option<&'static str> {
    if input.version != 1
        || input.part < 0
        || input.revision < 1
        || input.job_id < 1
        || input.masking_policy < 1
        || !(0..=1).contains(&input.linking)
        || input.document_id.is_empty()
        || input.source_id.is_empty()
    {
        return None;
    }
    let request_key = format!("docs-link-result:{}:{}", input.segment, input.part);
    owner_transaction(&input.archive, input.device, input.inode, |tx| {
        let row = tx.query_row(
            "SELECT p.document_id,p.source_id,p.creating,p.linking,p.written_hash,p.indexed_hash,
                    d.value,n.value,o.snapshot,journal.value,receipt.value
             FROM main.google_docs_parts p JOIN main.segments s ON s.id=p.segment_id
             JOIN main.sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
             JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             JOIN main.settings d ON d.key='docs_web_session'
             JOIN main.settings n ON n.key='notebook_id'
             JOIN main.checkpoints journal ON journal.key='docs-web:'||p.document_id
             LEFT JOIN main.checkpoints receipt ON receipt.key=?8
             WHERE p.segment_id=?1 AND s.revision=?2 AND p.part=?3 AND j.id=?4 AND j.title=?5
               AND o.sha256=?6 AND o.masking_policy=?7 AND s.state IN ('open','sealed')
               AND s.content_hash<>'' AND j.stage IN ('pending','blocked') AND j.new_source_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM main.settings cfg WHERE cfg.key='cold_archive_plan')
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                               WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND NOT EXISTS (SELECT 1 FROM main.google_docs_parts other WHERE other.source_id=?9)
               AND NOT EXISTS (SELECT 1 FROM main.source_map other
                               WHERE other.source_id=?9 AND other.segment_id!=p.segment_id)
               AND NOT EXISTS (SELECT 1 FROM main.source_receipts other
                               WHERE other.source_id=?9 AND other.segment_id!=p.segment_id)
               AND NOT EXISTS (
                   SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                   JOIN main.conversations ch ON ch.id=m.conversation_id
                   WHERE sm.segment_id=s.id AND ch.platform='chatgpt'
                     AND substr(ch.external_id,1,4)='dot:')",
            params![input.segment,input.revision,input.part,input.job_id,input.title,
                input.outbound_sha256,input.masking_policy,request_key,input.source_id],
            |r| Ok(Observed {
                document: r.get(0)?, source: r.get(1)?, creating: r.get(2)?,
                linking: r.get(3)?, written: r.get(4)?, indexed: r.get(5)?,
                docs: r.get(6)?, notebook: r.get(7)?, approval: r.get(8)?,
                journal: r.get(9)?, retained: r.get(10)?,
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
            || row.document != input.document_id
            || row.source.is_some()
            || row.creating != 0
            || row.linking != input.linking
            || row.written.as_deref() != Some(&input.written_hash)
            || row.indexed != input.indexed_hash
            || sha(row.journal.as_bytes()) != input.journal_sha256
            || row.retained.as_ref().map(|raw| sha(raw.as_bytes())) != input.retained_receipt_sha256
            || !verifies_docs_part_model(&row.journal, row.written.as_deref())
        {
            return Some(false);
        }
        let created = match row.retained {
            Some(raw) => {
                let receipt: serde_json::Value = serde_json::from_str(&raw).ok()?;
                receipt == serde_json::json!([input.document_id, input.source_id])
            }
            None => false,
        };
        if tx
            .execute(
                "UPDATE main.google_docs_parts SET source_id=?,linking=0
             WHERE segment_id=? AND part=? AND document_id=? AND source_id IS NULL
               AND creating=0 AND linking=?",
                params![
                    input.source_id,
                    input.segment,
                    input.part,
                    input.document_id,
                    input.linking
                ],
            )
            .ok()?
            != 1
        {
            return None;
        }
        tx.execute(
            "INSERT OR IGNORE INTO main.checkpoints(key,value) VALUES(?,?)",
            params![
                format!("docs-link-ownership:{}", input.source_id),
                if created { "created" } else { "discovered" }
            ],
        )
        .ok()?;
        if created {
            tx.execute(
                "INSERT OR IGNORE INTO main.registered_sources VALUES(?)",
                [&input.source_id],
            )
            .ok()?;
        }
        tx.execute("DELETE FROM main.checkpoints WHERE key=?", [&request_key])
            .ok()?;
        Some(true)
    })
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let input = read_request(fd, "/memfd:memory-finish-docs-link (deleted)")?;
    let status = link(&input)?;
    writeln!(output, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    output.flush().ok()
}
