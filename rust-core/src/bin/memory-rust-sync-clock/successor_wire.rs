//! Local successor preparation; this writer has no provider capability.
use std::{io::Write, path::PathBuf};

use rusqlite::{OptionalExtension, Transaction};
use serde::Deserialize;

use super::finish_cleanup_wire::{owner_transaction, read_request};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    archive: PathBuf,
    device: u64,
    inode: u64,
    binding: [Option<String>; 4],
}

const KEYS: [&str; 4] = [
    "notebook_id",
    "archive_instance_id",
    "notebook_identity",
    "storage_path",
];

fn prepare(tx: &Transaction<'_>, binding: &[Option<String>; 4]) -> Option<bool> {
    if binding[1].as_ref().is_none_or(String::is_empty) {
        return Some(false);
    }
    for (key, expected) in KEYS.into_iter().zip(binding) {
        let found: Option<String> = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .ok()?;
        if &found != expected {
            return Some(false);
        }
    }
    let excluded: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings
             WHERE key IN ('docs_web_session','cold_archive_plan','cold_archive_enabled'))
          OR EXISTS(SELECT 1 FROM main.sqlite_schema
             WHERE name IN ('google_docs_parts','google_docs_publications'))
          OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')
          OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')",
            [],
            |row| row.get(0),
        )
        .ok()?;
    if excluded {
        return Some(false);
    }
    tx.execute(
        "WITH RECURSIVE held(id) AS (
             SELECT j.segment_id FROM main.sync_jobs j
             WHERE j.stage IN ('uploading','uncertain','processing','registered','ready')
               AND NOT EXISTS(SELECT 1 FROM main.outbound_revisions o
                     WHERE o.segment_id=j.segment_id AND o.revision=j.revision AND o.masking_policy=3)
             UNION
             SELECT p.segment_id FROM main.segment_parents p JOIN held h ON p.parent_id=h.id
         )
         UPDATE main.segments AS s SET revision=CASE
             WHEN typeof(revision)='integer' AND revision<9223372036854775807 THEN revision+1
             ELSE NULL END
         WHERE s.state!='retired' AND s.id NOT IN (SELECT id FROM held)
           AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
               JOIN main.messages m ON m.id=sm.message_id
               JOIN main.conversations c ON c.id=m.conversation_id
               WHERE sm.segment_id=s.id AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
           AND NOT EXISTS(SELECT 1 FROM main.sync_jobs j WHERE j.segment_id=s.id AND j.stage='missing')
           AND EXISTS(SELECT 1 FROM main.source_map sm
               WHERE sm.segment_id=s.id AND sm.revision=s.revision
                 AND NOT EXISTS(SELECT 1 FROM main.source_receipts r
                           WHERE r.source_id=sm.source_id AND r.masking_policy=3))",
        [],
    ).ok()?;
    Some(true)
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let request: Request = read_request(fd, "/memfd:memory-sync-successor (deleted)")?;
    let status = owner_transaction(&request.archive, request.device, request.inode, |tx| {
        prepare(tx, &request.binding)
    })?;
    writeln!(output, "memory-sync-successor-v1 {status}").ok()?;
    output.flush().ok()
}
