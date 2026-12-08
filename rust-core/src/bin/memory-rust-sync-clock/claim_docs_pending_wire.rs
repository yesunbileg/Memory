// Persist one pending Docs packet before the caller may submit any editor bytes.
use std::{io::Write, path::PathBuf};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{owner_transaction, read_request};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    docs_binding_sha256: String,
    notebook_binding_sha256: String,
    document_id: String,
    segment: String,
    part: i64,
    revision: i64,
    job_id: i64,
    job_title: String,
    outbound_sha256: String,
    masking_policy: i64,
    journal_sha256: Option<String>,
    before_sha256: String,
    pending_id: String,
    pending_text: String,
    pending_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Committed {
    text: String,
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn claim(input: &Request) -> Option<&'static str> {
    if input.version != 1
        || input.part < 0
        || input.revision < 1
        || input.job_id < 1
        || input.masking_policy < 1
        || input.document_id.is_empty()
        || input.pending_id.len() != 32
        || !input
            .pending_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || sha(input.pending_text.as_bytes()) != input.pending_sha256
        || input.pending_sha256 == input.before_sha256
    {
        return None;
    }

    owner_transaction(&input.archive, input.device, input.inode, |tx| {
        let row: Option<(Option<String>, String, String, Vec<u8>)> = tx
            .query_row(
                "SELECT c.value,d.value,n.value,o.snapshot FROM main.google_docs_parts p
             JOIN main.segments s ON s.id=p.segment_id
             JOIN main.sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
             JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             JOIN main.settings d ON d.key='docs_web_session'
             JOIN main.settings n ON n.key='notebook_id'
             LEFT JOIN main.checkpoints c ON c.key='docs-web:'||p.document_id
             WHERE p.document_id=?1 AND p.segment_id=?2 AND p.part=?3 AND s.revision=?4
               AND j.id=?5 AND j.title=?6 AND o.sha256=?7 AND o.masking_policy=?8 AND j.stage IN ('pending','blocked')
               AND j.new_source_id IS NULL AND s.state IN ('open','sealed') AND s.content_hash<>''
               AND NOT EXISTS (SELECT 1 FROM main.settings cfg WHERE cfg.key='cold_archive_plan')
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                              WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND NOT EXISTS (
                   SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                   JOIN main.conversations ch ON ch.id=m.conversation_id
                   WHERE sm.segment_id=s.id AND ch.platform='chatgpt'
                     AND substr(ch.external_id,1,4)='dot:')",
                params![
                    input.document_id,
                    input.segment,
                    input.part,
                    input.revision,
                    input.job_id,
                    input.job_title,
                    input.outbound_sha256,
                    input.masking_policy
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .ok()?;
        let Some((raw, docs, notebook, outbound)) = row else {
            return Some(false);
        };

        let sha_outbound = sha(&outbound);
        if sha_outbound != input.outbound_sha256
            || input.job_title
                != format!(
                    "{}-r{}-{}.md",
                    input.segment,
                    input.revision,
                    &sha_outbound[..16]
                )
            || sha(docs.as_bytes()) != input.docs_binding_sha256
            || sha(notebook.as_bytes()) != input.notebook_binding_sha256
            || raw.as_ref().map(|v| sha(v.as_bytes())) != input.journal_sha256
        {
            return Some(false);
        }

        let before = match raw.as_ref() {
            Some(text) => serde_json::from_str::<Committed>(text).ok()?.text,
            None => String::new(),
        };
        if sha(before.as_bytes()) != input.before_sha256 {
            return Some(false);
        }

        let before_json = serde_json::to_string(&before).ok()?;
        let id_json = serde_json::to_string(&input.pending_id).ok()?;
        let after_json = serde_json::to_string(&input.pending_text).ok()?;
        // Match existing Python ensure_ascii=False bytes and key ordering.
        let new = format!(
            "{{\"text\": {before_json}, \"pending\": {{\"id\": {id_json}, \"text\": {after_json}}}}}"
        );
        let key = format!("docs-web:{}", input.document_id);
        let rows = if let Some(old) = raw {
            tx.execute(
                "UPDATE main.checkpoints SET value=? WHERE key=? AND value=?",
                params![new, key, old],
            )
        } else {
            tx.execute(
                "INSERT OR IGNORE INTO main.checkpoints VALUES(?,?)",
                params![key, new],
            )
        }
        .ok()?;
        Some(rows == 1)
    })
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let request = read_request(fd, "/memfd:memory-claim-docs (deleted)")?;
    let status = claim(&request)?;
    writeln!(output, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    output.flush().ok()
}
