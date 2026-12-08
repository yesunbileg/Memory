//! Explicit modern OpenCode JSON graph into a known private default WAL.
//! A paired read-only normalizer or the existing Node adapter prepares input.
//! Rust independently witnesses exact dependencies, owns the write transaction,
//! and makes the checkpoint atomic with the rows.

use super::codex_first_rollout::{
    check_archive_file, check_archive_path, closed_companion, identity, private_ancestors,
    private_file, python_json, sealed_archive_packet, sha256,
};
use super::{
    DetachedImportError, Result, insert_conversation, insert_message_suffix, matched_conversation,
    matched_prefix, model_bytes, offline_state, prepare_packet, require_no_alternate, storage,
    version, write_settings,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, fstat, open},
    process::geteuid,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{ErrorKind, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
const MAX_FILES: usize = 512;
const MAX_BYTES: usize = 16 * 1024 * 1024;

#[path = "opencode_legacy_graph.rs"]
mod legacy_graph;
pub(super) use legacy_graph::legacy_graph_image;
#[path = "opencode_legacy_write.rs"]
mod legacy_write;

#[path = "opencode_existing_local.rs"]
mod existing_local;

fn strict_dir(path: &Path) -> Result<()> {
    private_ancestors(path)?;
    let m = fs::symlink_metadata(path).map_err(|_| NO)?;
    if m.mode() & 0o7777 != 0o700 || m.uid() != geteuid().as_raw() {
        return Err(NO);
    }
    Ok(())
}

pub(super) fn name(path: &Path, prefix: &str) -> Result<String> {
    let text = path.file_name().and_then(|s| s.to_str()).ok_or(NO)?;
    let stem = text.strip_suffix(".json").ok_or(NO)?;
    if !stem.starts_with(prefix)
        || stem.len() <= prefix.len()
        || stem.len() > 128
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(NO);
    }
    Ok(stem.to_owned())
}

/// Prepare only the lexical layout of an explicitly selected JSON session.
/// The caller must still resolve and verify the source and all dependencies.
/// This is not a file, archive, or publication admission decision.
pub fn prepare_explicit_json_source(source: &Path) -> Option<(&Path, String)> {
    if !source.is_absolute()
        || source
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    let source_id = name(source, "ses_").ok()?;
    let project = source.parent()?;
    let session = project.parent()?;
    let storage = session.parent()?;
    if session.file_name()? != "session" || storage.file_name()? != "storage" {
        return None;
    }
    Some((storage, source_id))
}

/// Resolve an explicit OpenCode source like the bounded Python selector.
/// No home expansion, file contents, archive state, or writer admission.
/// A caller of a protected witness must additionally supply the same
/// canonical path and recheck the existing private file and directory guards.
pub fn select_explicit_opencode_source(source: &Path) -> Option<(PathBuf, bool)> {
    if source.as_os_str().as_encoded_bytes().starts_with(b"~")
        || (source.extension().is_none_or(|ext| ext != "json")
            && source.file_name().is_none_or(|name| name != "opencode.db"))
    {
        return None;
    }
    let absolute = if source.is_absolute() {
        source.to_owned()
    } else {
        std::env::current_dir().ok()?.join(source)
    };
    // Match the lexical abspath witness separately from realpath. Resolving
    // a symlink to a different spelling must not silently select that donor.
    let mut lexical = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                lexical.pop();
            }
            std::path::Component::CurDir => {}
            _ => lexical.push(component.as_os_str()),
        }
    }
    let selected = absolute.canonicalize().ok()?;
    if selected != lexical {
        return None;
    }
    let sqlite_donor = selected.file_name()? == "opencode.db";
    if !sqlite_donor {
        prepare_explicit_json_source(&selected)?;
    }
    Some((selected, sqlite_donor))
}

fn children(directory: &Path, prefix: &str) -> Result<Vec<PathBuf>> {
    match fs::symlink_metadata(directory) {
        Ok(_) => strict_dir(directory)?,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(NO),
    }
    let mut paths = Vec::new();
    for path in fs::read_dir(directory).map_err(|_| NO)? {
        let path = path.map_err(|_| NO)?.path();
        name(&path, prefix)?;
        paths.push(path);
        if paths.len() > MAX_FILES {
            return Err(NO);
        }
    }
    paths.sort();
    Ok(paths)
}

fn ns(seconds: i64, partial: i64) -> Result<i64> {
    seconds
        .checked_mul(1_000_000_000)
        .and_then(|n| n.checked_add(partial))
        .ok_or(NO)
}

fn directory_stamp(path: &Path, optional: bool) -> Result<Value> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            strict_dir(path)?;
            Ok(json!([
                m.dev(),
                m.ino(),
                ns(m.mtime(), m.mtime_nsec())?,
                ns(m.ctime(), m.ctime_nsec())?
            ]))
        }
        Err(error) if optional && error.kind() == ErrorKind::NotFound => Ok(Value::Null),
        Err(_) => Err(NO),
    }
}

