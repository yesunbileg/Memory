//! One-shot local lifecycle ingress. This contract is intentionally not collect:
//! the hook writes Store's transcript/ranks, but no donor/failure checkpoints.

use std::{
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open},
    process::geteuid,
};
use serde_json::Value;

use super::lifecycle_codex_index;
use crate::import::PreparedConversation;

use super::{
    DetachedImportError, Result,
    codex_first_rollout::{
        capture_closed_rollout, capture_indexed_rollout, check_archive_file, closed_companion,
        private_file, ranks, reviewed,
    },
    codex_rollout_decode, insert_conversation, matched_conversation, matched_prefix, model_bytes,
    offline_state, opencode_configured_local,
    opencode_json_rollout::sqlite_image,
    opencode_sqlite_decode, prepare_packet, storage, version, write_settings,
};

pub const EVENT_LIMIT: usize = 16 * 1024 * 1024;

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Codex,
    OpenCode,
}

pub enum Outcome {
    /// Declined before a selected write; replay original stdin to compatibility.
    Portable,
    /// Legacy hook success has an empty stdout/stderr and exit 0.
    Complete,
    /// Selected write refused (possibly unconfirmed commit). No alternate writer.
    Failed,
}

type Witness = (String, String);

fn source_bytes(platform: Platform, source: &Path) -> Result<(Witness, Vec<u8>)> {
    match platform {
        Platform::Codex if lifecycle_codex_index::codex_home(source).is_some() => {
            capture_indexed_rollout(source.to_owned())
        }
        Platform::Codex => capture_closed_rollout(source.to_owned()),
        Platform::OpenCode => sqlite_image(source),
    }
}

fn private_archive() -> Option<PathBuf> {
    if geteuid().as_raw() == 0 {
        return None;
    }
    Some(
        env::current_dir()
            .ok()?
            .canonicalize()
            .ok()?
            .join("data/conversations.sqlite"),
    )
}

/// A cheap preflight used before consuming stdin. This is not writer authority.
pub fn might_admit(archive: &Path) -> bool {
    let Some(expected) = private_archive() else {
        return false;
    };
    let Ok(actual) = fs::symlink_metadata(archive) else {
        return false;
    };
    archive == expected && check_archive_file(archive, (actual.dev(), actual.ino())).is_ok()
}

fn eligible_state(tx: &Transaction<'_>) -> Result<Option<String>> {
    opencode_configured_local::verify_canonical_schema(tx)?;
    let uncertain = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.segment_messages)
             OR EXISTS(SELECT 1 FROM main.segment_metadata)
             OR EXISTS(SELECT 1 FROM main.segment_parents)
             OR EXISTS(SELECT 1 FROM temp.sqlite_schema)",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if uncertain {
        return Err(NO);
    }
    let has_notebook = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='notebook_id')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if has_notebook {
        return opencode_configured_local::snapshot(tx, false).map(Some);
    }
    offline_state(tx)?;
    let unknown = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings
       WHERE key NOT IN ('receipt_key','archive_instance_id','tui_auto_sync','import_failures')
          OR (key='tui_auto_sync' AND value<>'false')
          OR (key='import_failures' AND value<>'[]'))",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if unknown {
        return Err(NO);
    }
    Ok(None)
}

