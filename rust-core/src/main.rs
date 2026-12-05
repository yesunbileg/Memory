#![forbid(unsafe_code)]

use rusqlite::{Connection, DatabaseName, OpenFlags};
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Write as _},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

const SCHEMA_VERSION: i64 = 3;

type CatalogResult<T> = Result<T, &'static str>;

fn reject_sidecars(path: &Path) -> CatalogResult<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match fs::symlink_metadata(Path::new(&sidecar)) {
            Ok(_) => return Err("snapshot_required"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err("archive_unavailable"),
        }
    }
    Ok(())
}

fn offline_snapshot(path: &Path) -> CatalogResult<PathBuf> {
    let path = path.canonicalize().map_err(|_| "archive_unavailable")?;
    if !path
        .metadata()
        .map_err(|_| "archive_unavailable")?
        .is_file()
    {
        return Err("archive_unavailable");
    }
    reject_sidecars(&path)?;
    let mut header = [0u8; 100];
    File::open(&path)
        .map_err(|_| "archive_unavailable")?
        .read_exact(&mut header)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                "not_memory_archive"
            } else {
                "archive_unavailable"
            }
        })?;
    if &header[..16] != b"SQLite format 3\0" {
        return Err("not_memory_archive");
    }
    // SQLite database header bytes 18/19 hold write/read pager versions.
    if header[18..=19] != [1, 1] {
        return Err("snapshot_required");
    }
    Ok(path)
}

fn snapshot_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            // Encode Unix path bytes (including non-UTF8) before adding URI options.
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    uri
}

fn valid_archive(db: &Connection) -> CatalogResult<()> {
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|_| "not_memory_archive")?;
    if version == 0 {
        return Err("not_memory_archive");
    }
    if version != SCHEMA_VERSION {
        return Err("unsupported_schema");
    }
    let tables: i64 = db
        .query_row(
            "SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name IN (
             'conversations','messages','segments','segment_messages','segment_metadata',
             'segment_parents','source_map','sync_jobs','checkpoints','settings',
             'outbound_revisions','source_receipts','legacy_job_snapshots','registered_sources')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "not_memory_archive")?;
    if tables != 14 {
        return Err("not_memory_archive");
    }
    // The current schema has no SQLite application ID. Its revision migration
    // writes a JSON string of 64 lowercase hexadecimal characters as a receipt
    // marker. Return only its shape check, never the receipt key itself.
    let marker: bool = db
        .query_row(
            r#"SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='receipt_key'
               AND typeof(value)='text' AND length(value)=66
               AND substr(value,1,1)='"' AND substr(value,-1)='"'
               AND substr(value,2,64) NOT GLOB '*[^0-9a-f]*')"#,
            [],
            |row| row.get(0),
        )
        .map_err(|_| "not_memory_archive")?;
    if !marker {
        return Err("not_memory_archive");
    }
    Ok(())
}

fn inspect(path: &Path, page: Option<PageRequest<'_>>) -> CatalogResult<Value> {
    let snapshot = offline_snapshot(path)?;
    // immutable is only appropriate because the caller supplies a detached,
    // closed backup; it avoids SQLite creating temp archive sidecars.
    let mut db = Connection::open_with_flags(
        snapshot_uri(&snapshot),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|_| "archive_unavailable")?;
    if !db
        .is_readonly(DatabaseName::Main)
        .map_err(|_| "archive_unavailable")?
    {
        return Err("archive_unavailable");
    }
    db.busy_timeout(Duration::from_millis(250))
        .map_err(|_| "archive_unavailable")?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")
        .map_err(|_| "archive_unavailable")?;
    let tx = db.transaction().map_err(|_| "archive_unavailable")?;
    valid_archive(&tx)?;
    let result = if let Some(page) = page {
        conversation_page(&tx, page)?
    } else {
        counts(&tx)?
    };
    tx.commit().map_err(|_| "archive_unavailable")?;
    reject_sidecars(&snapshot)?;
    Ok(result)
}

fn counts(db: &Connection) -> CatalogResult<Value> {
    db.query_row(
        "SELECT (SELECT count(*) FROM main.conversations),
              (SELECT count(*) FROM main.messages),
              (SELECT count(*) FROM main.segments WHERE state!='retired'),
              (SELECT count(*) FROM main.source_map),
              (SELECT count(*) FROM main.sync_jobs WHERE stage NOT IN ('done','superseded'))",
        [],
        |row| {
            Ok(json!({
                "schema_version": SCHEMA_VERSION,
                "conversations": row.get::<_, i64>(0)?,
                "messages": row.get::<_, i64>(1)?,
                "active_segments": row.get::<_, i64>(2)?,
                "mapped_sources": row.get::<_, i64>(3)?,
                "pending_jobs": row.get::<_, i64>(4)?,
            }))
        },
    )
    .map_err(|_| "not_memory_archive")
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

fn page_request(args: &[OsString]) -> Option<PageRequest<'_>> {
    let mut after = None;
    let mut limit = None;
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = args.next()?.to_str()?;
        match flag.to_str()? {
            "--after" if after.is_none() && valid_id(value) => after = Some(value),
            "--limit" if limit.is_none() => {
                if value.is_empty()
                    || value.len() > 3
                    || value.starts_with('0')
                    || !value.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return None;
                }
                limit = value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=100).contains(n));
                limit?;
            }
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
    let [flag, path, rest @ ..] = args.as_slice() else {
        eprintln!("invalid_arguments");
        return ExitCode::from(2);
    };
    if flag != "--snapshot" || path.is_empty() {
        eprintln!("invalid_arguments");
        return ExitCode::from(2);
    }
    let page = match rest {
        [] => None,
        [mode, rest @ ..] if mode == "--list" => match page_request(rest) {
            Some(page) => Some(page),
            None => {
                eprintln!("invalid_arguments");
                return ExitCode::from(2);
            }
        },
        _ => {
            eprintln!("invalid_arguments");
            return ExitCode::from(2);
        }
    };
    match inspect(Path::new(path), page) {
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
