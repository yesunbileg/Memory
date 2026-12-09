//! Initialize an empty private archive without taking ownership of an existing one.

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const BASE: &str = include_str!("../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../src/ai_memory/archive-schema-revisions.sql");
const FAILURE: &str = "archive_initialization_failed";
const DURABILITY: &str = "archive_initialization_durability_unconfirmed";
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut path = self.0.as_os_str().to_owned();
            path.push(suffix);
            let _ = fs::remove_file(path);
        }
    }
}

fn vacant(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
}

fn no_sidecars(path: &Path) -> bool {
    ["-wal", "-shm", "-journal"].into_iter().all(|suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        vacant(Path::new(&name))
    })
}

fn safe_container(directory: &Path, uid: u32) -> bool {
    if directory.canonicalize().ok().as_deref() != Some(directory) {
        return false;
    }
    directory.ancestors().enumerate().all(|(index, parent)| {
        parent.symlink_metadata().is_ok_and(|entry| {
            entry.is_dir()
                && (entry.uid() == 0 || entry.uid() == uid)
                && (entry.mode() & 0o022 == 0 || entry.mode() & 0o1000 != 0)
                && (index != 0 || entry.uid() == uid && entry.mode() & 0o022 == 0)
        })
    })
}

// Match the portable Store's UUID v4 hex representation. The identity
// is allocated in the staged transaction, never by opening an old archive.
fn fresh_instance_id() -> Result<String, &'static str> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|_| FAILURE)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    Ok(bytes
        .into_iter()
        .flat_map(|b| [HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]])
        .map(char::from)
        .collect())
}

/// None means the path was not selected and no archive was modified.
/// The native owner never opens an existing database for writes.
/// Do not retry through a second writer after an uncertain publication.
pub fn create_empty(
    path: &Path,
    notebook: Option<&str>,
    storage: Option<&str>,
) -> Result<Option<Vec<u8>>, &'static str> {
    let uid = rustix::process::geteuid().as_raw();
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    if uid == 0 || !path.is_absolute() || !vacant(path) {
        return Ok(None);
    }
    // Support the stock data/ directory on a fresh install. Deeper missing
    // trees still use the portable owner instead of guessing permissions.
    if vacant(parent) {
        let Some(container) = parent.parent().filter(|p| safe_container(p, uid)) else {
            return Ok(None);
        };
        let parent_guard = File::open(container).map_err(|_| FAILURE)?;
        match fs::DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => parent_guard.sync_all().map_err(|_| FAILURE)?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(FAILURE),
        }
    }
    if !safe_container(parent, uid) {
        return Ok(None);
    }
    if !no_sidecars(path) {
        return Err("archive_initialization_sidecars_present");
    }
    let directory = File::open(parent).map_err(|_| FAILURE)?;
    let identity = directory.metadata().map_err(|_| FAILURE)?;
    let stage = parent.join(format!(
        ".memory-init-rust-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&stage)
        .map_err(|_| FAILURE)?;
    let stage = Staged(stage);
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|_| FAILURE)?;
    let mut db = Connection::open_with_flags(
        &stage.0,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| FAILURE)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")
        .map_err(|_| FAILURE)?;
    let mode: String = db
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .map_err(|_| FAILURE)?;
    if mode != "wal" {
        return Err(FAILURE);
    }
    let report = {
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| FAILURE)?;
        tx.execute_batch(BASE).map_err(|_| FAILURE)?;
        tx.execute_batch(REVISIONS).map_err(|_| FAILURE)?;
        tx.pragma_update(None, "user_version", crate::SCHEMA_VERSION)
            .map_err(|_| FAILURE)?;
        tx.execute(
            "INSERT INTO settings(key,value) VALUES('archive_instance_id',?1)",
            [serde_json::to_string(&fresh_instance_id()?).map_err(|_| FAILURE)?],
        )
        .map_err(|_| FAILURE)?;
        for (name, value) in [("notebook_id", notebook), ("storage_path", storage)] {
            if let Some(text) = value {
                tx.execute(
                    "INSERT INTO settings(key,value) VALUES(?1,?2)",
                    rusqlite::params![name, serde_json::to_string(text).map_err(|_| FAILURE)?],
                )
                .map_err(|_| FAILURE)?;
            }
        }
        crate::valid_archive(&tx)?;
        let report = crate::archive_status::cli_pretty(&tx, false)?;
        tx.commit().map_err(|_| FAILURE)?;
        report
    };
    let checkpoint: i64 = db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .map_err(|_| FAILURE)?;
    if checkpoint != 0 {
        return Err(FAILURE);
    }
    db.close().map_err(|_| FAILURE)?;
    file.sync_all().map_err(|_| FAILURE)?;
    if !parent
        .symlink_metadata()
        .is_ok_and(|m| m.dev() == identity.dev() && m.ino() == identity.ino())
        || !no_sidecars(path)
    {
        return Err(FAILURE);
    }
    match fs::hard_link(&stage.0, path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(None),
        Err(_) => return Err(FAILURE),
    }
    directory.sync_all().map_err(|_| DURABILITY)?;
    Ok(Some(report))
}

