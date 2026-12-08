// Actual single-transition archive writer. Never reaches a provider.
// The parent lends its cooperative flock as stdin and passes the request in an
// anonymous memfd. The private directory bounds the filesystem trust model.
use std::{
    ffi::OsString,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

use memory_rust_catalog::valid_archive;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, config::DbConfig,
    params,
};
use rustix::{
    fs::{FlockOperation, Mode, OFlags, SealFlags, fcntl_get_seals, flock, fstat, open},
    io::Errno,
    process::{geteuid, getppid},
};
use serde::{Deserialize, de::DeserializeOwned};

use super::mapped_failure_wire::{Observed, read as exact_ready_witness};

const MAX_PACKET: usize = 48 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    job_id: i64,
    segment: String,
    revision: i64,
    title: String,
    source: String,
    old_sources: String,
    masking_policy: i64,
    attempts: i64,
    retry_bits: u64,
    error: Option<String>,
    failure_phase: Option<String>,
    prior_sources: Option<String>,
    #[serde(default)]
    observed: Option<Observed>,
    #[serde(default)]
    maps: Vec<(String, String, i64)>,
    #[serde(default)]
    archive_instance: Option<String>,
    #[serde(default)]
    binding: Option<[Option<String>; 5]>,
}

fn suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    name.into()
}

fn private(path: &Path, directory: bool) -> Option<Metadata> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.uid() != geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || if directory {
            !metadata.is_dir()
        } else {
            !metadata.is_file() || metadata.nlink() != 1
        }
    {
        return None;
    }
    Some(metadata)
}

fn same(archive: &Path, device: u64, inode: u64) -> Option<()> {
    let m = private(archive, false)?;
    if (m.dev(), m.ino()) != (device, inode) {
        return None;
    }
    private(archive.parent()?, true)?;
    private(&suffix(archive, "-wal"), false)?;
    private(&suffix(archive, "-shm"), false)?;
    Some(())
}

