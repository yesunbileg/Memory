// Commits the local adoption of a positively observed Docs save. No provider
// operation is available to this worker; a negative observation cannot adopt.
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
    pending_id: String,
    journal_sha256: String,
    before_sha256: String,
    remote_sha256: String,
    remote_revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    text: String,
    pending: Pending,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    id: String,
    text: String,
}

fn sha(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn confirm(input: &Request) -> Option<&'static str> {
    if input.version != 1
        || input.part < 0
        || input.revision < 1
        || input.remote_revision < 0
        || input.document_id.is_empty()
        || input.pending_id.is_empty()
        || input.pending_id.len() > 128
    {
        return None;
    }
    owner_transaction(&input.archive, input.device, input.inode, |tx| {
        let row: Option<(String, String, String)> = tx
            .query_row(
                "SELECT c.value,binding.value,notebook.value FROM main.checkpoints c
             JOIN main.google_docs_parts p ON c.key='docs-web:'||p.document_id
             JOIN main.segments s ON s.id=p.segment_id
             JOIN main.settings binding ON binding.key='docs_web_session'
             JOIN main.settings notebook ON notebook.key='notebook_id'
             WHERE p.document_id=?1 AND p.segment_id=?2 AND p.part=?3 AND s.revision=?4
               AND s.state IN ('open','sealed')
               AND NOT EXISTS (SELECT 1 FROM main.settings cfg WHERE cfg.key='cold_archive_plan')
               AND NOT EXISTS (
                   SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                   JOIN main.conversations ch ON ch.id=m.conversation_id
                   WHERE sm.segment_id=s.id AND ch.platform='chatgpt'
                     AND substr(ch.external_id,1,4)='dot:')",
                params![input.document_id, input.segment, input.part, input.revision],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .ok()?;
        let Some((raw, binding, notebook)) = row else {
            return Some(false);
        };
        if sha(&raw) != input.journal_sha256
            || sha(&binding) != input.docs_binding_sha256
            || sha(&notebook) != input.notebook_binding_sha256
        {
            return Some(false);
        }
        let old: Record = serde_json::from_str(&raw).ok()?;
        if old.pending.id != input.pending_id
            || sha(&old.text) != input.before_sha256
            || sha(&old.pending.text) != input.remote_sha256
        {
            return Some(false);
        }

        // Match Python's single-member ensure_ascii=False JSON exactly.
        let new = format!(
            "{{\"text\": {}}}",
            serde_json::to_string(&old.pending.text).ok()?
        );
        let changed = tx
            .execute(
                "UPDATE main.checkpoints SET value=? WHERE key=? AND value=?",
                params![new, format!("docs-web:{}", input.document_id), raw],
            )
            .ok()?;
        Some(changed == 1)
    })
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let input = read_request(fd, "/memfd:memory-confirm-docs (deleted)")?;
    let status = confirm(&input)?;
    writeln!(output, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    output.flush().ok()
}
