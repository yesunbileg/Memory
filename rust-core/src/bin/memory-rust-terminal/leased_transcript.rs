//! Whole conversation projection for the ordinary Python Mem reader.

use crate::{CatalogResult, live_show, valid_id};
use rusqlite::{OptionalExtension, Transaction};
use serde::Serialize;
use std::path::Path;

const MAX_ROWS: usize = 500;
const MAX_BYTES: usize = 512 * 1024;
const UNAVAILABLE: &str = "transcript_unavailable";
const FALLBACK: &str = "transcript_requires_legacy";

#[derive(Serialize)]
struct Transcript<'a> {
    version: u8,
    conversation: &'a str,
    revision: i64,
    messages: Vec<(bool, String)>,
}

pub fn render(path: &Path, cid: &str, expected_revision: &str) -> CatalogResult<Vec<u8>> {
    let expected_revision: i64 = expected_revision.parse().map_err(|_| "invalid_arguments")?;
    if !valid_id(cid) || expected_revision < 1 {
        return Err("invalid_arguments");
    }
    live_show::inspect_leased(path, |tx| project(tx, cid, expected_revision))
}

fn project(tx: &Transaction<'_>, cid: &str, revision: i64) -> CatalogResult<Vec<u8>> {
    memory_rust_catalog::valid_archive(tx)?;
    let found: Option<i64> = tx
        .query_row(
            "SELECT revision FROM main.conversations WHERE id=?1",
            [cid],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| UNAVAILABLE)?;
    if found != Some(revision) {
        return Err(FALLBACK);
    }

    // This is the same unfiltered sequence-ordered transcript as Python Mem.
    // Do not apply the standalone terminal's kind / pagination / excerpt rules.
    let mut query = tx
        .prepare(
            "SELECT CASE WHEN role='user' THEN 1 ELSE 0 END,
                 CASE WHEN typeof(text)='text' AND length(CAST(text AS BLOB))<=?3
                      THEN text END
              FROM main.messages WHERE conversation_id=?1 ORDER BY sequence LIMIT ?2",
        )
        .map_err(|_| UNAVAILABLE)?;
    let mut rows = query
        .query(rusqlite::params![cid, MAX_ROWS + 1, MAX_BYTES])
        .map_err(|_| UNAVAILABLE)?;
    let mut response = Transcript {
        version: 1,
        conversation: cid,
        revision,
        messages: Vec::new(),
    };
    let mut bytes = 128usize;
    while let Some(row) = rows.next().map_err(|_| UNAVAILABLE)? {
        if response.messages.len() == MAX_ROWS {
            return Err(FALLBACK);
        }
        let user = row.get(0).map_err(|_| UNAVAILABLE)?;
        let body: Option<String> = row.get(1).map_err(|_| FALLBACK)?;
        let body = display_text(&body.ok_or(FALLBACK)?);
        let pair = (user, body);
        bytes += serde_json::to_vec(&pair).map_err(|_| UNAVAILABLE)?.len() + 1;
        if bytes > MAX_BYTES {
            return Err(FALLBACK);
        }
        response.messages.push(pair);
    }
    let mut output = serde_json::to_vec(&response).map_err(|_| UNAVAILABLE)?;
    output.push(b'\n');
    if output.len() > MAX_BYTES {
        return Err(FALLBACK);
    }
    Ok(output)
}

fn display_text(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                output.push('\n');
            }
            '\u{0}'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{7f}'..='\u{9f}' => {}
            _ => output.push(ch),
        }
    }
    output
}