fn fence(path: &Path) -> Option<()> {
    let path = suffix(path, ".sync.lock");
    let expected = private(&path, false)?;
    let stdin = io::stdin();
    let inherited = fstat(&stdin).ok()?;
    if (inherited.st_dev, inherited.st_ino) != (expected.dev(), expected.ino()) {
        return None;
    }
    // Linux fdinfo reports the holder of this exact file description, not
    // merely another process currently contending on the same lock inode.
    let parent = getppid()?.as_raw_pid().to_string();
    let mut status = String::new();
    File::open("/proc/self/fdinfo/0")
        .ok()?
        .take(4097)
        .read_to_string(&mut status)
        .ok()?;
    if status.len() > 4096
        || !status.lines().any(|line| {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            fields.len() == 9
                && fields[0] == "lock:"
                && fields[2..6] == ["FLOCK", "ADVISORY", "WRITE", parent.as_str()]
                && fields[7..] == ["0", "EOF"]
        })
    {
        return None;
    }
    // Observe an already-held external-looking lock using a different open
    // file description. Then require that the inherited description can
    // reacquire it without contention. Never unlock the parent's description.
    let distinct = open(
        &path,
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let actual = fstat(&distinct).ok()?;
    if (actual.st_dev, actual.st_ino) != (expected.dev(), expected.ino())
        || flock(&distinct, FlockOperation::NonBlockingLockExclusive) != Err(Errno::WOULDBLOCK)
    {
        return None;
    }
    flock(&stdin, FlockOperation::NonBlockingLockExclusive).ok()
}

fn finish(input: &Request) -> Option<&'static str> {
    let retry_deadline = f64::from_bits(input.retry_bits);
    if !matches!(input.version, 1..=4)
        || (input.version == 1 && (input.observed.is_some() || !input.maps.is_empty()))
        || (input.version >= 2 && input.observed.is_none())
        || (matches!(input.version, 2 | 3) && input.maps.is_empty())
        || (input.version == 4
            && (!input.maps.is_empty()
                || !matches!(serde_json::from_str::<Vec<String>>(&input.old_sources), Ok(ids) if ids.is_empty())))
        || (input.version == 4) != input.binding.is_some()
        || input.binding.as_ref().is_some_and(|binding| {
            binding[0].as_ref().is_none_or(String::is_empty)
                || binding[1].as_ref().is_none_or(String::is_empty)
                || binding[4].is_some()
        })
        || (input.version == 3)
            != input
                .archive_instance
                .as_ref()
                .is_some_and(|v| !v.is_empty())
        || (input.version == 4 && input.archive_instance.is_some())
        || input.maps.len() > 64
        || input.job_id < 1
        || input.revision < 1
        || input.masking_policy < 1
        || input.attempts < 0
        || !retry_deadline.is_finite()
        || retry_deadline < 0.0
        || input.segment.is_empty()
        || input.source.is_empty()
        || input.title.is_empty()
        || !input.archive.is_absolute()
        || fs::canonicalize(&input.archive).ok()? != input.archive
    {
        return None;
    }
    owner_transaction(&input.archive, input.device, input.inode, |tx| {
        if let Some(binding) = &input.binding {
            for (key, expected) in [
                "notebook_id",
                "archive_instance_id",
                "notebook_identity",
                "storage_path",
                "docs_web_session",
            ]
            .into_iter()
            .zip(binding)
            {
                let actual: Option<String> = tx
                    .query_row(
                        "SELECT value FROM main.settings WHERE key=?1",
                        [key],
                        |row| row.get(0),
                    )
                    .optional()
                    .ok()?;
                if &actual != expected {
                    return Some(false);
                }
            }
        }
        if let Some(instance) = &input.archive_instance {
            let matching: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='archive_instance_id' AND value=?1)",
                [instance],
                |row| row.get(0),
            ).ok()?;
            if !matching {
                return Some(false);
            }
        }
        if let Some(observed) = &input.observed {
            if !observed.supports_cleanup_detach(&input.source, input.masking_policy)
                || exact_ready_witness(tx, input.job_id, &input.source)
                    .ok()?
                    .as_ref()
                    != Some(observed)
            {
                return Some(false);
            }
            for (old, segment, revision) in &input.maps {
                let removed = tx.execute(
                    "DELETE FROM main.source_map WHERE source_id=?1 AND segment_id=?2 AND revision=?3
                     AND source_id!=?4 AND segment_id!=?5
                     AND EXISTS(SELECT 1 FROM json_each(?6) WHERE type='text' AND value=?1)
                     AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key IN
                         ('source-adoption:'||?1,'docs-link-ownership:'||?1))
                     AND (EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?1)
                          OR EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=?1))",
                    params![old, segment, revision, input.source, input.segment, input.old_sources],
                ).ok()?;
                if removed != 1 {
                    return Some(false);
                }
            }
        }
        let changed = tx.execute(
        "UPDATE main.sync_jobs AS j
         SET stage='done',error=NULL,failure_phase=NULL,next_attempt=0
         WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
           AND j.new_source_id=?5 AND j.old_source_ids=?6 AND j.stage='cleanup'
           AND j.attempts=?8 AND j.next_attempt=?9 AND j.error IS ?10
           AND j.failure_phase IS ?11 AND j.prior_source_ids IS ?12
           AND NOT EXISTS (SELECT 1 FROM main.settings cfg
                           WHERE cfg.key IN ('docs_web_session','cold_archive_plan'))
           AND NOT EXISTS (
             SELECT 1 FROM json_each(j.old_source_ids) p JOIN main.source_map old ON old.source_id=p.value
             WHERE old.source_id!=j.new_source_id
               AND NOT EXISTS (SELECT 1 FROM main.checkpoints c
                               WHERE c.key='source-adoption:' || old.source_id)
               AND (EXISTS (SELECT 1 FROM main.registered_sources s WHERE s.source_id=old.source_id)
                    OR EXISTS (SELECT 1 FROM main.source_receipts r WHERE r.source_id=old.source_id)))
           AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                           WHERE h.segment_id=j.segment_id AND h.stage='missing')
           AND EXISTS (
            SELECT 1 FROM main.source_map m JOIN main.source_receipts r
              ON r.source_id=m.source_id AND r.segment_id=m.segment_id AND r.revision=m.revision
            JOIN main.outbound_revisions o
              ON o.segment_id=r.segment_id AND o.revision=r.revision
                AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
            WHERE m.segment_id=j.segment_id AND m.revision=j.revision AND m.source_id=j.new_source_id
              AND r.remote_state='ready' AND r.masking_policy=?7)",
        params![input.job_id, input.segment, input.revision, input.title,
                input.source, input.old_sources, input.masking_policy, input.attempts,
                retry_deadline, input.error, input.failure_phase, input.prior_sources],
    ).ok()?;
        Some(changed == 1)
    })
}

