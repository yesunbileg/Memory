#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
#[path = "catalog_views/live_show.rs"]
mod live_show;

#[path = "catalog_views/messages.rs"]
mod messages;

use memory_rust_catalog::{
    SCHEMA_VERSION, catalog_counts,
    storage::{detached_chronological_first_page, inspect_detached_snapshot},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    io::{self, Write as _},
    path::Path,
    process::ExitCode,
};

type CatalogResult<T> = Result<T, &'static str>;

enum View<'a> {
    Counts,
    BinaryId(PageRequest<'a>),
    Chronological(usize),
    Messages(messages::Request<'a>),
}

fn inspect(path: &Path, view: View<'_>) -> CatalogResult<Value> {
    match view {
        View::Chronological(limit) => {
            let page = detached_chronological_first_page(path, limit)?;
            let items: Vec<_> = page
                .items
                .into_iter()
                .map(|item| {
                    json!({
                        "id": item.id,
                        "epoch_seconds": item.epoch_seconds,
                        "message_count": item.message_count,
                        "revision": item.revision,
                    })
                })
                .collect();
            Ok(json!({
                "schema_version": SCHEMA_VERSION,
                "page_version": 1,
                "items": items,
                "has_more": page.has_more,
            }))
        }
        View::BinaryId(page) => inspect_detached_snapshot(path, |tx| conversation_page(tx, page)),
        View::Messages(page) => inspect_detached_snapshot(path, |tx| messages::page(tx, page)),
        View::Counts => inspect_detached_snapshot(path, |tx| {
            let stats = catalog_counts(tx)?;
            Ok(json!({
                "schema_version": stats.schema_version,
                "conversations": stats.conversations,
                "messages": stats.messages,
                "active_segments": stats.active_segments,
                "mapped_sources": stats.mapped_sources,
                "pending_jobs": stats.pending_jobs,
            }))
        }),
    }
}

struct PageRequest<'a> {
    after: &'a str,
    limit: usize,
}

fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 19
        && matches!(
            &bytes[..3],
            b"CG-" | b"CL-" | b"CX-" | b"CV-" | b"GM-" | b"OC-"
        )
        && bytes[3..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
}

fn parse_limit(value: &str) -> Option<usize> {
    if value.is_empty()
        || value.len() > 3
        || value.starts_with('0')
        || !value.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    value
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=100).contains(n))
}

fn page_request(args: &[OsString]) -> Option<PageRequest<'_>> {
    let mut after = None;
    let mut limit = None;
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = args.next()?.to_str()?;
        match flag.to_str()? {
            "--after" if after.is_none() && valid_id(value) => after = Some(value),
            "--limit" if limit.is_none() => limit = Some(parse_limit(value)?),
            _ => return None,
        }
    }
    Some(PageRequest {
        after: after.unwrap_or(""),
        limit: limit.unwrap_or(50),
    })
}

fn conversation_page(db: &Connection, page: PageRequest<'_>) -> CatalogResult<Value> {
    let mut stmt = db
        .prepare(
            "SELECT c.id,
                CASE WHEN c.platform IN ('chatgpt','claude','codex','gemini','opencode')
                    THEN c.platform ELSE 'other' END,
                strftime('%Y-%m-%dT%H:%M:%fZ', c.created_at),
                strftime('%Y-%m-%dT%H:%M:%fZ', c.updated_at),
                (SELECT count(*) FROM main.messages m WHERE m.conversation_id=c.id)
             FROM main.conversations c
             WHERE c.id COLLATE BINARY > ?1
             ORDER BY c.id COLLATE BINARY
             LIMIT ?2",
        )
        .map_err(|_| "not_memory_archive")?;
    let mut rows = stmt
        .query(rusqlite::params![page.after, page.limit as u32 + 1])
        .map_err(|_| "not_memory_archive")?;
    let mut items = Vec::with_capacity(page.limit);
    let mut last_id = None;
    let mut next_after = None;
    while let Some(row) = rows.next().map_err(|_| "not_memory_archive")? {
        let id: String = row.get(0).map_err(|_| "not_memory_archive")?;
        if !valid_id(&id) {
            return Err("not_memory_archive");
        }
        if items.len() == page.limit {
            next_after = last_id;
            break;
        }
        items.push(json!({
            "id": id,
            "platform": row.get::<_, String>(1).map_err(|_| "not_memory_archive")?,
            "created_at": row.get::<_, Option<String>>(2).map_err(|_| "not_memory_archive")?,
            "updated_at": row.get::<_, Option<String>>(3).map_err(|_| "not_memory_archive")?,
            "message_count": row.get::<_, i64>(4).map_err(|_| "not_memory_archive")?,
        }));
        last_id = Some(id);
    }
    Ok(json!({
        "page_version": 1,
        "schema_version": SCHEMA_VERSION,
        "items": items,
        "next_after": next_after,
    }))
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [mode, id, archive, path] = args.as_slice() {
        if mode == "--live-show" && archive == "--archive" && !path.is_empty() {
            return match id.to_str() {
                Some(id) => emit_live(inspect_live(Path::new(path), id)),
                None => {
                    eprintln!("invalid_arguments");
                    ExitCode::from(2)
                }
            };
        }
    }
    let [flag, path, rest @ ..] = args.as_slice() else {
        eprintln!("invalid_arguments");
        return ExitCode::from(2);
    };
    if flag != "--snapshot" || path.is_empty() {
        eprintln!("invalid_arguments");
        return ExitCode::from(2);
    }
    let view = match rest {
        [] => Some(View::Counts),
        [mode, rest @ ..] if mode == "--list" => page_request(rest).map(View::BinaryId),
        [mode, rest @ ..] if mode == "--messages" => messages::request(rest).map(View::Messages),
        [mode] if mode == "--chronological" => Some(View::Chronological(50)),
        [mode, arg, value] if mode == "--chronological" && arg == "--limit" => value
            .to_str()
            .and_then(parse_limit)
            .map(View::Chronological),
        _ => None,
    };
    let Some(view) = view else {
        eprintln!("invalid_arguments");
        return ExitCode::from(2);
    };
    match inspect(Path::new(path), view) {
        Ok(value) => {
            if writeln!(io::stdout().lock(), "{value}").is_err() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(code) => {
            eprintln!("{code}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
fn inspect_live(path: &Path, id: &str) -> CatalogResult<Value> {
    live_show::inspect(path, id, false, memory_rust_catalog::show::live_show)
}

#[cfg(not(target_os = "linux"))]
fn inspect_live(_path: &Path, _id: &str) -> CatalogResult<Value> {
    Err("live_show_platform_unavailable")
}

fn emit_live(result: CatalogResult<Value>) -> ExitCode {
    match result {
        Ok(value) => {
            // Do not start producing stdout before complete validation and
            // serialization. A failed pipe write is not a result receipt.
            let Ok(mut output) = serde_json::to_vec(&value) else {
                eprintln!("invalid_result");
                return ExitCode::FAILURE;
            };
            output.push(b'\n');
            if io::stdout().lock().write_all(&output).is_err() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(code) => {
            eprintln!("{code}");
            ExitCode::FAILURE
        }
    }
}
