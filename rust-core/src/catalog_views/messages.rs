//! Bounded keyset paging on a caller-validated closed backup.

use crate::{CatalogResult, SCHEMA_VERSION, parse_limit, valid_id};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::ffi::OsString;

const MAX_BYTES: usize = 256 * 1024;

pub struct Request<'a> {
    chat: &'a str,
    after: i64,
    limit: usize,
    include_body: bool,
}

pub fn request(args: &[OsString]) -> Option<Request<'_>> {
    let (chat, rest) = args.split_first()?;
    let chat = chat.to_str().filter(|value| valid_id(value))?;
    let (mut after, mut limit, mut include_body) = (None, None, false);
    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        match flag.to_str()? {
            "--after-sequence" if after.is_none() => {
                let value = flags.next()?.to_str()?;
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                after = Some(value.parse::<i64>().ok()?);
            }
            "--limit" if limit.is_none() => limit = Some(parse_limit(flags.next()?.to_str()?)?),
            "--include-body" if !include_body => include_body = true,
            _ => return None,
        }
    }
    Some(Request {
        chat,
        after: after.unwrap_or(0),
        limit: limit.unwrap_or(50),
        include_body,
    })
}

pub fn page(db: &Connection, request: Request<'_>) -> CatalogResult<Value> {
    page_with_prefix(db, request, None)
}

/// Only used inside the admitted local terminal. External message pages keep
/// the previous all-or-nothing body protocol.
#[allow(dead_code)] // This source is also included by the standalone catalog.
pub(crate) fn prefix_page(
    db: &Connection,
    request: Request<'_>,
    chars: usize,
    max_body_bytes: usize,
) -> CatalogResult<Value> {
    page_with_prefix(db, request, Some((chars as i64, max_body_bytes as i64)))
}

fn page_with_prefix(
    db: &Connection,
    request: Request<'_>,
    prefix: Option<(i64, i64)>,
) -> CatalogResult<Value> {
    let invalid = |_| "not_memory_archive";
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.conversations WHERE id=?1)",
            [request.chat],
            |row| row.get(0),
        )
        .map_err(invalid)?;
    if !exists {
        return Err("chat_missing");
    }
    // Existing UNIQUE(conversation_id,sequence) provides the bounded index
    // lookup. CASE guards loading oversized values from SQLite into Rust.
    let mut statement = db
        .prepare(
            "SELECT CASE WHEN length(id)=64 THEN id END, sequence,
                    CASE WHEN role IN ('user','assistant') THEN role END,
                    CASE WHEN kind IN ('text','progress','thinking_summary') THEN kind END,
                    CASE WHEN ?4 THEN
                       CASE WHEN ?6 IS NOT NULL THEN
                                  CASE WHEN typeof(text)='text' AND instr(text,char(0))=0
                                         AND length(CAST(text AS BLOB))<=?7
                                    THEN substr(text, 1, ?6) END
                            WHEN length(CAST(text AS BLOB))<=?5 THEN text END
                    END,
                    CASE WHEN ?6 IS NOT NULL THEN length(text) END
              FROM main.messages WHERE conversation_id=?1 AND sequence>?2
              ORDER BY sequence LIMIT ?3",
        )
        .map_err(invalid)?;
    let mut rows = statement
        .query(params![
            request.chat,
            request.after,
            request.limit as u32 + 1,
            request.include_body,
            MAX_BYTES,
            prefix.map(|(chars, _)| chars),
            prefix.map(|(_, bytes)| bytes),
        ])
        .map_err(invalid)?;
    let (mut items, mut last, mut next) = (Vec::with_capacity(request.limit), None, None);
    let mut bytes = 512; // Bound the outer JSON envelope and newline too.
    while let Some(row) = rows.next().map_err(invalid)? {
        if items.len() == request.limit {
            next = last;
            break;
        }
        let id: String = row.get(0).map_err(invalid)?;
        let sequence: i64 = row.get(1).map_err(invalid)?;
        let role: String = row.get(2).map_err(invalid)?;
        let kind: String = row.get(3).map_err(invalid)?;
        if !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || sequence <= last.unwrap_or(request.after)
        {
            return Err("not_memory_archive");
        }
        let mut item = json!({"id":id,"sequence":sequence,"role":role,"kind":kind});
        if request.include_body {
            let body: Option<String> = row.get(4).map_err(invalid)?;
            let Some(body) = body else {
                if items.is_empty() {
                    return Err("message_page_too_large");
                }
                next = last;
                break;
            };
            item["text"] = Value::String(body);
            if prefix.is_some() {
                item["body_chars"] = Value::from(row.get::<_, i64>(5).map_err(invalid)?);
            }
        }
        bytes += item.to_string().len() + 1;
        if bytes > MAX_BYTES {
            if items.is_empty() {
                return Err("message_page_too_large");
            }
            next = last;
            break;
        }
        items.push(item);
        last = Some(sequence);
    }
    Ok(json!({
        "page_version":1,
        "schema_version":SCHEMA_VERSION,
        "conversation_id":request.chat,
        "includes_body":request.include_body,
        "items":items,
        "next_after_sequence":next,
    }))
}