/// Migrate a private, closed archive whose exclusive ownership is established
/// by the caller. Not live writer admission. The v1 recovery copy is durable
/// before DDL begins; an error rolls back the original transaction.
pub fn migrate_private_archive(path: &Path) -> Result<(), &'static str> {
    let uid = rustix::process::geteuid().as_raw();
    let parent = path.parent().ok_or(FAILURE)?;
    let before = path.symlink_metadata().map_err(|_| FAILURE)?;
    if uid == 0
        || !path.is_absolute()
        || !safe_container(parent, uid)
        || !before.is_file()
        || before.uid() != uid
        || before.nlink() != 1
        || before.mode() & 0o7777 != 0o600
        || !no_sidecars(path)
    {
        return Err("archive_migration_owner_required");
    }
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| FAILURE)?;
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.dev() == before.dev() && m.ino() == before.ino())
    {
        return Err(FAILURE);
    }
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")
        .map_err(|_| FAILURE)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| FAILURE)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| FAILURE)?;
    validate_migration_schema(&tx, version)?;
    if version == 1 {
        let mut random = [0u8; 4];
        File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut random))
            .map_err(|_| FAILURE)?;
        let mut name = path.file_name().ok_or(FAILURE)?.to_owned();
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        name.push(format!(".pre-v2-{suffix}.sqlite"));
        let mut prior = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| FAILURE)?;
        prior
            .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
            .map_err(|_| FAILURE)?;
        let read = prior.transaction().map_err(|_| FAILURE)?;
        read.query_row("SELECT count(*) FROM main.settings", [], |r| {
            r.get::<_, i64>(0)
        })
        .map_err(|_| FAILURE)?;
        crate::backup_archive::copy_pre_v2(&read, &parent.join(name))?;
        read.rollback().map_err(|_| FAILURE)?;
        File::open(parent)
            .and_then(|f| f.sync_all())
            .map_err(|_| FAILURE)?;
    }
    upgrade_schema(&tx, Some(path))?;
    tx.commit().map_err(|_| FAILURE)?;
    db.close().map_err(|_| DURABILITY)?;
    File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(|_| DURABILITY)?;
    Ok(())
}

fn validate_migration_schema(
    tx: &rusqlite::Transaction<'_>,
    version: i64,
) -> Result<(), &'static str> {
    if !matches!(version, 1..=3) {
        return Err("unsupported_schema");
    }
    let (base, unsafe_objects): (i64, bool) = tx.query_row(
        "SELECT (SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name IN
         ('conversations','messages','segments','segment_messages','segment_metadata','segment_parents','source_map','sync_jobs','checkpoints','settings')),
         EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger' OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))",
         [], |r| Ok((r.get(0)?,r.get(1)?))).map_err(|_| FAILURE)?;
    if base != 10 || unsafe_objects {
        return Err("not_memory_archive");
    }
    Ok(())
}

