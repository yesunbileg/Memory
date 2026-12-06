// Persist a candidate Drive ID and an independently confirmed title as two
// separate local commits. Browser navigation and mutation are caller-owned.
use std::{io::Write, path::PathBuf};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{owner_transaction, read_request};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Candidate,
    ConfirmedTitle,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    phase: Phase,
    segment: String,
    revision: i64,
    part: i64,
    job_id: i64,
    title: String,
    outbound_sha256: String,
    masking_policy: i64,
    docs_binding_sha256: String,
    notebook_binding_sha256: String,
    creation_title_sha256: String,
    document_id: String,
    verified_title: Option<String>,
}

struct Current {
    document: Option<String>,
    source: Option<String>,
    creating: i64,
    linking: i64,
    docs: String,
    notebook: String,
    approval: Vec<u8>,
    name: String,
    instance: String,
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn finish(input: &Request) -> Option<&'static str> {
    if input.version != 1
        || input.part < 0
        || input.revision < 1
        || input.job_id < 1
        || input.masking_policy < 1
        || input.document_id.is_empty()
        || input.document_id.len() > 150
        || !input
            .document_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let number = input.segment.strip_prefix("SEG-")?;
    if number.len() < 3 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let title = format!("Docs {}.{}", number, input.part.checked_add(1)?);
    let has_expected_title = match input.phase {
        Phase::Candidate => input.verified_title.is_none(),
        Phase::ConfirmedTitle => input.verified_title.as_ref() == Some(&title),
    };
    if !has_expected_title {
        return None;
    }

    owner_transaction(&input.archive, input.device, input.inode, |tx| {
        let current = tx.query_row(
            "SELECT p.document_id,p.source_id,p.creating,p.linking,
                    d.value,n.value,o.snapshot,creation.value,instance.value
             FROM main.google_docs_parts p JOIN main.segments s ON s.id=p.segment_id
             JOIN main.sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
             JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             JOIN main.settings d ON d.key='docs_web_session'
             JOIN main.settings n ON n.key='notebook_id'
             JOIN main.settings instance ON instance.key='archive_instance_id'
             JOIN main.checkpoints creation ON creation.key='docs-create-name:'||p.segment_id||':'||p.part
             WHERE p.segment_id=?1 AND s.revision=?2 AND p.part=?3 AND j.id=?4 AND j.title=?5
               AND o.sha256=?6 AND o.masking_policy=?7 AND s.state IN ('open','sealed')
               AND s.content_hash<>'' AND j.stage IN ('pending','blocked') AND j.new_source_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM main.settings cfg WHERE cfg.key='cold_archive_plan')
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                               WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND NOT EXISTS (
                   SELECT 1 FROM main.google_docs_parts other WHERE other.document_id=?8
                     AND (other.segment_id!=p.segment_id OR other.part!=p.part))
               AND NOT EXISTS (
                   SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                   JOIN main.conversations c ON c.id=m.conversation_id
                   WHERE sm.segment_id=s.id AND c.platform='chatgpt'
                     AND substr(c.external_id,1,4)='dot:')",
            params![input.segment,input.revision,input.part,input.job_id,input.title,
                input.outbound_sha256,input.masking_policy,input.document_id],
            |row| Ok(Current {
                document: row.get(0)?, source: row.get(1)?, creating: row.get(2)?,
                linking: row.get(3)?, docs: row.get(4)?, notebook: row.get(5)?,
                approval: row.get(6)?, name: row.get(7)?, instance: row.get(8)?,
            }),
        ).optional().ok()?;
        let Some(row) = current else {
            return Some(false);
        };
        let digest = sha(&row.approval);
        let instance = serde_json::from_str::<String>(&row.instance).ok()?;
        if instance.len() != 32
            || !instance
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Some(false);
        }
        let reserved = format!("{title} · {}", &instance[..12]);
        if row.source.is_some()
            || row.creating != 1
            || row.linking != 0
            || digest != input.outbound_sha256
            || input.title != format!("{}-r{}-{}.md", input.segment, input.revision, &digest[..16])
            || sha(row.docs.as_bytes()) != input.docs_binding_sha256
            || sha(row.notebook.as_bytes()) != input.notebook_binding_sha256
            || sha(row.name.as_bytes()) != input.creation_title_sha256
            || serde_json::from_str::<String>(&row.name).ok()? != reserved
        {
            return Some(false);
        }
        let changed = match input.phase {
            Phase::Candidate if row.document.is_none() => tx.execute(
                "UPDATE main.google_docs_parts SET document_id=? WHERE segment_id=? AND part=?
                 AND creating=1 AND linking=0 AND document_id IS NULL AND source_id IS NULL",
                params![input.document_id, input.segment, input.part],
            ),
            Phase::ConfirmedTitle if row.document.as_ref() == Some(&input.document_id) => tx
                .execute(
                    "UPDATE main.google_docs_parts SET creating=0 WHERE segment_id=? AND part=?
                 AND creating=1 AND linking=0 AND document_id=? AND source_id IS NULL",
                    params![input.segment, input.part, input.document_id],
                ),
            _ => return Some(false),
        }
        .ok()?;
        Some(changed == 1)
    })
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let input = read_request(fd, "/memfd:memory-finish-docs-create (deleted)")?;
    let status = finish(&input)?;
    writeln!(output, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    output.flush().ok()
}
