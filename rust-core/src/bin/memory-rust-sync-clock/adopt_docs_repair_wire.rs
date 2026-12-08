// Read-only provider proof has already been obtained; this process has no
// transport and can only CAS the exact retained local repair checkpoint.
use std::{io::Write, path::PathBuf, time::Duration};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::append_fresh_wire::{open_gate, pipe_votes};
use super::finish_cleanup_wire::{open_scoped_owner, read_request, scoped_owner_transaction};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    document_id: String,
    source_id: String,
    segment: String,
    part: i64,
    generation: i64,
    docs_binding_sha256: String,
    notebook_binding_sha256: String,
    journal_sha256: String,
    remote_sha256: String,
    remote_revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    text: String,
    repair: bool,
    repair_pending: Pending,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    before: String,
    after: String,
}

fn sha(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn run(fd: &str, gate_fd: &str, mut output: impl Write) -> Option<()> {
    let input: Request = read_request(fd, "/memfd:memory-retain-repair (deleted)")?;
    if input.version != 1
        || input.document_id.is_empty()
        || input.source_id.is_empty()
        || input.part < 0
        || input.generation < 1
        || input.remote_revision < 0
        || !digest(&input.remote_sha256)
    {
        return None;
    }
    let gate = pipe_votes(open_gate(gate_fd)?)?;
    let mut db = open_scoped_owner(&input.archive, input.device, input.inode)?;
    let mut start_generation = None;
    let status =
        scoped_owner_transaction(&mut db, &input.archive, input.device, input.inode, |tx| {
            let row: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT c.value,binding.value,notebook.value FROM main.checkpoints c
             JOIN main.google_docs_parts p ON c.key='docs-web:'||p.document_id
             JOIN main.segments s ON s.id=p.segment_id
             JOIN main.settings binding ON binding.key='docs_web_session'
             JOIN main.settings notebook ON notebook.key='notebook_id'
             WHERE p.document_id=?1 AND p.segment_id=?2 AND p.part=?3 AND s.revision=?4
               AND p.source_id=?5 AND s.state IN ('open','sealed')
               AND NOT EXISTS (SELECT 1 FROM main.settings cfg WHERE cfg.key='cold_archive_plan')
               AND NOT EXISTS (
                   SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                   JOIN main.conversations ch ON ch.id=m.conversation_id
                   WHERE sm.segment_id=s.id AND ch.platform='chatgpt'
                     AND substr(ch.external_id,1,4)='dot:')",
                    params![
                        input.document_id,
                        input.segment,
                        input.part,
                        input.generation,
                        input.source_id
                    ],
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
            if !old.repair
                || !digest(&old.repair_pending.before)
                || old.repair_pending.after != input.remote_sha256
            {
                return Some(false);
            }
            start_generation = Some(
                tx.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
                    .ok()?,
            );
            output.write_all(b"P").ok()?;
            output.flush().ok()?;
            if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'C' {
                return None;
            }
            let new = format!(
                "{{\"text\": {}, \"repair\": true, \"repair_pending\": null}}",
                serde_json::to_string(&old.text).ok()?
            );
            let changed = tx
                .execute(
                    "UPDATE main.checkpoints SET value=? WHERE key=? AND value=?",
                    params![new, format!("docs-web:{}", input.document_id), raw],
                )
                .ok()?;
            Some(changed == 1)
        })?;
    if status != "committed" {
        return None;
    }
    output.write_all(b"K").ok()?;
    output.flush().ok()?;
    if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'F' {
        return None;
    }
    let generation: i64 = db
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .ok()?;
    if Some(generation) != start_generation {
        return None;
    }
    output.write_all(b"A").ok()?;
    output.flush().ok()
}