pub(crate) fn upgrade_schema(
    tx: &rusqlite::Transaction<'_>,
    source: Option<&Path>,
) -> Result<(), &'static str> {
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| FAILURE)?;
    validate_migration_schema(tx, version)?;
    if version == 3 {
        return crate::valid_archive(tx);
    }
    if version == 1 {
        let source = source.ok_or("unsupported_schema")?;
        tx.execute_batch(REVISIONS).map_err(|_| FAILURE)?;
        recover_v1_jobs(tx, source)?;
    }
    let consent: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('conversations','main') WHERE name='consent')", [], |r|r.get(0)).map_err(|_| FAILURE)?;
    if consent {
        tx.execute_batch("ALTER TABLE main.conversations DROP COLUMN consent;")
            .map_err(|_| FAILURE)?;
    }
    tx.execute_batch("DROP TABLE IF EXISTS main.retained_segments; DROP TABLE IF EXISTS main.retained_sources; DELETE FROM main.settings WHERE key='default_publication_v3';").map_err(|_| FAILURE)?;
    tx.pragma_update(None, "user_version", crate::SCHEMA_VERSION)
        .map_err(|_| FAILURE)?;
    crate::valid_archive(tx)?;
    let healthy: bool = tx.query_row("SELECT (SELECT quick_check FROM pragma_quick_check LIMIT 1)='ok' AND NOT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",[],|r|r.get(0)).map_err(|_| FAILURE)?;
    if !healthy {
        return Err(FAILURE);
    }
    Ok(())
}

fn legacy_digest(text: &str) -> Result<String, &'static str> {
    use sha2::{Digest, Sha256};
    let encoded = serde_json::to_vec(text).map_err(|_| FAILURE)?;
    Ok(format!("{:x}", Sha256::digest(encoded)))
}