fn append_witness(
    path: &Path,
    budget: &mut usize,
    stats: &mut Vec<Value>,
    contents: &mut Sha256,
    closed_sqlite: bool,
) -> Result<Vec<u8>> {
    if stats.len() >= MAX_FILES {
        return Err(NO);
    }
    strict_dir(path.parent().ok_or(NO)?)?;
    let path_text = path.to_str().filter(|s| s.len() <= 8192).ok_or(NO)?;
    let file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| NO)?,
    );
    let before = file.metadata().map_err(|_| NO)?;
    let bytes: usize = before.size().try_into().map_err(|_| NO)?;
    if !private_file(&before) || bytes == 0 || bytes > *budget {
        return Err(NO);
    }
    let mut raw = Vec::new();
    (&file)
        .take((bytes + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|_| NO)?;
    if raw.len() != bytes
        || identity(&before) != identity(&file.metadata().map_err(|_| NO)?)
        || identity(&before) != identity(&fs::symlink_metadata(path).map_err(|_| NO)?)
    {
        return Err(NO);
    }
    if closed_sqlite
        && (raw.len() < 100
            || raw.get(..16) != Some(b"SQLite format 3\0")
            || raw.get(18..20) != Some(&[1, 1]))
    {
        return Err(NO);
    }
    *budget -= bytes;
    stats.push(json!([
        path_text,
        before.ino(),
        before.size(),
        ns(before.mtime(), before.mtime_nsec())?,
        ns(before.ctime(), before.ctime_nsec())?
    ]));
    contents.update((path_text.len() as u64).to_be_bytes());
    contents.update(path_text.as_bytes());
    contents.update((bytes as u64).to_be_bytes());
    contents.update(&raw);
    Ok(raw)
}

fn witness(source: &Path) -> Result<(String, String)> {
    graph_image(source, |_, _| Ok(()))
}

pub(super) fn graph_image(
    source: &Path,
    mut consume: impl FnMut(&Path, Vec<u8>) -> Result<()>,
) -> Result<(String, String)> {
    let (selected, sqlite_donor) = select_explicit_opencode_source(source).ok_or(NO)?;
    if sqlite_donor || selected != source {
        return Err(NO);
    }
    let (storage, source_id) = prepare_explicit_json_source(source).ok_or(NO)?;
    let project = source.parent().ok_or(NO)?;
    let session = project.parent().ok_or(NO)?;
    strict_dir(project)?;
    strict_dir(storage)?;
    let messages_root = storage.join("message");
    let parts_root = storage.join("part");
    strict_dir(&messages_root)?;
    strict_dir(&parts_root)?;
    let mut directories = Vec::new();
    let mut watch = |path: &Path, optional: bool| -> Result<()> {
        directories.push((path.to_owned(), optional, directory_stamp(path, optional)?));
        Ok(())
    };
    for directory in [project, session, storage, &messages_root, &parts_root] {
        watch(directory, false)?;
    }
    let message_directory = messages_root.join(source_id);
    watch(&message_directory, true)?;
    let mut remaining = MAX_BYTES;
    let mut stats = Vec::new();
    let mut contents = Sha256::new();
    contents.update(b"memory-opencode-json-graph-v1\0");
    consume(
        source,
        append_witness(source, &mut remaining, &mut stats, &mut contents, false)?,
    )?;
    for message in children(&message_directory, "msg_")? {
        consume(
            &message,
            append_witness(&message, &mut remaining, &mut stats, &mut contents, false)?,
        )?;
        let part_directory = parts_root.join(name(&message, "msg_")?);
        watch(&part_directory, true)?;
        for part in children(&part_directory, "prt_")? {
            consume(
                &part,
                append_witness(&part, &mut remaining, &mut stats, &mut contents, false)?,
            )?;
        }
    }
    let mut stamps = Vec::new();
    for (path, optional, expected) in directories {
        if directory_stamp(&path, optional)? != expected {
            return Err(NO);
        }
        stamps.push(json!([path.to_str().ok_or(NO)?, expected]));
    }
    contents.update(python_json(&json!(stamps), false)?.as_bytes());
    Ok((
        sha256(python_json(&json!(stats), false)?.as_bytes()),
        format!("{:x}", contents.finalize()),
    ))
}

fn sqlite_witness(source: &Path) -> Result<(String, String)> {
    sqlite_image(source).map(|(witness, _)| witness)
}