/// Admit only the entire exact previously materialized local hook session.
/// There is no hook donor receipt that could authorize adopting a suffix
/// from this pathname, and unknown checkpoints must never be rewritten.
fn exact_replay(
    tx: &Transaction<'_>,
    c: Option<&PreparedConversation<'_>>,
    rank: Option<&(String, String)>,
) -> Result<bool> {
    let counts: (usize, usize, usize) = tx
        .query_row(
            "SELECT (SELECT count(*) FROM main.conversations),
          (SELECT count(*) FROM main.messages),(SELECT count(*) FROM main.checkpoints)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(storage)?;
    if counts == (0, 0, 0) {
        return Ok(false);
    }
    let c = c.ok_or(NO)?;
    let version_count = c
        .messages
        .iter()
        .filter(|message| version(c, message).is_some())
        .count();
    let rank_count = if rank.is_some() {
        2 + c.messages.len()
    } else {
        0
    };
    if counts != (1, c.messages.len(), rank_count + version_count)
        || matched_conversation(tx, c, &model_bytes(&c.models))?
            .is_none_or(|row| row.clock_advanced)
    {
        return Err(NO);
    }
    let prefix = matched_prefix(tx, c, false, None)?;
    if prefix.length != c.messages.len()
        || !prefix.advance_versions.is_empty()
        || !prefix.restore_versions.is_empty()
    {
        return Err(NO);
    }
    if let Some((rank, order)) = rank {
        let mut witness = tx
            .prepare_cached("SELECT value FROM main.checkpoints WHERE key=?1")
            .map_err(storage)?;
        let mut exact = |key: String, expected: &str| -> Result<()> {
            let actual: Option<String> = witness
                .query_row([key], |r| r.get(0))
                .optional()
                .map_err(storage)?;
            if actual.as_deref() != Some(expected) {
                return Err(NO);
            }
            Ok(())
        };
        exact(format!("codex-order:{}", c.id), order)?;
        exact(format!("codex-meta-rank:{}", c.id), rank)?;
        for message in &c.messages {
            exact(format!("codex-message-rank:{}", message.id), rank)?;
        }
    }
    Ok(true)
}

fn try_write(
    archive: &Path,
    source: Option<&Path>,
    platform: Platform,
    selected_session: &str,
    selected: &mut bool,
) -> Result<()> {
    if !might_admit(archive) {
        return Err(NO);
    }
    let source_data = source
        .map(|path| source_bytes(platform, path))
        .transpose()?;
    let mut records = source_data
        .as_ref()
        .map(|(_, bytes)| match platform {
            Platform::Codex => codex_rollout_decode::decode(bytes),
            Platform::OpenCode => opencode_sqlite_decode::decode_sqlite(bytes),
        })
        .transpose()?;
    let index_home = match platform {
        Platform::Codex => source.and_then(lifecycle_codex_index::codex_home),
        Platform::OpenCode => None,
    };
    let index = index_home
        .map(|home| {
            let [record] = records.as_mut().ok_or(NO)?.as_mut_slice() else {
                return Err(NO);
            };
            // The event must authorize this exact decoded rollout ID before the
            // optional index is allowed to materialize any source metadata.
            if record["external_id"].as_str() != Some(selected_session) {
                return Err(NO);
            }
            let index = lifecycle_codex_index::witness(home, selected_session)?;
            index.enrich(record)?;
            Ok(index)
        })
        .transpose()?;
    let c = match (&records, platform) {
        (Some(rows), Platform::Codex) => Some(reviewed(rows)?),
        (Some(rows), Platform::OpenCode) => {
            let [c]: [_; 1] = prepare_packet(rows)?.try_into().map_err(|_| NO)?;
            if c.platform != "opencode"
                || c.account != "local"
                || c.messages.is_empty()
                || c.messages
                    .iter()
                    .enumerate()
                    .any(|(i, m)| i64::try_from(i + 1) != Ok(m.sequence))
            {
                return Err(NO);
            }
            Some(c)
        }
        (None, _) => None,
    };
    if c.as_ref()
        .is_some_and(|c| c.external_id != selected_session)
    {
        // Legacy OpenCode can return no visible rows for a missing session.
        // Do not reinterpret that caller selection using whole-donor semantics.
        return Err(NO);
    }
    let archive_stat = fs::symlink_metadata(archive).map_err(|_| NO)?;
    let id = (archive_stat.dev(), archive_stat.ino());
    let lock_path = closed_companion(archive, ".sync.lock");
    let lock = open(
        &lock_path,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|_| NO)?;
    let lock_metadata = |p: &Path| {
        let m = fs::symlink_metadata(p).ok()?;
        private_file(&m).then_some((m.dev(), m.ino()))
    };
    let stat = rustix::fs::fstat(&lock).map_err(|_| NO)?;
    let expected_lock = Some((stat.st_dev, stat.st_ino));
    if lock_metadata(&lock_path) != expected_lock {
        return Err(NO);
    }
    flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(|_| NO)?;
    let verify_path = || -> Result<()> {
        if lock_metadata(&lock_path) != expected_lock {
            return Err(NO);
        }
        check_archive_file(archive, id)
    };
    verify_path()?;
    let mut owner = Connection::open_with_flags(
        archive,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(storage)?;
    owner
        .busy_timeout(Duration::from_millis(250))
        .map_err(storage)?;
    let deadline = Instant::now() + Duration::from_secs(8);
    owner.progress_handler(1_000, Some(move || Instant::now() >= deadline));
    owner
        .execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .map_err(storage)?;
    write_settings(&owner, "wal")?;
    let tx = owner
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    let binding = eligible_state(&tx)?;
    let codex_rank = match (&c, platform) {
        (Some(c), Platform::Codex) => Some(ranks(c)?),
        _ => None,
    };
    let replay = exact_replay(&tx, c.as_ref(), codex_rank.as_ref())?;
    // The transaction admitted a concrete local-only operation. From here
    // a changed source/path or storage fault must not select another writer.
    *selected = true;
    verify_path()?;
    let verify_source = || -> Result<()> {
        if let (Some(source), Some((expected, _))) = (source, &source_data) {
            if &source_bytes(platform, source)?.0 != expected {
                return Err(NO);
            }
        }
        if let (Some(home), Some(admitted)) = (index_home, &index) {
            if &lifecycle_codex_index::witness(home, selected_session)? != admitted {
                return Err(NO);
            }
        }
        Ok(())
    };
    verify_source()?;
    let Some(c) = c else {
        tx.rollback().map_err(storage)?;
        return Ok(());
    };
    let checkpoint = |key: &str, value: &str| -> Result<()> {
        tx.execute(
            "INSERT OR REPLACE INTO main.checkpoints VALUES (?1,?2)",
            params![key, value],
        )
        .map_err(storage)?;
        Ok(())
    };
    // On exact replay, Store still replaces those same checkpoint keys in
    // this order. Reproduce SQLite rowids too, without touching transcript
    // rows, conversation revision or provider state.
    if let Some((rank, order)) = &codex_rank {
        checkpoint(&format!("codex-order:{}", c.id), order)?;
        checkpoint(&format!("codex-meta-rank:{}", c.id), rank)?;
    }
    if !replay {
        insert_conversation(&tx, &c, &model_bytes(&c.models))?;
    }
    for m in &c.messages {
        if let Some((rank, _)) = &codex_rank {
            checkpoint(&format!("codex-message-rank:{}", m.id), rank)?;
        }
        if !replay {
            tx.execute("INSERT INTO main.messages(id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash)
                        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                        params![m.id,c.id,m.native_id,m.sequence,m.role,m.kind,m.text,m.timestamp,m.model,m.content_hash]).map_err(storage)?;
        }
        if let Some(clock) = version(&c, m) {
            checkpoint(&format!("message-version:{}", m.id), clock)?;
        }
    }
    verify_source()?;
    verify_path()?;
    if let Some(binding) = binding {
        opencode_configured_local::witness(&tx, &binding, false)?;
    } else {
        offline_state(&tx)?;
    }
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)
}

pub fn run(
    archive: &Path,
    platform: Platform,
    open_source: Option<&Path>,
    event: &[u8],
) -> Outcome {
    // Preserve the legacy open-and-validate ordering for over-limit input.
    // The caller retains exactly limit+1 bytes, all Python will ever read.
    if event.len() > EVENT_LIMIT {
        return Outcome::Portable;
    }
    let parsed = (|| {
        let value: Value = serde_json::from_slice(event).ok()?;
        let id = value.get("session_id")?.as_str()?;
        if !(1..=512).contains(&id.chars().count()) {
            return None;
        }
        let source = match platform {
            Platform::Codex if value.get("hook_event_name")?.as_str()? == "Stop" => {
                match value.get("transcript_path")? {
                    Value::Null => None,
                    Value::String(path) if path.ends_with(".jsonl") => Some(PathBuf::from(path)),
                    _ => return None,
                }
            }
            Platform::OpenCode if value.get("event")?.as_str()? == "session.idle" => {
                Some(open_source?.to_owned())
            }
            _ => return None,
        };
        Some((id.to_owned(), source))
    })();
    let Some((id, source)) = parsed else {
        return Outcome::Portable;
    };
    let mut selected = false;
    match try_write(archive, source.as_deref(), platform, &id, &mut selected) {
        Ok(()) => Outcome::Complete,
        Err(_) if selected => Outcome::Failed,
        Err(_) => Outcome::Portable,
    }
}