fn recover_v1_jobs(tx: &rusqlite::Transaction<'_>, source: &Path) -> Result<(), &'static str> {
    let mut query = tx.prepare("SELECT id,segment_id,revision,title FROM main.sync_jobs WHERE stage NOT IN ('done','superseded','cleanup')").map_err(|_| FAILURE)?;
    let jobs = query
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(|_| FAILURE)?;
    let mut workspace = source.as_os_str().to_owned();
    workspace.push(".files");
    let workspace = PathBuf::from(workspace);
    let parent = source.parent().ok_or(FAILURE)?;
    for job in jobs {
        let (id, segment, revision, title) = job.map_err(|_| FAILURE)?;
        let prefix = format!("{segment}-r{revision}-");
        let valid = segment
            .strip_prefix("SEG-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            && revision >= 0
            && title
                .strip_prefix(&prefix)
                .and_then(|s| s.strip_suffix(".md"))
                .is_some_and(|s| {
                    s.len() == 16
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                });
        if !valid {
            continue;
        }
        let mut bytes = None;
        for dir in [workspace.join("sync"), parent.join("sync")] {
            if dir.canonicalize().ok().as_deref() != Some(dir.as_path()) {
                continue;
            }
            let file = dir.join(&title);
            let Ok(fd) = rustix::fs::open(
                &file,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            ) else {
                continue;
            };
            let file = File::from(fd);
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                continue;
            }
            let mut candidate = Vec::new();
            file.take(32 * 1024 * 1024 + 1)
                .read_to_end(&mut candidate)
                .map_err(|_| FAILURE)?;
            if candidate.len() > 32 * 1024 * 1024 {
                return Err("archive_migration_snapshot_too_large");
            }
            if let Ok(text) = std::str::from_utf8(&candidate) {
                if title == format!("{prefix}{}.md", &legacy_digest(text)?[..16]) {
                    bytes = Some(candidate);
                    break;
                }
            }
        }
        if bytes.is_none() {
            bytes = reconstruct_legacy(tx, &segment, revision, &title, &prefix)?;
        }
        if let Some(bytes) = bytes {
            tx.execute(
                "INSERT INTO main.legacy_job_snapshots VALUES(?1,?2,?3)",
                rusqlite::params![id, title, bytes],
            )
            .map_err(|_| FAILURE)?;
        }
    }
    Ok(())
}

fn reconstruct_legacy(
    tx: &rusqlite::Transaction<'_>,
    segment: &str,
    revision: i64,
    title: &str,
    prefix: &str,
) -> Result<Option<Vec<u8>>, &'static str> {
    use rusqlite::OptionalExtension;
    let record: Option<(String,String)> = tx.query_row("SELECT created_at,content_hash FROM main.segments WHERE id=?1 AND revision=?2 AND content_hash!=''",rusqlite::params![segment,revision],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(|_| FAILURE)?;
    let Some((created, hash)) = record else {
        return Ok(None);
    };
    let Some(original) = render_legacy(tx, segment, &created) else {
        return Ok(None);
    };
    if legacy_digest(&original)? != hash {
        return Ok(None);
    }
    if title == format!("{prefix}{}.md", &legacy_digest(&original)?[..16]) {
        return Ok(Some(original.into_bytes()));
    }
    // Historical recovery only: never use this to prepare fresh outbound data.
    if let Ok(masked) = crate::privacy::redact_sensitive(&original) {
        if title == format!("{prefix}{}.md", &legacy_digest(&masked)?[..16]) {
            return Ok(Some(masked.into_bytes()));
        }
    }
    Ok(None)
}

// Historical local Markdown framing; only used after both digest witnesses match.
struct LegacyMessage {
    conversation: String,
    sequence: i64,
    role: String,
    kind: String,
    stamp: Option<String>,
    text: String,
}

fn yaml_field(value: &serde_json::Value) -> String {
    if let serde_json::Value::Array(list) = value {
        // Python json.dumps uses a space after array separators.
        format!(
            "[{}]",
            list.iter()
                .map(serde_json::Value::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        value.to_string()
    }
}

fn render_legacy(tx: &Connection, id: &str, created: &str) -> Option<String> {
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::fmt::Write as _;
    const FIELDS: [&str; 10] = [
        "id",
        "external_id",
        "platform",
        "account",
        "title",
        "models",
        "project",
        "created_at",
        "updated_at",
        "source_url",
    ];
    let budget = 32 * 1024 * 1024;
    let (count, bytes): (u64,u64) = tx.query_row(
        "SELECT count(*),coalesce(sum(length(CAST(m.text AS BLOB))),0) FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id WHERE sm.segment_id=?1",
        [id], |r|Ok((r.get(0)?,r.get(1)?))).ok()?;
    if count > 20_000 || bytes > budget as u64 {
        return None;
    }
    let mut stmt = tx
        .prepare(
            "SELECT m.conversation_id,m.sequence,m.role,m.kind,m.timestamp,m.text
           FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
           JOIN main.conversations c ON c.id=m.conversation_id WHERE sm.segment_id=?1
           ORDER BY sm.position",
        )
        .ok()?;
    let rows: Vec<_> = stmt
        .query_map([id], |r| {
            Ok(LegacyMessage {
                conversation: r.get(0)?,
                sequence: r.get(1)?,
                role: r.get(2)?,
                kind: r.get(3)?,
                stamp: r.get(4)?,
                text: r.get(5)?,
            })
        })
        .ok()?
        .collect::<Result<_, _>>()
        .ok()?;
    let mut groups = BTreeMap::<&str, Vec<&LegacyMessage>>::new();
    for row in &rows {
        groups.entry(&row.conversation).or_default().push(row);
    }
    for members in groups.values_mut() {
        members.sort_by_key(|row| std::cmp::Reverse(row.sequence));
    }
    let mut summaries = BTreeMap::<&str, Value>::new();
    let mut markdown = format!(
        "---\nschema: 1\nsegment_id: {id}\ncreated_at: {}\ntimezone: Asia/Ulaanbaatar\n---\n\n# {id}\n\n",
        json!(created)
    );
    let mut previous = None;
    for (index, slot) in rows.iter().enumerate() {
        if index > 0 {
            markdown.push('\n');
        }
        let key = slot.conversation.as_str();
        let row = groups.get_mut(key)?.pop()?;
        if previous != Some(key) {
            if !summaries.contains_key(key) {
                summaries.insert(key, crate::local_archive_build::metadata(tx, id, key)?);
            }
            let values = &summaries[key];
            write!(markdown, "## {key}\n\n```yaml\n").ok()?;
            for field in FIELDS {
                let name = if field == "id" {
                    "conversation_id"
                } else {
                    field
                };
                writeln!(markdown, "{name}: {}", yaml_field(&values[field])).ok()?;
            }
            markdown.push_str("```\n\n");
            previous = Some(key);
        }
        let role = match row.role.as_str() {
            "user" => "User",
            "assistant" => "Assistant",
            _ => return None,
        };
        let kind = match row.kind.as_str() {
            "text" => "",
            "progress" => " · Progress",
            "thinking_summary" => " · Thinking Summary",
            _ => return None,
        };
        if row.sequence <= 0 {
            return None;
        }
        write!(
            markdown,
            "### {key} · {:04} · {role}{kind} · {}\n\n{}\n\n---\n",
            row.sequence,
            row.stamp
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Unknown"),
            row.text,
        )
        .ok()?;
        if markdown.len() > budget {
            return None;
        }
    }
    Some(markdown)
}