pub(super) fn sqlite_image(source: &Path) -> Result<((String, String), Vec<u8>)> {
    let (selected, sqlite_donor) = select_explicit_opencode_source(source).ok_or(NO)?;
    if !sqlite_donor || selected != source {
        return Err(NO);
    }
    let parent = source.parent().ok_or(NO)?;
    let guard = || -> Result<Value> {
        for name in ["opencode.db-wal", "opencode.db-shm", "opencode.db-journal"] {
            match fs::symlink_metadata(parent.join(name)) {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                _ => return Err(NO),
            }
        }
        directory_stamp(parent, false)
    };
    let at_start = guard()?;
    let mut remaining = MAX_BYTES;
    let mut stats = Vec::new();
    let mut contents = Sha256::new();
    contents.update(b"memory-opencode-closed-sqlite-v1\0");
    let image = append_witness(source, &mut remaining, &mut stats, &mut contents, true)?;
    if guard()? != at_start {
        return Err(NO);
    }
    contents
        .update(python_json(&json!([[parent.to_str().ok_or(NO)?, at_start]]), false)?.as_bytes());
    Ok((
        (
            sha256(python_json(&json!(stats), false)?.as_bytes()),
            format!("{:x}", contents.finalize()),
        ),
        image,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectSourceRequest {
    version: u8,
    source: PathBuf,
}

/// Select only the explicit modern JSON session or closed SQLite donor path.
/// No archive access, source-byte reads, or writer admission.
pub fn run_private_select(fd: &str) -> std::result::Result<Value, &'static str> {
    let inner = || -> Result<Value> {
        let raw = sealed_archive_packet(fd, "memory-opencode-select-packet")?;
        let request: SelectSourceRequest = serde_json::from_slice(&raw).map_err(|_| NO)?;
        let spelling = request.source.as_os_str().as_encoded_bytes();
        if request.version != 1
            || spelling.is_empty()
            || (spelling.starts_with(b"//") && !spelling.starts_with(b"///"))
        {
            return Err(NO);
        }
        let (selected, sqlite_donor) =
            select_explicit_opencode_source(&request.source).ok_or(NO)?;
        if !fs::symlink_metadata(&selected).map_err(|_| NO)?.is_file() {
            return Err(NO);
        }
        let session_id = if sqlite_donor {
            None
        } else {
            let (storage, sid) = prepare_explicit_json_source(&selected).ok_or(NO)?;
            strict_dir(selected.parent().ok_or(NO)?)?;
            strict_dir(storage)?;
            Some(sid)
        };
        Ok(json!({
            "version": 1,
            "source": selected.to_str().ok_or(NO)?,
            "sqlite_donor": sqlite_donor,
            "session_id": session_id
        }))
    };
    inner().map_err(|_| "opencode_select_legacy")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WitnessRequest {
    version: u8,
    source: PathBuf,
    sqlite_donor: bool,
}

/// Read-only exact dependency receipt before and after normalization.
/// The writer repeats its independent transaction fences.
pub fn run_private_witness(fd: &str) -> std::result::Result<Value, &'static str> {
    let inner = || -> Result<Value> {
        let raw = sealed_archive_packet(fd, "memory-opencode-witness-packet")?;
        let request: WitnessRequest = serde_json::from_slice(&raw).map_err(|_| NO)?;
        if request.version != 1 {
            return Err(NO);
        }
        let (fingerprint, content_sha256) = if request.sqlite_donor {
            sqlite_witness(&request.source)?
        } else {
            witness(&request.source)?
        };
        Ok(json!({
            "version": 1,
            "fingerprint": fingerprint,
            "content_sha256": content_sha256
        }))
    };
    inner().map_err(|_| "opencode_witness_legacy")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    source: PathBuf,
    #[serde(default)]
    directory_id: Option<(u64, u64)>,
    #[serde(default)]
    directory_batch: bool,
    fingerprint: String,
    content_sha256: String,
    previous: Option<String>,
    archive_id: Option<String>,
    #[serde(default)]
    configured_local: Option<String>,
    #[serde(default)]
    sqlite_donor: bool,
    #[serde(default)]
    replay_only: bool,
    normalized: Vec<Value>,
}

fn source_scope(request: &Request) -> Result<&Path> {
    let Some(identity) = request.directory_id else {
        return Ok(&request.source);
    };
    if !request.sqlite_donor
        || request
            .source
            .file_name()
            .is_none_or(|v| v != "opencode.db")
    {
        return Err(NO);
    }
    let root = request.source.parent().ok_or(NO)?;
    strict_dir(root)?;
    let meta = fs::symlink_metadata(root).map_err(|_| NO)?;
    if (meta.dev(), meta.ino()) != identity
        || ["storage", "project"].iter().any(|entry| {
            !matches!(fs::symlink_metadata(root.join(entry)), Err(error) if error.kind() == ErrorKind::NotFound)
        })
    {
        return Err(NO);
    }
    Ok(root)
}

fn worker(fd: &str) -> Result<Value> {
    let raw = sealed_archive_packet(fd, "memory-opencode-json-packet")?;
    #[derive(Deserialize)]
    struct WireVersion {
        version: u8,
    }
    if serde_json::from_slice::<WireVersion>(&raw)
        .map_err(|_| NO)?
        .version
        == 32
    {
        return legacy_write::worker(&raw);
    }
    let request: Request = serde_json::from_slice(&raw).map_err(|_| NO)?;
    let check = || check_archive_path(&request.archive, (request.device, request.inode));
    check()?;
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
    let result = apply(&mut owner, &request, check, || {})?;
    owner
        .close()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    check().map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(result)
}

/// Native ordinary `collect opencode SOURCE` for one private JSON session
/// or explicit closed SQLite donor, into a canonical local archive. Existing
/// sources require exact replay or a validated monotonic suffix.
pub fn ordinary_cli_opencode(
    archive: &Path,
    argument: &Path,
) -> Option<std::result::Result<Vec<u8>, &'static str>> {
    if geteuid().as_raw() == 0 {
        return None;
    }
    let spelling = argument.as_os_str().as_encoded_bytes();
    if spelling.starts_with(b"//") && !spelling.starts_with(b"///") {
        return None;
    }
    let (source, sqlite_donor, directory_id) = if fs::symlink_metadata(argument)
        .is_ok_and(|metadata| metadata.is_dir())
    {
        let (source, sqlite_donor) =
            select_explicit_opencode_source(&argument.join("opencode.db"))?;
        if !sqlite_donor || !fs::symlink_metadata(&source).ok()?.is_file() {
            return None;
        }
        let root = source.parent()?;
        strict_dir(root).ok()?;
        let metadata = fs::symlink_metadata(root).ok()?;
        if ["storage", "project"].iter().any(|item| {
            !matches!(fs::symlink_metadata(root.join(item)), Err(error) if error.kind() == ErrorKind::NotFound)
        }) {
            return None;
        }
        (source, true, Some((metadata.dev(), metadata.ino())))
    } else {
        let (source, sqlite_donor) = select_explicit_opencode_source(argument)?;
        (source, sqlite_donor, None)
    };
    let directory_batch = directory_id.is_some();
    let metadata = fs::symlink_metadata(archive).ok()?;
    let expected = (metadata.dev(), metadata.ino());
    // The installed command owns its lock directly. Only the private helper
    // admission above expects an inherited lock descriptor on stdin.
    check_archive_file(archive, expected).ok()?;
    let lock = closed_companion(archive, ".sync.lock");
    let lease = open(
        &lock,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .ok()?;
    let locked = fstat(&lease).ok()?;
    let guard = || {
        check_archive_file(archive, expected)?;
        let named = fs::symlink_metadata(&lock).map_err(|_| NO)?;
        if !private_file(&named) || (named.dev(), named.ino()) != (locked.st_dev, locked.st_ino) {
            return Err(NO);
        }
        Ok(())
    };
    guard().ok()?;
    flock(&lease, FlockOperation::NonBlockingLockExclusive).ok()?;
    guard().ok()?;
    let mut owner = Connection::open_with_flags(
        archive,
        OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .ok()?;
    owner.busy_timeout(Duration::from_millis(250)).ok()?;
    let deadline = Instant::now() + Duration::from_secs(8);
    owner.progress_handler(1_000, Some(move || Instant::now() >= deadline));
    owner
        .execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .ok()?;
    write_settings(&owner, "wal").ok()?;
    let snapshot = owner.transaction().ok()?;
    super::opencode_configured_local::verify_canonical_schema(&snapshot).ok()?;
    let (empty, archive_id, unsupported): (bool, Option<String>, bool) = snapshot
        .query_row(
            "SELECT NOT (EXISTS(SELECT 1 FROM main.conversations)
            OR EXISTS(SELECT 1 FROM main.messages)
            OR EXISTS(SELECT 1 FROM main.checkpoints)),
           (SELECT value FROM main.settings WHERE key='archive_instance_id'),
           EXISTS(SELECT 1 FROM main.settings
                WHERE key='restored_from' OR (key='import_failures' AND value<>'[]'))",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()?;
    let receipt_path = if directory_batch {
        source.parent()?
    } else {
        &source
    };
    let key = format!("opencode:local:{}", receipt_path.to_str()?);
    let previous: Option<String> = snapshot
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1 COLLATE BINARY",
            [&key],
            |row| row.get(0),
        )
        .optional()
        .ok()?;
    // A directory checkpoint names the entire batch. The final transaction
    // proves exclusive ownership and every row; the old receipt alone does not.
    let directory_receipt = directory_batch
        && previous.is_some()
        && exclusive_directory_ledger(&snapshot, &key).ok()?;
    // Exact replay still supports a multi-session ledger, but append claims
    // only a singleton archive already owned by the same donor conversation.
    let directory_owner: Option<String> = if directory_receipt {
        snapshot.query_row(
            "SELECT id FROM main.conversations WHERE (SELECT count(*) FROM main.conversations)=1",
            [], |r| r.get(0),
        ).optional().ok()?
    } else {
        None
    };
    if previous.is_some() && !directory_receipt {
        existing_local::admit_scope(&snapshot, true).ok()?;
    } else {
        offline_state(&snapshot).ok()?;
    }
    snapshot.rollback().ok()?;
    if unsupported
        || (directory_batch && !empty && !directory_receipt)
        || previous.as_deref().is_some_and(|saved| {
            saved.len() != 64
                || !saved
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    {
        return None;
    }
    guard().ok()?;
    let ((fingerprint, content_sha256), normalized) = if sqlite_donor {
        let (binding, image) = sqlite_image(&source).ok()?;
        let items =
            super::opencode_sqlite_decode::decode_sqlite_scope(&image, directory_batch).ok()?;
        (binding, items)
    } else {
        let mut captures = Vec::new();
        let binding = graph_image(&source, |path, bytes| {
            captures.push((path.to_owned(), bytes));
            Ok(())
        })
        .ok()?;
        let items = super::opencode_json_decode::decode(&source, captures).ok()?;
        (binding, items)
    };
    let prepared = prepare_packet(&normalized).ok()?;
    if prepared.is_empty()
        || (!directory_batch && prepared.len() != 1)
        || prepared.iter().any(|c| {
            c.platform != "opencode"
                || c.account != "local"
                || (!directory_batch && c.messages.is_empty())
        })
    {
        return None;
    }
    let replay_only = previous.as_ref() == Some(&fingerprint);
    // The directory receipt covers a batch, not an explicit database file.
    // Only a single visible session with an exclusive prior receipt can use
    // the existing suffix writer; multi-session changes stay portable.
    let directory_append = directory_receipt && !replay_only;
    if directory_append
        && (prepared.len() != 1
            || prepared[0].messages.is_empty()
            || directory_owner.as_deref() != Some(prepared[0].id.as_str()))
    {
        return None;
    }
    let request = Request {
        version: 1,
        archive: archive.to_owned(),
        device: expected.0,
        inode: expected.1,
        source,
        directory_id,
        directory_batch: directory_batch && !replay_only && !directory_append,
        fingerprint,
        content_sha256,
        previous,
        archive_id,
        configured_local: None,
        sqlite_donor,
        replay_only,
        normalized: if directory_receipt && replay_only {
            Vec::new()
        } else {
            normalized
        },
    };
    guard().ok()?;
    const UNCONFIRMED: &str = "opencode_commit_unconfirmed";
    let result = if directory_append {
        match apply_ordinary_existing(&mut owner, &request, guard, || {}) {
            Ok(report) => report,
            Err(DetachedImportError::RequiresReconciliation) if guard().is_ok() => {
                return Some(Err("opencode_scope_refused"));
            }
            Err(_) => return Some(Err(UNCONFIRMED)),
        }
    } else if directory_receipt {
        match apply_with_membership(&mut owner, &request, guard, || {}, false) {
            Ok(report) => report,
            Err(DetachedImportError::RequiresReconciliation) if guard().is_ok() => {
                return Some(Err("opencode_scope_refused"));
            }
            Err(_) => return Some(Err(UNCONFIRMED)),
        }
    } else if !empty {
        match apply_ordinary_existing(&mut owner, &request, guard, || {}) {
            Ok(report) => report,
            // The existing-source writer explicitly rolls back before returning
            // a reconciliation refusal. An uncertain commit/rollback is terminal.
            Err(
                DetachedImportError::RequiresReconciliation
                | DetachedImportError::UnsupportedState
                | DetachedImportError::UnsupportedArchive,
            ) if guard().is_ok() => return None,
            Err(_) => return Some(Err(UNCONFIRMED)),
        }
    } else {
        // First-import uncertainty may not silently re-run the fallback writer.
        match apply_with_membership(&mut owner, &request, guard, || {}, !directory_batch) {
            Ok(report) => report,
            Err(_) => return Some(Err(UNCONFIRMED)),
        }
    };
    Some((|| {
        owner.close().map_err(|_| UNCONFIRMED)?;
        guard().map_err(|_| UNCONFIRMED)?;
        let mut bytes = serde_json::to_vec_pretty(result.get("result").ok_or(UNCONFIRMED)?)
            .map_err(|_| UNCONFIRMED)?;
        bytes.push(b'\n');
        Ok(bytes)
    })())
}

fn apply_ordinary_existing(
    owner: &mut Connection,
    request: &Request,
    guard: impl Fn() -> Result<()>,
    after_sql: impl FnOnce(),
) -> Result<Value> {
    let tx = owner
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    let admit = (|| -> Result<()> {
        if request.configured_local.is_some()
            || request.directory_batch
            || (request.directory_id.is_some()
                && (!request.sqlite_donor || request.previous.is_none() || request.replay_only))
        {
            return Err(NO);
        }
        if request.previous.is_none() || request.directory_id.is_some() {
            offline_state(&tx)?;
        }
        source_scope(request)?;
        let (actual, restored): (Option<String>, bool) = tx
            .query_row(
                "SELECT (SELECT value FROM main.settings WHERE key='archive_instance_id'),
             EXISTS(SELECT 1 FROM main.settings WHERE key='restored_from')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(storage)?;
        if restored || actual != request.archive_id {
            return Err(NO);
        }
        guard()
    })();
    if let Err(error) = admit {
        tx.rollback()
            .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
        return Err(error);
    }
    let witness = if request.sqlite_donor {
        sqlite_witness
    } else {
        witness
    };
    let expected = (request.fingerprint.clone(), request.content_sha256.clone());
    existing_local::apply_existing(
        tx,
        request,
        &expected,
        guard,
        |source| {
            source_scope(request)?;
            let result = witness(source)?;
            source_scope(request)?;
            Ok(result)
        },
        after_sql,
    )
}

fn apply(
    owner: &mut Connection,
    request: &Request,
    guard: impl Fn() -> Result<()>,
    after_sql: impl FnOnce(),
) -> Result<Value> {
    apply_with_membership(owner, request, guard, after_sql, false)
}

fn exclusive_directory_ledger(tx: &rusqlite::Transaction<'_>, key: &str) -> Result<bool> {
    tx.query_row(
        "SELECT (SELECT count(*) FROM main.conversations) BETWEEN 1 AND 16
          AND NOT EXISTS(SELECT 1 FROM main.conversations
                         WHERE platform<>'opencode' OR account<>'local')
          AND NOT EXISTS(SELECT 1 FROM main.checkpoints p WHERE p.key<>?1
                         AND p.key NOT GLOB 'message-version:*')",
        [key],
        |r| r.get(0),
    )
    .map_err(storage)
}

fn apply_with_membership(
    owner: &mut Connection,
    request: &Request,
    guard: impl Fn() -> Result<()>,
    after_sql: impl FnOnce(),
    bind_first: bool,
) -> Result<Value> {
    let hash = |text: &str| {
        text.len() == 64
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    if request.version != 1
        || (bind_first
            && (request.previous.is_some()
                || request.configured_local.is_some()
                || request.directory_id.is_some()
                || request.directory_batch
                || request.replay_only))
        || !hash(&request.fingerprint)
        || !hash(&request.content_sha256)
        || request
            .configured_local
            .as_deref()
            .is_some_and(|scope| !hash(scope))
        || (request.configured_local.is_some() && (!request.sqlite_donor || request.replay_only))
        || request.previous.as_deref().is_some_and(|p| !hash(p))
        || request.replay_only != (request.previous.as_ref() == Some(&request.fingerprint))
        || (request.replay_only && (!request.sqlite_donor || !request.normalized.is_empty()))
        || (request.directory_batch
            && (request.directory_id.is_none()
                || !request.sqlite_donor
                || request.configured_local.is_some()
                || request.previous.is_some()
                || request.replay_only))
    {
        return Err(NO);
    }
    let witness = if request.sqlite_donor {
        sqlite_witness
    } else {
        witness
    };
    write_settings(owner, "wal")?;
    let tx = owner
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    if let Some(scope) = request.configured_local.as_deref() {
        super::opencode_configured_local::witness(&tx, scope, true)?;
    } else {
        offline_state(&tx)?;
    }
    let (archive_id, restored): (Option<String>, bool) = tx
        .query_row(
            "SELECT (SELECT value FROM main.settings WHERE key='archive_instance_id'),
            EXISTS(SELECT 1 FROM main.settings WHERE key='restored_from')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(storage)?;
    if restored
        || archive_id != request.archive_id
        || archive_id.as_deref().is_some_and(|value| {
            value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .is_none_or(|id| {
                    id.len() != 32
                        || !id
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
        })
    {
        return Err(NO);
    }
    guard()?;
    let expected = (request.fingerprint.clone(), request.content_sha256.clone());
    let scope = source_scope(request)?;
    let read_witness = || {
        source_scope(request)?;
        let receipt = witness(&request.source)?;
        source_scope(request)?;
        Ok(receipt)
    };
    if read_witness()? != expected {
        return Err(NO);
    }
    let key = format!("opencode:local:{}", scope.to_str().ok_or(NO)?);
    let (n_conversations, n_messages, n_checkpoints, old, failures): (
        usize,
        usize,
        usize,
        Option<String>,
        bool,
    ) = tx
        .query_row(
            "SELECT (SELECT count(*) FROM main.conversations),(SELECT count(*) FROM main.messages),
         (SELECT count(*) FROM main.checkpoints),(SELECT value FROM main.checkpoints WHERE key=?1),
         EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value<>'[]')",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(storage)?;
    if old != request.previous || failures {
        return Err(NO);
    }
    if request.replay_only && request.directory_id.is_some() {
        super::opencode_configured_local::verify_canonical_schema(&tx)?;
        if !exclusive_directory_ledger(&tx, &key)? {
            return Err(NO);
        }
        let (measured, image) = sqlite_image(&request.source)?;
        if measured != expected {
            return Err(NO);
        }
        let packet = super::opencode_sqlite_decode::decode_sqlite_scope(&image, true)?;
        let records = prepare_packet(&packet)?;
        let mut ids = records.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        ids.sort_unstable();
        if ids.is_empty()
            || ids.len() != n_conversations
            || ids.windows(2).any(|pair| pair[0] == pair[1])
            || records.iter().map(|c| c.messages.len()).sum::<usize>() != n_messages
        {
            return Err(NO);
        }
        let owned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value='[]')
             AND NOT EXISTS(SELECT 1 FROM main.checkpoints p WHERE p.key<>?1 AND
                 (p.key NOT GLOB 'message-version:*' OR NOT EXISTS(
                     SELECT 1 FROM main.messages m WHERE m.id=substr(p.key,17))))",
            [&key], |r| r.get(0),
        ).map_err(storage)?;
        if !owned {
            return Err(NO);
        }
        for c in &records {
            // Directory writers keep metadata-only sessions. Their zero-row
            // projection still has to match exactly; scalar donors stay strict.
            if c.platform != "opencode" || c.account != "local" {
                return Err(NO);
            }
            let prior = matched_conversation(&tx, c, &model_bytes(&c.models))?.ok_or(NO)?;
            let prefix = matched_prefix(&tx, c, false, None)?;
            if prior.clock_advanced
                || prefix.length != c.messages.len()
                || !prefix.restore_versions.is_empty()
                || !prefix.advance_versions.is_empty()
            {
                return Err(NO);
            }
        }
        guard()?;
        if read_witness()? != expected {
            return Err(NO);
        }
        tx.rollback()
            .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
        return Ok(json!({"version":1,"result":{"imported_conversations":0,
            "conversation_ids":[],"unchanged":true,"sources_without_visible_messages":0,
            "failed_files":0,"file_failures":[]}}));
    }
    if request.replay_only {
        let owned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.conversations WHERE platform='opencode' AND account='local')
             AND EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value='[]')
             AND NOT EXISTS(SELECT 1 FROM main.checkpoints AS p WHERE p.key<>?1
                AND NOT EXISTS(SELECT 1 FROM main.messages AS m
                    WHERE p.key='message-version:'||m.id AND length(p.value)>0))",
            [&key],
            |r| r.get(0),
        ).map_err(storage)?;
        if !owned || n_conversations != 1 || n_messages == 0 || read_witness()? != expected {
            return Err(NO);
        }
        guard()?;
        tx.rollback().map_err(storage)?;
        return Ok(
            json!({"version":1,"result":{"imported_conversations":0,"conversation_ids":[],"unchanged":true,
            "sources_without_visible_messages":0,"failed_files":0,"file_failures":[]}}),
        );
    }
    let records = prepare_packet(&request.normalized)?;
    if request.directory_batch {
        if (n_conversations, n_messages, n_checkpoints) != (0, 0, 0)
            || records.is_empty()
            || records.len() > super::opencode_sqlite_decode::MAX_DIRECTORY_SESSIONS
        {
            return Err(NO);
        }
        let mut ids = Vec::with_capacity(records.len());
        let mut message_ids = std::collections::HashSet::new();
        for c in &records {
            if c.platform != "opencode"
                || c.account != "local"
                || ids.contains(&c.id)
                || c.messages.iter().any(|m| !message_ids.insert(&m.native_id))
            {
                return Err(NO);
            }
            insert_conversation(&tx, c, &model_bytes(&c.models))?;
            insert_message_suffix(&tx, c, 0)?;
            ids.push(c.id.clone());
        }
        tx.execute(
            "INSERT INTO main.checkpoints VALUES (?1,?2)",
            params![key, request.fingerprint],
        )
        .map_err(storage)?;
        tx.execute(
            "INSERT INTO main.settings VALUES ('import_failures','[]') ON CONFLICT(key) DO NOTHING",
            [],
        )
        .map_err(storage)?;
        after_sql();
        guard()?;
        if read_witness()? != expected {
            return Err(NO);
        }
        tx.commit()
            .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
        return Ok(
            json!({"version":1,"result":{"imported_conversations":ids.len(),
           "conversation_ids":ids,"unchanged":false,"sources_without_visible_messages":0,
           "failed_files":0,"file_failures":[]}}),
        );
    }
    let [c] = records.as_slice() else {
        return Err(NO);
    };
    if c.platform != "opencode"
        || c.account != "local"
        || c.messages.is_empty()
        || (!request.sqlite_donor && c.external_id != name(&request.source, "ses_")?)
    {
        return Err(NO);
    }
    let (n_conversations, n_messages, n_checkpoints) = if request.configured_local.is_some() {
        let (conversations, messages, checkpoints, ambiguous): (usize, usize, usize, bool) = tx
            .query_row(
                "SELECT
                (SELECT count(*) FROM main.conversations
                 WHERE platform='opencode' AND account='local'),
                (SELECT count(*) FROM main.messages AS m JOIN main.conversations AS c
                 ON c.id=m.conversation_id WHERE c.platform='opencode' AND c.account='local'
                 AND c.external_id=?2),
                (SELECT count(*) FROM main.checkpoints AS p WHERE p.key=?1 OR EXISTS(
                 SELECT 1 FROM main.messages AS m JOIN main.conversations AS c
                 ON c.id=m.conversation_id WHERE c.platform='opencode' AND c.account='local'
                 AND c.external_id=?2 AND p.key='message-version:'||m.id)),
                EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'message-alias:*'
                 OR (key GLOB 'opencode:local:*' AND key<>?1))",
                params![key, c.external_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(storage)?;
        if ambiguous {
            return Err(NO);
        }
        require_no_alternate(&tx, &c.id)?;
        (conversations, messages, checkpoints)
    } else {
        (n_conversations, n_messages, n_checkpoints)
    };
    let models = model_bytes(&c.models);
    let offset = if old.is_none() {
        if (n_conversations, n_messages, n_checkpoints) != (0, 0, 0) {
            return Err(NO);
        }
        insert_conversation(&tx, c, &models)?;
        0
    } else {
        if n_conversations != 1 || n_messages == 0 || n_messages >= c.messages.len() {
            return Err(NO);
        }
        require_no_alternate(&tx, &c.id)?;
        let prior = matched_conversation(&tx, c, &models)?.ok_or(NO)?;
        // Reconstruct the exact old version clocks; do not adopt missing
        // receipts or infer a prior source from this single current file.
        let mut prev_record = request.normalized[0].clone();
        prev_record["messages"]
            .as_array_mut()
            .ok_or(NO)?
            .truncate(n_messages);
        if prior.clock_advanced {
            prev_record["updated_at"] = json!(prior.advanced_from.as_ref().ok_or(NO)?);
        }
        let prior_packet = [prev_record];
        let old_records = prepare_packet(&prior_packet)?;
        let p = &old_records[0];
        let prefix = matched_prefix(&tx, p, false, None)?;
        if prefix.length != n_messages
            || !prefix.restore_versions.is_empty()
            || !prefix.advance_versions.is_empty()
            || n_checkpoints
                != 1 + p
                    .messages
                    .iter()
                    .filter(|m| version(p, m).is_some())
                    .count()
        {
            return Err(NO);
        }
        tx.execute(
            "UPDATE main.conversations SET revision=?2,updated_at=?3 WHERE id=?1",
            params![c.id, prior.revision.checked_add(1).ok_or(NO)?, c.updated_at],
        )
        .map_err(storage)?;
        n_messages
    };
    for (i, m) in c.messages.iter().enumerate() {
        if i >= offset {
            if request.configured_local.is_some() {
                let ambiguous: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?1)",
                        [format!("message-version:{}", m.id)],
                        |r| r.get(0),
                    )
                    .map_err(storage)?;
                if ambiguous {
                    return Err(NO);
                }
            }
            tx.execute(
                "INSERT INTO main.messages(id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![m.id,c.id,m.native_id,m.sequence,m.role,m.kind,m.text,m.timestamp,m.model,m.content_hash],
            ).map_err(storage)?;
        }
        if let Some(clock) = version(c, m) {
            tx.execute(
                "INSERT OR REPLACE INTO main.checkpoints VALUES (?1,?2)",
                params![format!("message-version:{}", m.id), clock],
            )
            .map_err(storage)?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO main.checkpoints VALUES (?1,?2)",
        params![key, request.fingerprint],
    )
    .map_err(storage)?;
    tx.execute(
        "INSERT INTO main.settings VALUES ('import_failures','[]') ON CONFLICT(key) DO NOTHING",
        [],
    )
    .map_err(storage)?;
    if bind_first {
        existing_local::bind_first(&tx, &key, &c.id)?;
    }
    after_sql();
    guard()?;
    if let Some(scope) = request.configured_local.as_deref() {
        super::opencode_configured_local::witness(&tx, scope, false)?;
    }
    if read_witness()? != expected {
        return Err(NO);
    }
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(
        json!({"version":1,"result":{"imported_conversations":1,"conversation_ids":[c.id],"unchanged":false,
        "sources_without_visible_messages":0,"failed_files":0,"file_failures":[]}}),
    )
}

pub fn run_private_worker(fd: &str) -> std::result::Result<Value, &'static str> {
    worker(fd).map_err(|error| match error {
        DetachedImportError::CommitUnconfirmed | DetachedImportError::Storage => {
            "opencode_commit_unconfirmed"
        }
        _ => "opencode_scope_refused",
    })
}

#[test]
#[ignore = "requires privately staged synthetic source and disposable WAL"]
fn crash_opencode_append_helper() {
    use std::{env, io, thread, time::Instant};
    let root = env::current_dir().unwrap();
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-opencode-crash-")
    );
    let mut raw = Vec::new();
    io::stdin()
        .lock()
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .unwrap();
    assert!(raw.len() < MAX_BYTES);
    let (request, wait_after): (Request, bool) = serde_json::from_slice(&raw).unwrap();
    assert_eq!(request.archive, root.join("data/conversations.sqlite"));
    assert!(request.source.starts_with(&root));
    assert!(request.previous.is_some());
    strict_dir(request.archive.parent().unwrap()).unwrap();
    let mut owner = Connection::open_with_flags(
        &request.archive,
        OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap();
    owner
        .execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .unwrap();
    assert_eq!(
        owner
            .query_row(
                "SELECT value FROM main.settings WHERE key='opencode_crash_test_only'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "\"fixture-only\""
    );
    let pause = |name| {
        fs::write(root.join(name), b"test only").unwrap();
        let stop = Instant::now() + Duration::from_secs(15);
        while !root.join("resume").exists() {
            assert!(Instant::now() < stop);
            thread::sleep(Duration::from_millis(5));
        }
    };
    let result = apply(
        &mut owner,
        &request,
        || Ok(()),
        || {
            if !wait_after {
                pause("staged");
            }
        },
    );
    if wait_after {
        assert!(result.is_ok());
        pause("committed");
    }
    match result {
        Ok(result) => println!("OPENCODE_RESULT {result}"),
        Err(DetachedImportError::RequiresReconciliation) => println!("OPENCODE_REFUSED"),
        Err(error) => panic!("Unexpected fixture failure: {error:?}"),
    }
}

#[cfg(test)]
mod source_preparation_tests {
    use super::*;

    #[test]
    fn prepares_only_explicit_json_layout_without_opening_files() {
        let source = Path::new("/synthetic/storage/session/project/ses_A-9_0.json");
        let (storage, session) = prepare_explicit_json_source(source).unwrap();
        assert_eq!(storage, Path::new("/synthetic/storage"));
        assert_eq!(session, "ses_A-9_0");
        for path in [
            "storage/session/project/ses_a.json",
            "/synthetic/storage/session/project/../project/ses_a.json",
            "/synthetic/storage/sessions/project/ses_a.json",
            "/synthetic/storage/session/project/ses_.json",
            "/synthetic/storage/session/project/ses_é.json",
            "/synthetic/storage/session/project/opencode.db",
        ] {
            assert!(prepare_explicit_json_source(Path::new(path)).is_none());
        }
    }
}
