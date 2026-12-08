//! Complete local-only ordinary sync for a bounded set of retired unsent revisions.
//! No provider is selected, and a committed disposition is never replayed.
use super::{
    BASE, FAILURE, QUERY_FAILURE, REVISIONS, directory, live_show, lock_named, open_lock, output,
    private, same_directory, schema, suffix,
};
use memory_rust_catalog::{archive_status, valid_archive};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, config::DbConfig,
};
use rustix::{
    fs::{self as rx, AtFlags, Mode, OFlags},
    io::Errno,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

const MAX_JOBS: i64 = 32;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const UNCERTAIN: &[u8] = b"{\"error\": {\"code\": \"local_sync_unconfirmed\", \"message\": \"Local sync completion could not be confirmed. Inspect the archive before retrying.\"}}\n";

#[derive(PartialEq, Eq)]
struct Job {
    id: i64,
    segment: String,
    revision: i64,
    stage: String,
    title: String,
    bytes: Vec<u8>,
}

struct Batch {
    jobs: Vec<Job>,
    binding: Vec<(String, String)>,
}

type Identity = (u64, u64);

fn identity(meta: &std::fs::Metadata) -> Identity {
    (meta.dev(), meta.ino())
}

pub(super) fn named_private(
    parent: &File,
    file: &OsStr,
    uid: u32,
) -> Result<Option<Identity>, Errno> {
    match rx::statat(parent, file, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(info)
            if info.st_mode & 0o177777 == 0o100600 && info.st_uid == uid && info.st_nlink == 1 =>
        {
            Ok(Some((info.st_dev, info.st_ino)))
        }
        Ok(_) => Err(Errno::PERM),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn companions(parent: &File, leaf: &OsStr, uid: u32) -> Option<Option<[Identity; 2]>> {
    if !matches!(
        rx::statat(parent, &suffix(leaf, "-journal"), AtFlags::SYMLINK_NOFOLLOW),
        Err(Errno::NOENT)
    ) {
        return None;
    }
    match (
        named_private(parent, &suffix(leaf, "-wal"), uid).ok()?,
        named_private(parent, &suffix(leaf, "-shm"), uid).ok()?,
    ) {
        (Some(wal), Some(shm)) => Some(Some([wal, shm])),
        (None, None) => Some(None),
        _ => None,
    }
}

fn eligible(tx: &Transaction<'_>) -> Result<Option<Batch>, &'static str> {
    valid_archive(tx)?;
    let reference = Connection::open_in_memory().map_err(|_| QUERY_FAILURE)?;
    reference.execute_batch(BASE).map_err(|_| QUERY_FAILURE)?;
    reference
        .execute_batch(REVISIONS)
        .map_err(|_| QUERY_FAILURE)?;
    if schema(tx).map_err(|_| QUERY_FAILURE)? != schema(&reference).map_err(|_| QUERY_FAILURE)? {
        return Ok(None);
    }
    let notebook = archive_status::optional_setting(tx, "notebook_id").ok_or(QUERY_FAILURE)?;
    let instance =
        archive_status::optional_setting(tx, "archive_instance_id").ok_or(QUERY_FAILURE)?;
    let storage = archive_status::optional_setting(tx, "storage_path").ok_or(QUERY_FAILURE)?;
    let configured = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| {
                (1..=128).contains(&text.len())
                    && text.as_bytes()[0].is_ascii_alphanumeric()
                    && text
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
    };
    if !configured(notebook.as_ref())
        || !configured(instance.as_ref())
        || match storage.as_ref() {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::String(text)) => {
                !Path::new(text).is_absolute() || text.contains('\0')
            }
            _ => true,
        }
    {
        return Ok(None);
    }
    // The whole queue must be supported: do not absorb one retired job
    // while any active task, remote evidence or special configuration remains.
    let count: i64 = tx
        .query_row(
            "SELECT (SELECT count(*) FROM main.sync_jobs)
         WHERE NOT EXISTS(SELECT 1 FROM main.segments WHERE state!='retired')
           AND NOT EXISTS(SELECT 1 FROM main.messages)
           AND NOT EXISTS(SELECT 1 FROM main.source_map)
           AND NOT EXISTS(SELECT 1 FROM main.source_receipts)
           AND NOT EXISTS(SELECT 1 FROM main.registered_sources)
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
           AND NOT EXISTS(SELECT 1 FROM main.checkpoints)
           AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
               ('docs_web_session','cold_archive_plan','cold_archive_enabled'))",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| QUERY_FAILURE)?
        .unwrap_or(0);
    if !(1..=MAX_JOBS).contains(&count) {
        return Ok(None);
    }
    let mut statement = tx
        .prepare(
            "SELECT j.id,j.segment_id,j.revision,j.stage,j.title,o.snapshot,o.sha256
         FROM main.sync_jobs j
         JOIN main.segments s ON s.id=j.segment_id
         JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=j.revision
         WHERE s.state='retired' AND j.stage IN ('pending','blocked','superseded')
           AND j.revision>0 AND j.id>0 AND j.attempts=0 AND j.next_attempt=0
           AND j.error IS NULL AND j.failure_phase IS NULL AND j.new_source_id IS NULL
           AND j.prior_source_ids IS NULL AND j.old_source_ids='[]'
           AND o.masking_policy=3 AND length(o.snapshot) BETWEEN 1 AND ?1
         ORDER BY j.id",
        )
        .map_err(|_| QUERY_FAILURE)?;
    let mut rows = statement.query([MAX_BYTES]).map_err(|_| QUERY_FAILURE)?;
    let mut jobs = Vec::with_capacity(count as usize);
    let mut titles = HashSet::with_capacity(count as usize);
    let mut remaining = MAX_BYTES;
    while let Some(row) = rows.next().map_err(|_| QUERY_FAILURE)? {
        let bytes = row
            .get_ref(5)
            .map_err(|_| QUERY_FAILURE)?
            .as_blob()
            .map_err(|_| QUERY_FAILURE)?;
        let Some(next) = remaining.checked_sub(bytes.len()) else {
            return Ok(None);
        };
        remaining = next;
        let id: i64 = row.get(0).map_err(|_| QUERY_FAILURE)?;
        let segment: String = row.get(1).map_err(|_| QUERY_FAILURE)?;
        let revision: i64 = row.get(2).map_err(|_| QUERY_FAILURE)?;
        let stage = row.get(3).map_err(|_| QUERY_FAILURE)?;
        let title: String = row.get(4).map_err(|_| QUERY_FAILURE)?;
        let sha: String = row.get(6).map_err(|_| QUERY_FAILURE)?;
        if !segment
            .strip_prefix("SEG-")
            .is_some_and(|n| (1..=18).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
            || sha.len() != 64
            || format!("{:x}", Sha256::digest(bytes)) != sha
            || title != format!("{segment}-r{revision}-{}.md", &sha[..16])
            || !titles.insert(title.clone())
        {
            return Ok(None);
        }
        jobs.push(Job {
            id,
            segment,
            revision,
            stage,
            title,
            bytes: bytes.to_vec(),
        });
    }
    if jobs.len() != count as usize {
        return Ok(None);
    }
    let binding = tx.prepare(
        "SELECT key,value FROM main.settings WHERE key IN
           ('notebook_id','archive_instance_id','storage_path','notebook_identity','docs_web_session')
         ORDER BY key",
    ).map_err(|_| QUERY_FAILURE)?.query_map([], |r| Ok((r.get(0)?,r.get(1)?)))
    .map_err(|_| QUERY_FAILURE)?.collect::<rusqlite::Result<_>>().map_err(|_| QUERY_FAILURE)?;
    Ok(Some(Batch { jobs, binding }))
}

pub(super) fn work_file(
    dir: &File,
    title: &str,
    bytes: &[u8],
    uid: u32,
) -> Result<Option<Identity>, Errno> {
    let leaf = OsStr::new(title);
    let Some(before) = named_private(dir, leaf, uid)? else {
        return Ok(None);
    };
    let mut file = File::from(rx::openat(
        dir,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = file.metadata().map_err(|_| Errno::IO)?;
    if !private(&metadata, uid)
        || identity(&metadata) != before
        || metadata.len() != bytes.len() as u64
    {
        return Err(Errno::PERM);
    }
    let mut contents = Vec::with_capacity(bytes.len());
    (&mut file)
        .take((bytes.len() + 1) as u64)
        .read_to_end(&mut contents)
        .map_err(|_| Errno::IO)?;
    if contents != bytes || named_private(dir, leaf, uid)? != Some(before) {
        return Err(Errno::PERM);
    }
    Ok(Some(before))
}

pub(super) fn version(db: &Connection) -> Option<i64> {
    db.pragma_query_value(None, "data_version", |row| row.get(0))
        .ok()
}

pub(super) fn run(path: &Path) -> Option<ExitCode> {
    let uid = rustix::process::geteuid().as_raw();
    let meta = path.symlink_metadata().ok()?;
    if uid == 0 || !private(&meta, uid) {
        return None;
    }
    let parent_path = path.parent()?;
    let parent = directory(parent_path, uid)?;
    let leaf = path.file_name()?;
    let db_id = identity(&meta);
    let initial_companions = companions(&parent, leaf, uid)?;
    let batch = match live_show::inspect_cli_owner_at(path, db_id, eligible) {
        Some(Ok(Some(batch))) => batch,
        _ => return None,
    };
    let work_path = path.with_file_name(suffix(leaf, ".files")).join("sync");
    let failed = || Some(output(FAILURE, ExitCode::FAILURE));
    let uncertain = || Some(output(UNCERTAIN, ExitCode::FAILURE));
    let lock_leaf = suffix(leaf, ".sync.lock");
    let Some(lock) = open_lock(&parent, &lock_leaf, uid) else {
        return failed();
    };
    let owner = || {
        same_directory(&parent, parent_path)
            && named_private(&parent, leaf, uid).ok() == Some(Some(db_id))
            && lock_named(&parent, &lock_leaf, &lock, uid)
    };
    if !owner() {
        return failed();
    }
    let Some(work) = directory(&work_path, uid) else {
        return failed();
    };
    if !work
        .metadata()
        .is_ok_and(|meta| meta.mode() & 0o7777 == 0o700)
    {
        return failed();
    }
    let mut db = match Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ) {
        Ok(db) => db,
        Err(_) => return failed(),
    };
    let deadline = Instant::now() + Duration::from_secs(4);
    db.progress_handler(1000, Some(move || Instant::now() >= deadline));
    if db.busy_timeout(Duration::from_millis(250)).is_err()
        || db
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .is_err()
        || db
            .execute_batch(
                "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
            )
            .is_err()
    {
        return failed();
    }
    let tx = match db.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(_) => return failed(),
    };
    let Some(Some(opened_companions)) = companions(&parent, leaf, uid) else {
        return failed();
    };
    let verify = || {
        owner()
            && same_directory(&work, &work_path)
            && companions(&parent, leaf, uid) == Some(Some(opened_companions))
    };
    let same_batch = || {
        eligible(&tx)
            .ok()
            .flatten()
            .is_some_and(|current| current.jobs == batch.jobs && current.binding == batch.binding)
    };
    if initial_companions.is_some_and(|before| before != opened_companions)
        || !verify()
        || !same_batch()
        || tx
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .ok()
            .as_deref()
            != Some("wal")
    {
        return failed();
    }
    let generation = version(&tx);
    if generation.is_none() {
        return failed();
    }
    let check_files = || {
        batch
            .jobs
            .iter()
            .map(|job| work_file(&work, &job.title, &job.bytes, uid))
            .collect::<Result<Vec<_>, _>>()
    };
    let files = match check_files() {
        Ok(files) => files,
        Err(_) => return failed(),
    };
    if batch.jobs.iter().all(|job| job.stage == "superseded") && files.iter().all(Option::is_none) {
        // No pending mutation: let the established ordinary no-op path run.
        return None;
    }
    for job in &batch.jobs {
        if job.stage != "superseded"
            && tx
                .execute(
                    "UPDATE main.sync_jobs SET stage='superseded' WHERE id=?1 AND stage=?2 AND segment_id=?3 AND revision=?4",
                    rusqlite::params![job.id, job.stage, job.segment, job.revision],
                )
                .ok()
                != Some(1)
        {
            return failed();
        }
    }
    if tx.execute(
        "INSERT INTO main.settings(key,value) VALUES('sync_preflight_errors','[]')
         ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE settings.value IS NOT excluded.value",
        [],
    ).is_err() {
        return failed();
    }
    let status = match archive_status::cli_pretty(&tx, false) {
        Ok(status) => status,
        Err(_) => return failed(),
    };
    if !verify() || check_files().ok().as_ref() != Some(&files) {
        return failed();
    }
    if tx.commit().is_err() || !verify() || version(&db) != generation {
        return uncertain();
    }
    // Matches the established DB-first stale supersession. After a crash a
    // superseded row with exact bytes is eligible to prune this redundant file.
    for (job, file) in batch.jobs.iter().zip(files) {
        let Some(file_id) = file else { continue };
        if version(&db) != generation
            || work_file(&work, &job.title, &job.bytes, uid).ok() != Some(Some(file_id))
            || !verify()
            || rx::unlinkat(&work, job.title.as_str(), AtFlags::empty()).is_err()
            || work.sync_all().is_err()
            || !verify()
            || version(&db) != generation
        {
            return uncertain();
        }
    }
    let Ok(status) = std::str::from_utf8(&status) else {
        return uncertain();
    };
    let indent = status.trim_end().replace('\n', "\n  ");
    Some(output(format!("{{\n  \"completed\": 0,\n  \"deferred\": 0,\n  \"blocked\": [],\n  \"status\": {indent}\n}}\n").as_bytes(),ExitCode::SUCCESS))
}
