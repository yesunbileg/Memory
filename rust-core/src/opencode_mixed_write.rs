//! Exact selected modern JSON unit in an ordinary mixed directory.
//! No discovery, explicit-file, legacy-writer, or SQLite-donor authority.
use super::{
    DetachedImportError, Result, apply_exact_prepared_rows,
    codex_first_rollout::{check_archive_path, private_ancestors, sealed_archive_packet},
    matched_conversation, matched_prefix, model_bytes, offline_state,
    opencode_configured_local::verify_canonical_schema,
    opencode_directory_select::run_private_directory_select,
    opencode_json_decode::run_private_decode,
    opencode_json_rollout::{graph_image, name},
    prepare_packet, require_no_alternate, storage, write_settings,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use rustix::process::geteuid;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
const MAX_SELECTION: usize = 8192;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    root: PathBuf,
    source: PathBuf,
    selection: Vec<String>,
    selection_fd: String,
    decode_fd: String,
    fingerprint: String,
    content_sha256: String,
    previous: Option<String>,
    archive_id: Option<String>,
}

fn hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn reply(status: &str) -> Value {
    json!({"version": 1, "status": status})
}

fn private_root(root: &Path) -> Result<(u64, u64, i64, i64, i64, i64)> {
    if !root.is_absolute() || root.canonicalize().map_err(|_| NO)? != root {
        return Err(NO);
    }
    private_ancestors(root)?;
    let meta = fs::symlink_metadata(root).map_err(|_| NO)?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o7777 != 0o700 {
        return Err(NO);
    }
    Ok((
        meta.dev(),
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

fn receipt(fd: &str, packet_name: &str, expected: &Value) -> Result<()> {
    let wire = sealed_archive_packet(fd, packet_name)?;
    let got: Value = serde_json::from_slice(&wire).map_err(|_| NO)?;
    if &got != expected {
        return Err(NO);
    }
    Ok(())
}

fn selection_matches(request: &Request) -> Result<bool> {
    private_root(&request.root)?;
    receipt(
        &request.selection_fd,
        "memory-opencode-directory-select",
        &json!({"version":1,"root":request.root}),
    )?;
    let selected = run_private_directory_select(&request.selection_fd).map_err(|_| NO)?;
    Ok(selected == json!({"version":1,"paths":request.selection}))
}

fn source_matches(request: &Request) -> Result<bool> {
    let current = graph_image(&request.source, |_, _| Ok(()))?;
    Ok(current.0 == request.fingerprint && current.1 == request.content_sha256)
}

fn worker(fd: &str) -> Result<Value> {
    let raw = sealed_archive_packet(fd, "memory-opencode-mixed-write")?;
    let request: Request = serde_json::from_slice(&raw).map_err(|_| NO)?;
    if request.version != 1
        || !hash(&request.fingerprint)
        || !hash(&request.content_sha256)
        || request.previous.as_deref().is_some_and(|s| !hash(s))
        || request.previous.as_ref() == Some(&request.fingerprint)
        || request.selection.is_empty()
        || request.selection.len() > MAX_SELECTION
        || request.selection_fd == request.decode_fd
        || request.selection_fd == fd
        || request.decode_fd == fd
    {
        return Err(NO);
    }
    let relative = request.source.strip_prefix(&request.root).map_err(|_| NO)?;
    let parts: Vec<_> = relative.components().map(|p| p.as_os_str()).collect();
    if parts.len() != 4 || parts[0] != "storage" || parts[1] != "session" {
        return Err(NO);
    }
    let relative = relative.to_str().ok_or(NO)?;
    let source_id = name(&request.source, "ses_")?;
    // Only a mixed selection with at least one selected legacy unit. The
    // selector owns ordering and duplicate precedence; never promote a donor.
    if !request.selection.iter().any(|p| p == relative)
        || !request.selection.iter().any(|p| {
            let parts: Vec<_> = Path::new(p).components().map(|p| p.as_os_str()).collect();
            parts.len() == 6
                && parts[0] == "project"
                && parts[2] == "storage"
                && parts[3] == "session"
                && parts[4] == "info"
        })
    {
        return Err(NO);
    }
    let key = format!(
        "opencode:local:{}:{relative}",
        request.root.to_str().ok_or(NO)?
    );
    if key.len() > 16384 {
        return Err(NO);
    }
    let guard = || check_archive_path(&request.archive, (request.device, request.inode));
    guard()?;
    let root_at_start = match private_root(&request.root) {
        Ok(value) => value,
        Err(_) => return Ok(reply("source_changed")),
    };
    if !selection_matches(&request).unwrap_or(false) || !source_matches(&request).unwrap_or(false) {
        return Ok(reply("source_changed"));
    }
    // Bind the sealed decoder input to this exact source and content witness;
    // the native decoder independently reads the captured graph again. No
    // caller-supplied normalized rows are accepted by the archive worker.
    receipt(
        &request.decode_fd,
        "memory-opencode-decode-packet",
        &json!({
            "version":1,"source":request.source,"fingerprint":request.fingerprint,
            "content_sha256":request.content_sha256,"sqlite_donor":false
        }),
    )?;
    let decoded = match run_private_decode(&request.decode_fd) {
        Ok(value) => value,
        Err(_) => return Ok(reply("source_changed")),
    };
    if decoded.get("version") != Some(&json!(1)) {
        return Err(NO);
    }
    let normalized = decoded
        .get("normalized")
        .and_then(Value::as_array)
        .ok_or(NO)?;
    let records = match prepare_packet(normalized) {
        Ok(value) => value,
        Err(DetachedImportError::RequiresReconciliation | DetachedImportError::InvalidInput(_)) => {
            return Ok(reply("portable"));
        }
        Err(error) => return Err(error),
    };
    let [c] = records.as_slice() else {
        return Err(NO);
    };
    if c.platform != "opencode"
        || c.account != "local"
        || c.external_id != source_id
        || c.messages.is_empty()
    {
        return Err(NO);
    }
    let mut owner = Connection::open_with_flags(
        &request.archive,
        OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .map_err(storage)?;
    owner
        .busy_timeout(Duration::from_millis(250))
        .map_err(storage)?;
    owner
        .execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .map_err(storage)?;
    write_settings(&owner, "wal")?;
    let tx = owner
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    let finish = |tx: rusqlite::Transaction<'_>, status: &str| -> Result<Value> {
        tx.rollback().map_err(storage)?;
        guard()?;
        Ok(reply(status))
    };
    match offline_state(&tx) {
        Ok(()) => {}
        Err(DetachedImportError::UnsupportedState | DetachedImportError::UnsupportedArchive) => {
            return finish(tx, "portable");
        }
        Err(error) => return Err(error),
    }
    match verify_canonical_schema(&tx) {
        Ok(()) => {}
        Err(DetachedImportError::RequiresReconciliation) => return finish(tx, "portable"),
        Err(error) => return Err(error),
    }
    let (archive_id, restored, failures): (Option<String>, bool, bool) = tx
        .query_row(
            "SELECT (SELECT value FROM main.settings WHERE key='archive_instance_id'),
         EXISTS(SELECT 1 FROM main.settings WHERE key='restored_from'),
         EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value<>'[]')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(storage)?;
    if restored
        || archive_id != request.archive_id
        || archive_id.as_deref().is_some_and(|v| {
            v.strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .is_none_or(|v| {
                    v.len() != 32
                        || !v
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
        })
    {
        return Err(NO);
    }
    if failures {
        return finish(tx, "portable");
    }
    let stable = || -> bool {
        private_root(&request.root).ok() == Some(root_at_start)
            && selection_matches(&request).unwrap_or(false)
            && source_matches(&request).unwrap_or(false)
            && private_root(&request.root).ok() == Some(root_at_start)
    };
    guard()?;
    if !stable() {
        return finish(tx, "source_changed");
    }
    let old: Option<String> = tx
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1 COLLATE BINARY",
            [&key],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage)?;
    if old != request.previous {
        return finish(
            tx,
            if old.as_ref() == Some(&request.fingerprint) {
                "unchanged"
            } else {
                "source_changed"
            },
        );
    }
    match require_no_alternate(&tx, &c.id) {
        Ok(()) => {}
        Err(DetachedImportError::RequiresReconciliation) => return finish(tx, "portable"),
        Err(error) => return Err(error),
    }
    let collision: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.conversations WHERE
           (id=?1 OR (platform=?2 AND account=?3 AND external_id=?4)) AND
           (id<>?1 OR platform<>?2 OR account<>?3 OR external_id<>?4))",
            params![c.id, c.platform, c.account, c.external_id],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if collision {
        return finish(tx, "portable");
    }
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.conversations WHERE id=?1)",
            [&c.id],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if exists != old.is_some() {
        return finish(tx, "portable");
    }
    // A different historical source with this filename, an alias, or an
    // unproven existing owner cannot become a native insert/append.
    let ambiguous: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'message-alias:*')
         OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'opencode:local:*'
            AND key<>?1 AND substr(key,-length(?2))=?2 COLLATE BINARY)",
            params![key, format!("/{source_id}.json")],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if ambiguous {
        return finish(tx, "portable");
    }
    if exists {
        // Directory receipts contain no conversation membership. Do not
        // guess existing ownership when another local OpenCode source exists.
        let exclusive: bool = tx.query_row(
            "SELECT (SELECT count(*) FROM main.conversations WHERE platform='opencode' AND account='local')=1
             AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'opencode:local:*' AND key<>?1)",
            [&key], |r| r.get(0)).map_err(storage)?;
        if !exclusive {
            return finish(tx, "portable");
        }
    }
    for m in &c.messages {
        let collision: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.messages WHERE id=?1 AND (conversation_id<>?2 OR native_id<>?3))
             OR (EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?4) AND
                 NOT EXISTS(SELECT 1 FROM main.messages WHERE id=?1 AND conversation_id=?2))",
            params![m.id,c.id,m.native_id,format!("message-version:{}",m.id)], |r| r.get(0)).map_err(storage)?;
        if collision {
            return finish(tx, "portable");
        }
    }
    let existing = match matched_conversation(&tx, c, &model_bytes(&c.models)) {
        Ok(value) => value,
        Err(DetachedImportError::RequiresReconciliation) => return finish(tx, "portable"),
        Err(error) => return Err(error),
    };
    if existing.is_some() != exists {
        return Err(NO);
    }
    if let Some(prior) = existing {
        let prefix =
            match matched_prefix(&tx, c, prior.clock_advanced, prior.advanced_from.as_deref()) {
                Ok(value) => value,
                Err(DetachedImportError::RequiresReconciliation) => return finish(tx, "portable"),
                Err(error) => return Err(error),
            };
        if prefix.length == 0
            || !prefix.restore_versions.is_empty()
            || (prefix.length == c.messages.len() && prior.clock_advanced)
        {
            return finish(tx, "portable");
        }
    }
    match apply_exact_prepared_rows(&tx, &records) {
        Ok(_) => {}
        Err(DetachedImportError::RequiresReconciliation | DetachedImportError::InvalidInput(_)) => {
            return finish(tx, "portable");
        }
        Err(error) => return Err(error),
    }
    let written = if let Some(previous) = &request.previous {
        tx.execute(
            "UPDATE main.checkpoints SET value=?1 WHERE key=?2 AND value=?3 COLLATE BINARY",
            params![request.fingerprint, key, previous],
        )
    } else {
        tx.execute(
            "INSERT INTO main.checkpoints(key,value) VALUES(?1,?2)",
            params![key, request.fingerprint],
        )
    }
    .map_err(storage)?;
    if written != 1 {
        return Err(NO);
    }
    guard()?;
    if !stable() {
        return finish(tx, "source_changed");
    }
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    owner
        .close()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    guard().map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(json!({"version":1,"status":"written","conversation_id":c.id}))
}

pub fn run_private_mixed_write(fd: &str) -> std::result::Result<Value, &'static str> {
    worker(fd).map_err(|_| "opencode_mixed_write_unconfirmed")
}
