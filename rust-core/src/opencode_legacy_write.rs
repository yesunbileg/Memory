//! Ordinary legacy directory unit. The portable importer still enumerates units.
use super::super::opencode_json_decode::capture_legacy_json;
use super::super::{apply_exact_prepared_rows, opencode_configured_local};
use super::*;
use rusqlite::OptionalExtension;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRequest {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    root: PathBuf,
    source: PathBuf,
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
    json!({"version":32,"status":status})
}

fn absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        _ => Err(NO),
    }
}

// Match the ordinary importer's relative key, not an explicit-source key.
// This deliberately excludes mixed storage and duplicate filename precedence.
fn selection(root: &Path, source: &Path) -> Result<(String, Vec<Value>)> {
    if !root.is_absolute()
        || root.canonicalize().map_err(|_| NO)? != root
        || source.canonicalize().map_err(|_| NO)? != source
    {
        return Err(NO);
    }
    let relative = source.strip_prefix(root).map_err(|_| NO)?;
    let parts: Vec<_> = relative.components().map(|p| p.as_os_str()).collect();
    if parts.len() != 6
        || parts[0] != "project"
        || parts[2] != "storage"
        || parts[3] != "session"
        || parts[4] != "info"
    {
        return Err(NO);
    }
    name(source, "ses_")?;
    absent(&root.join("storage"))?;
    absent(&root.join("opencode.db"))?;
    let projects = root.join("project");
    let mut stamps = Vec::new();
    let mut watch = |p: &Path, optional: bool| -> Result<Value> {
        let stamp = directory_stamp(p, optional)?;
        stamps.push(json!([p.to_str().ok_or(NO)?, stamp]));
        Ok(stamp)
    };
    watch(root, false)?;
    watch(&projects, false)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(&projects).map_err(|_| NO)? {
        let p = entry.map_err(|_| NO)?.path();
        let meta = fs::symlink_metadata(&p).map_err(|_| NO)?;
        if meta.is_symlink() {
            return Err(NO);
        }
        if meta.is_dir() {
            entries.push(p);
        }
        if entries.len() > MAX_FILES {
            return Err(NO);
        }
    }
    entries.sort();
    let mut found = false;
    for project in entries {
        watch(&project, false)?;
        let storage = project.join("storage");
        let session = storage.join("session");
        let info = session.join("info");
        if watch(&storage, true)?.is_null()
            || watch(&session, true)?.is_null()
            || watch(&info, true)?.is_null()
        {
            continue;
        }
        let candidate = info.join(source.file_name().ok_or(NO)?);
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Ok(m) if m.is_file() && candidate == source && !found => found = true,
            _ => return Err(NO),
        }
    }
    if !found {
        return Err(NO);
    }
    let root = root.to_str().ok_or(NO)?;
    let relative = relative.to_str().ok_or(NO)?;
    let key = format!("opencode:local:{root}:{relative}");
    if key.len() > 16384 {
        return Err(NO);
    }
    Ok((key, stamps))
}

pub(super) fn worker(raw: &[u8]) -> Result<Value> {
    let request: LegacyRequest = serde_json::from_slice(raw).map_err(|_| NO)?;
    if request.version != 32
        || !hash(&request.fingerprint)
        || !hash(&request.content_sha256)
        || request.previous.as_deref().is_some_and(|s| !hash(s))
        || request.previous.as_ref() == Some(&request.fingerprint)
    {
        return Err(NO);
    }
    let guard = || check_archive_path(&request.archive, (request.device, request.inode));
    guard()?;
    let initial = match selection(&request.root, &request.source) {
        Ok(value) => value,
        // No archive connection or write was opened.
        Err(_) => return Ok(reply("portable")),
    };
    let expected = (request.fingerprint.clone(), request.content_sha256.clone());
    let (measured, normalized) = match capture_legacy_json(&request.source) {
        Ok(value) => value,
        Err(_) => return Ok(reply("source_changed")),
    };
    if measured != expected {
        return Ok(reply("source_changed"));
    }
    let records = match prepare_packet(&normalized) {
        Ok(rows) => rows,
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
        || c.messages.is_empty()
        || c.external_id != name(&request.source, "ses_")?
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
    opencode_configured_local::verify_canonical_schema(&tx)?;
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
    guard()?;
    let stable = || -> Result<bool> {
        Ok(selection(&request.root, &request.source)? == initial
            && legacy_graph_image(&request.source, |_, _| Ok(()))? == expected)
    };
    if !stable().unwrap_or(false) {
        return finish(tx, "source_changed");
    }
    let key = &initial.0;
    let old: Option<String> = tx
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1 COLLATE BINARY",
            [key],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage)?;
    if old != request.previous {
        let status = if old.as_ref() == Some(&request.fingerprint) {
            "unchanged"
        } else {
            "source_changed"
        };
        return finish(tx, status);
    }
    // A collision or existing alternate cannot be sent to a second writer.
    if require_no_alternate(&tx, &c.id).is_err() {
        return finish(tx, "parse");
    }
    // Check prospective message IDs and orphan version keys before any SQL
    // effects, even when SQLite uniqueness would also reject the insert.
    for m in &c.messages {
        let collision: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.messages WHERE id=?1 AND
                (conversation_id<>?2 OR native_id<>?3))
             OR (EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?4) AND
                 NOT EXISTS(SELECT 1 FROM main.messages WHERE id=?1 AND conversation_id=?2))",
                params![m.id, c.id, m.native_id, format!("message-version:{}", m.id)],
                |r| r.get(0),
            )
            .map_err(storage)?;
        if collision {
            return finish(tx, "parse");
        }
    }
    let identity_collision: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.conversations WHERE
            (id=?1 OR (platform=?2 AND account=?3 AND external_id=?4)) AND
            (id<>?1 OR platform<>?2 OR account<>?3 OR external_id<>?4))",
            params![c.id, c.platform, c.account, c.external_id],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if identity_collision {
        return finish(tx, "parse");
    }
    let owns_existing: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.conversations WHERE id=?1)",
            [&c.id],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if owns_existing != old.is_some() {
        return finish(tx, "parse");
    }
    if owns_existing {
        // Legacy ledgers have no explicit conversation membership. Only an
        // exclusive prior OpenCode owner can prove an append without guessing.
        let exclusive: bool = tx.query_row(
            "SELECT (SELECT count(*) FROM main.conversations WHERE platform='opencode' AND account='local')=1
             AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'opencode:local:*' AND key<>?1)
             AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'message-alias:*')",
            [key], |r| r.get(0)).map_err(storage)?;
        if !exclusive {
            return finish(tx, "portable");
        }
    }
    let models = model_bytes(&c.models);
    let existing = match matched_conversation(&tx, c, &models) {
        Ok(value) => value,
        Err(DetachedImportError::RequiresReconciliation) => {
            // Identity collisions were independently excluded; a metadata
            // edit of a checkpointed conversation needs the ordinary reconciler.
            return finish(tx, "portable");
        }
        Err(error) => return Err(error),
    };
    if existing.is_some() != old.is_some() {
        return finish(tx, "parse");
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
    let written = if let Some(old) = &request.previous {
        tx.execute(
            "UPDATE main.checkpoints SET value=?1 WHERE key=?2 AND value=?3 COLLATE BINARY",
            params![request.fingerprint, key, old],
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
    if !stable().unwrap_or(false) {
        return finish(tx, "source_changed");
    }
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    owner
        .close()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    guard().map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(json!({"version":32,"status":"written","conversation_id":c.id}))
}