pub(super) fn owner_transaction(
    archive: &Path,
    device: u64,
    inode: u64,
    mutate: impl FnOnce(&Transaction<'_>) -> Option<bool>,
) -> Option<&'static str> {
    let mut database = open_scoped_owner(archive, device, inode)?;
    scoped_owner_transaction(&mut database, archive, device, inode, mutate)
}

pub(super) fn open_scoped_owner(archive: &Path, device: u64, inode: u64) -> Option<Connection> {
    if !archive.is_absolute() || fs::canonicalize(archive).ok()? != archive {
        return None;
    }
    same(archive, device, inode)?;
    fence(archive)?;
    let database = Connection::open_with_flags(
        archive,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    database.busy_timeout(Duration::from_millis(150)).ok()?;
    database
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .ok()?;
    database
        .execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
        )
        .ok()?;
    same(archive, device, inode)?;
    Some(database)
}

/// A reused connection never carries its earlier transaction or authority
/// forward. Every dispatch checks the live path and inherited owner again.
pub(super) fn scoped_owner_transaction(
    database: &mut Connection,
    archive: &Path,
    device: u64,
    inode: u64,
    mutate: impl FnOnce(&Transaction<'_>) -> Option<bool>,
) -> Option<&'static str> {
    scoped_owner_transaction_mut(database, archive, device, inode, |tx| mutate(tx))
}

// Same inherited lease, SQLite and filesystem fences; a caller requiring
// a nested savepoint may borrow the transaction mutably. This never lets
// the closure commit the outer transaction.
pub(super) fn scoped_owner_transaction_mut(
    database: &mut Connection,
    archive: &Path,
    device: u64,
    inode: u64,
    mutate: impl FnOnce(&mut Transaction<'_>) -> Option<bool>,
) -> Option<&'static str> {
    same(archive, device, inode)?;
    fence(archive)?;
    let mut tx = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .ok()?;
    valid_archive(&tx).ok()?;
    let mode: String = tx
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .ok()?;
    let triggers: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')",
            [],
            |r| r.get(0),
        )
        .ok()?;
    if mode != "wal" || triggers {
        return None;
    }
    same(archive, device, inode)?;
    let changed = mutate(&mut tx)?;
    if !changed {
        return Some("conflict");
    }
    same(archive, device, inode)?;
    fence(archive)?;
    tx.commit().ok()?;
    Some("committed")
}

pub(super) fn read_request<T: DeserializeOwned>(fd: &str, expected_memfd: &str) -> Option<T> {
    read_request_limit(fd, expected_memfd, MAX_PACKET)
}

pub(super) fn read_request_limit<T: DeserializeOwned>(
    fd: &str,
    expected_memfd: &str,
    max_packet: usize,
) -> Option<T> {
    let fd: u32 = fd.parse().ok()?;
    if fd < 3 || fd > i32::MAX as u32 {
        return None;
    }
    // Reopen only an inherited anonymous memfd. Never accept named request files.
    let descriptor = PathBuf::from(format!("/proc/self/fd/{fd}"));
    let name = fs::read_link(&descriptor).ok()?;
    if name.as_os_str() != expected_memfd {
        return None;
    }
    let file = File::open(descriptor).ok()?;
    if !fcntl_get_seals(&file)
        .ok()?
        .contains(SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE)
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take((max_packet + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > max_packet || bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let input = read_request(fd, "/memfd:memory-finish-cleanup (deleted)")?;
    let status = finish(&input)?;
    writeln!(output, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    output.flush().ok()
}
