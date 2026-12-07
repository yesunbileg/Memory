//! Local Google Docs cutover and bounded legacy mode normalization. Authentication remains with the caller;
//! this owner neither contacts providers nor receives credentials.
use std::{io::Write, path::PathBuf};

use rusqlite::{OptionalExtension, Transaction};
use serde::Deserialize;

use super::finish_cleanup_wire::{owner_transaction, read_request};

const SETTINGS: [&str; 5] = [
    "notebook_id",
    "archive_instance_id",
    "notebook_identity",
    "storage_path",
    "docs_web_session",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    binding: [Option<String>; 5],
}

fn nonempty_json_string(value: Option<&str>) -> bool {
    value
        .and_then(|raw| serde_json::from_str::<String>(raw).ok())
        .is_some_and(|value| !value.is_empty())
}

fn apply(tx: &Transaction<'_>, request: &Request, result: &mut &'static str) -> Option<bool> {
    for (key, expected) in SETTINGS.into_iter().zip(&request.binding) {
        let observed: Option<String> = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .ok()?;
        if observed.as_ref() != expected.as_ref() {
            return Some(false);
        }
    }
    let occupied: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                          WHERE name IN ('google_docs_parts','google_docs_publications'))
             OR EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_plan')
             OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')
             OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')",
            [],
            |row| row.get(0),
        )
        .ok()?;
    let normalize = request.version == 2;
    if normalize {
        let admitted: bool = tx
            .query_row(
                "SELECT (SELECT COUNT(*) FROM main.sqlite_schema WHERE type='table'
                       AND name IN ('google_docs_parts','google_docs_publications')) = 2
                AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_plan')",
                [],
                |row| row.get(0),
            )
            .ok()?;
        if !admitted {
            return Some(false);
        }
    } else if occupied {
        return Some(false);
    }
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sync_jobs
            WHERE stage IN ('uploading','uncertain')
               OR (stage='superseded' AND failure_phase='google_docs_cutover'
                   AND new_source_id IS NULL)
               OR (stage IN ('pending','blocked') AND
                   (prior_source_ids IS NOT NULL OR new_source_id IS NOT NULL)))",
            [],
            |row| row.get::<_, bool>(0),
        )
        .ok()?
    {
        *result = "uncertain";
        return Some(false);
    }
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sync_jobs
            WHERE stage IN ('registered','processing','ready','cleanup'))",
            [],
            |row| row.get::<_, bool>(0),
        )
        .ok()?
    {
        *result = "in-progress";
        return Some(false);
    }
    if normalize {
        return Some(
            tx.execute(
                "UPDATE main.settings SET value=?1 WHERE key='docs_web_session' AND value=?2",
                rusqlite::params!["\"background\"", request.binding[4].as_deref()?],
            )
            .ok()?
                == 1,
        );
    }
    tx.execute_batch(
        "CREATE TABLE main.google_docs_parts (
            segment_id TEXT NOT NULL REFERENCES segments(id), part INTEGER NOT NULL,
            document_id TEXT UNIQUE, source_id TEXT UNIQUE,
            creating INTEGER NOT NULL DEFAULT 0, linking INTEGER NOT NULL DEFAULT 0,
            written_hash TEXT, indexed_hash TEXT,
            PRIMARY KEY(segment_id, part));
        CREATE TABLE main.google_docs_publications (
            segment_id TEXT PRIMARY KEY REFERENCES segments(id),
            ready_revision INTEGER, updating INTEGER NOT NULL DEFAULT 0,
            part_count INTEGER NOT NULL DEFAULT 0);
        UPDATE main.segments SET revision=CASE
            WHEN typeof(revision)='integer' AND revision<9223372036854775807 THEN revision+1
            ELSE NULL END WHERE state!='retired'
            AND EXISTS (SELECT 1 FROM main.source_map sm WHERE sm.segment_id=segments.id)
            AND NOT EXISTS (SELECT 1 FROM main.sync_jobs j WHERE j.segment_id=segments.id
                AND j.stage='missing');
        INSERT INTO main.settings(key,value) VALUES('docs_web_session','\"background\"');",
    )
    .ok()?;
    Some(true)
}

pub(super) fn run(fd: &str, version: u8, mut output: impl Write) -> Option<()> {
    let request: Request = read_request(fd, "/memfd:memory-docs-enable (deleted)")?;
    let valid_mode = match version {
        1 => request.binding[4].is_none(),
        2 => request.binding[4]
            .as_deref()
            .and_then(|raw| serde_json::from_str::<i64>(raw).ok())
            .is_some_and(|value| value > 0),
        _ => false,
    };
    if request.version != version
        || !nonempty_json_string(request.binding[0].as_deref())
        || !nonempty_json_string(request.binding[1].as_deref())
        || !valid_mode
    {
        return None;
    }
    let mut refusal = "conflict";
    let status = owner_transaction(&request.archive, request.device, request.inode, |tx| {
        apply(tx, &request, &mut refusal)
    })?;
    let result = if status == "conflict" {
        refusal
    } else {
        status
    };
    writeln!(output, "{{\"version\":{version},\"status\":\"{result}\"}}").ok()?;
    output.flush().ok()
}
