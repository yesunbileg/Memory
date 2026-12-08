// Own one ordinary readiness-wait journal mutation, never provider access.
use std::{io::Write, path::PathBuf, time::Duration};

use rusqlite::params;
use serde::Deserialize;

use super::append_fresh_wire::{binding_matches, open_gate, pipe_votes};
use super::finish_cleanup_wire::{open_scoped_owner, read_request, scoped_owner_transaction};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    binding: [Option<String>; 5],
    job: i64,
    segment: String,
    revision: i64,
    title: String,
    source: String,
}

pub(super) fn run(packet: &str, gate: &str, mut out: impl Write) -> Option<()> {
    let r: Request = read_request(packet, "/memfd:memory-checkpoint-wait (deleted)")?;
    if r.version != 1 || r.job < 1 || r.revision < 1 || r.source.is_empty() {
        return None;
    }
    let gate = pipe_votes(open_gate(gate)?)?;
    let mut db = open_scoped_owner(&r.archive, r.device, r.inode)?;
    let mut start_generation = None;
    let status = scoped_owner_transaction(&mut db, &r.archive, r.device, r.inode, |tx| {
        if !binding_matches(tx, &r.binding)? {
            return Some(false);
        }
        start_generation = Some(
            tx.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
                .ok()?,
        );
        out.write_all(b"P").ok()?;
        out.flush().ok()?;
        // Python checks its original generation while we hold SQLite's write lock.
        if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'C' {
            return None;
        }
        let n = tx.execute(
            "UPDATE main.sync_jobs AS j SET stage='processing', failure_phase='readiness'
             WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=?
             AND j.new_source_id=? AND j.old_source_ids='[]'
             AND j.stage='registered' AND j.failure_phase IS NULL
             AND EXISTS(SELECT 1 FROM main.segments s
                JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=s.revision
                WHERE s.id=j.segment_id AND s.revision=j.revision AND s.state IN ('open','sealed')
                AND s.content_hash<>'' AND o.masking_policy=3 AND length(o.sha256)=64
                AND j.title=s.id||'-r'||j.revision||'-'||substr(o.sha256,1,16)||'.md')
             AND EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=j.new_source_id)
             AND NOT EXISTS(SELECT 1 FROM main.sync_jobs
                WHERE (new_source_id=j.new_source_id AND id!=j.id)
                   OR (segment_id=j.segment_id AND stage='missing'))
             AND NOT EXISTS(SELECT 1 FROM main.source_map
                WHERE source_id=j.new_source_id OR segment_id=j.segment_id)
             AND NOT EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=j.new_source_id)
             AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key IN
                ('markdown-attempt-binding:'||j.id,'source-adoption:'||j.new_source_id,
                 'docs-link-ownership:'||j.new_source_id))
             AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_plan')
             AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                JOIN main.messages m ON m.id=sm.message_id JOIN main.conversations c ON c.id=m.conversation_id
                WHERE sm.segment_id=j.segment_id AND c.platform='chatgpt'
                AND substr(c.external_id,1,4)='dot:')",
            params![r.job,r.segment,r.revision,r.title,r.source],
        ).ok()?;
        Some(n == 1)
    })?;
    if status != "committed" {
        return None;
    }
    out.write_all(b"K").ok()?;
    out.flush().ok()?;
    if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'F' {
        return None;
    }
    // Causally after Python sampled its new generation. A write from THIS
    // connection does not change its data_version; any external commit does.
    let generation: i64 = db
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .ok()?;
    if Some(generation) != start_generation {
        return None;
    }
    out.write_all(b"A").ok()?;
    out.flush().ok()
}
