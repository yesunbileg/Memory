//! Explicitly reviewed first Codex collect + source receipt in a private
//! local WAL owner. No general Codex or provider-bound import admission.

use super::{
    DetachedImportError, Result, insert_conversation, matched_conversation, matched_prefix,
    model_bytes, offline_state, require_no_alternate, storage, version, write_settings,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open},
    process::geteuid,
};
use serde::Deserialize;
use serde_json::{Value, json, ser::Formatter};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(test)]
use std::{thread, time::Instant};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
#[cfg(test)]
const MARKER: &str = "memory-codex-first-test-only";
const MAX: u64 = 16 * 1024 * 1024;

struct PythonSeparator;
impl Formatter for PythonSeparator {
    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
}

// Python rank/fingerprint JSON defaults to ensure_ascii=True, including
// escaping supplementary-plane characters via UTF-16 surrogate pairs.
pub(super) fn python_json(value: &Value, compact: bool) -> Result<String> {
    use serde::Serialize as _;
    use std::fmt::Write as _;
    let mut encoded = Vec::new();
    if compact {
        serde_json::to_writer(&mut encoded, value).map_err(|_| NO)?;
    } else {
        value
            .serialize(&mut serde_json::Serializer::with_formatter(
                &mut encoded,
                PythonSeparator,
            ))
            .map_err(|_| NO)?;
    }
    let encoded = String::from_utf8(encoded).map_err(|_| NO)?;
    if encoded.len() > MAX as usize {
        return Err(NO);
    }
    if encoded.is_ascii() && !encoded.as_bytes().contains(&0x7f) {
        return Ok(encoded);
    }
    let mut ascii = String::with_capacity(encoded.len());
    for ch in encoded.chars() {
        if (ch as u32) < 0x7f {
            ascii.push(ch);
        } else {
            for u in ch.encode_utf16(&mut [0; 2]) {
                write!(ascii, "\\u{u:04x}").map_err(|_| NO)?;
            }
        }
        if ascii.len() > MAX as usize {
            return Err(NO);
        }
    }
    Ok(ascii)
}

pub(super) fn sha256(raw: &[u8]) -> String {
    format!("{:x}", Sha256::digest(raw))
}

pub(super) fn private_file(meta: &fs::Metadata) -> bool {
    meta.is_file()
        && meta.mode() & 0o7777 == 0o600
        && meta.nlink() == 1
        && meta.uid() == geteuid().as_raw()
}

pub(super) fn identity(meta: &fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (
        meta.dev(),
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

struct ClosedSource {
    path: PathBuf,
    file: File,
    directory_root: Option<PathBuf>,
}

impl ClosedSource {
    fn open(path: PathBuf) -> Result<Self> {
        Self::open_scoped(path, false)
    }

    fn open_scoped(path: PathBuf, indexed: bool) -> Result<Self> {
        if !path.is_absolute()
            || path.canonicalize().ok().as_deref() != Some(&path)
            || path.extension().is_none_or(|ext| ext != "jsonl")
            || (!indexed
                && path.ancestors().any(|part| {
                    part.file_name().is_some_and(|p| {
                        matches!(p.to_str(), Some("sessions" | "archived_sessions"))
                    })
                }))
        {
            return Err(NO);
        }
        let parent = path.parent().ok_or(NO)?;
        let meta = fs::symlink_metadata(parent).map_err(|_| NO)?;
        if !meta.is_dir() || meta.mode() & 0o7777 != 0o700 || meta.uid() != geteuid().as_raw() {
            return Err(NO);
        }
        let file = File::from(
            open(
                &path,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| NO)?,
        );

        Ok(Self {
            path,
            file,
            directory_root: None,
        })
    }

    fn receipt_key(&self) -> Result<String> {
        if let Some(root) = &self.directory_root {
            let relative = self.path.file_name().and_then(|p| p.to_str()).ok_or(NO)?;
            return Ok(format!(
                "codex:local:{}:{relative}",
                root.to_str().ok_or(NO)?
            ));
        }
        Ok(format!("codex:local:{}", self.path.to_str().ok_or(NO)?))
    }

    fn witness(&mut self) -> Result<(String, String)> {
        self.witness_bytes(|_| {})
    }

    fn witness_bytes(&mut self, mut observe: impl FnMut(&[u8])) -> Result<(String, String)> {
        let named = fs::symlink_metadata(&self.path).map_err(|_| NO)?;
        let at_start = self.file.metadata().map_err(|_| NO)?;
        if !private_file(&at_start)
            || !private_file(&named)
            || identity(&named) != identity(&at_start)
            || at_start.size() > MAX
        {
            return Err(NO);
        }
        self.file.seek(SeekFrom::Start(0)).map_err(|_| NO)?;
        let mut bounded = (&mut self.file).take(MAX + 1);
        let mut hash = Sha256::new();
        let mut buffer = [0_u8; 32 * 1024];
        let mut length = 0_u64;
        loop {
            let n = bounded.read(&mut buffer).map_err(|_| NO)?;
            if n == 0 {
                break;
            }
            length += n as u64;
            hash.update(&buffer[..n]);
            observe(&buffer[..n]);
        }
        if length != at_start.size()
            || identity(&self.file.metadata().map_err(|_| NO)?) != identity(&at_start)
            || identity(&fs::symlink_metadata(&self.path).map_err(|_| NO)?) != identity(&at_start)
        {
            return Err(NO);
        }
        let ns = |sec: i64, partial: i64| {
            sec.checked_mul(1_000_000_000)
                .and_then(|n| n.checked_add(partial))
                .ok_or(NO)
        };
        let path = self
            .path
            .to_str()
            .filter(|text| text.is_ascii())
            .ok_or(NO)?;
        let base = self.path.file_name().and_then(|s| s.to_str()).ok_or(NO)?;
        let stamp = json!([
            base,
            [
                path,
                at_start.ino(),
                at_start.size(),
                ns(at_start.mtime(), at_start.mtime_nsec())?,
                ns(at_start.ctime(), at_start.ctime_nsec())?
            ]
        ]);
        Ok((
            sha256(python_json(&stamp, false)?.as_bytes()),
            format!("{:x}", hash.finalize()),
        ))
    }
}

/// Capture a bounded exact byte snapshot with the same physical source
/// witness used by the writer, for the separate read-only decoder.
pub(super) fn capture_closed_rollout(path: PathBuf) -> Result<((String, String), Vec<u8>)> {
    private_ancestors(path.parent().ok_or(NO)?)?;
    let mut source = ClosedSource::open(path)?;
    snapshot_rollout(&mut source)
}

pub(super) fn capture_indexed_rollout(path: PathBuf) -> Result<((String, String), Vec<u8>)> {
    private_ancestors(path.parent().ok_or(NO)?)?;
    let mut source = ClosedSource::open_scoped(path, true)?;
    snapshot_rollout(&mut source)
}

fn snapshot_rollout(source: &mut ClosedSource) -> Result<((String, String), Vec<u8>)> {
    let mut raw = Vec::new();
    let binding = source.witness_bytes(|chunk| raw.extend_from_slice(chunk))?;
    Ok((binding, raw))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Packet {
    fingerprint: String,
    content_sha256: String,
    #[serde(default)]
    fresh_only: bool,
    #[serde(default)]
    replay_only: bool,
    #[serde(default)]
    append_from: Option<String>,
    #[serde(default)]
    configured_local: Option<String>,
    #[serde(default)]
    scoped_local: bool,
    normalized: Option<Vec<Value>>,
    // Marks a synthetic condition at the actual post-write/precommit seam.
    #[cfg(test)]
    wait_after_writes: bool,
    #[cfg(test)]
    wait_after_commit: bool,
}

fn known_id(
    tx: &Transaction<'_>,
    file_key: &str,
    metadata_key: &str,
    fingerprint: &str,
) -> Result<bool> {
    let saved: Option<String> = tx
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1 COLLATE BINARY",
            [file_key],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage)?;
    let ids: Option<String> = tx
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1 COLLATE BINARY",
            [metadata_key],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage)?;
    match (saved, ids) {
        (None, None) => Ok(false),
        (Some(saved), Some(ids)) if saved == fingerprint => {
            let parsed: Vec<String> = serde_json::from_str(&ids).map_err(|_| NO)?;
            let [external] = parsed.as_slice() else {
                return Err(NO);
            };
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.conversations
                  WHERE platform='codex' AND account='local' AND external_id=?1)",
                    [external],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            if !exists {
                return Err(NO);
            }
            Ok(true)
        }
        _ => Err(NO),
    }
}

pub(super) fn reviewed(normalized: &[Value]) -> Result<crate::import::PreparedConversation<'_>> {
    let [normalized] = normalized else {
        return Err(NO);
    };
    let c = crate::import::prepare_first_codex(normalized).map_err(|_| NO)?;
    let unique_models = c.models.iter().collect::<std::collections::HashSet<_>>();
    if c.account != "local"
        || c.messages.is_empty()
        || c.models.len() != unique_models.len()
        || c.messages
            .iter()
            .enumerate()
            .any(|(i, m)| i64::try_from(i + 1) != Ok(m.sequence))
    {
        return Err(NO);
    }
    Ok(c)
}

pub(super) fn ranks(c: &crate::import::PreparedConversation<'_>) -> Result<(String, String)> {
    let rank_data: Vec<Value> = c
        .messages
        .iter()
        .map(|m| json!([m.native_id, m.role, m.text, m.kind, m.model]))
        .collect();
    let rank = json!([
        c.updated_at.or(c.created_at).unwrap_or_default(),
        c.messages.len(),
        sha256(python_json(&json!(rank_data), false)?.as_bytes()),
    ]);
    let native: Vec<_> = c.messages.iter().map(|m| m.native_id).collect();
    Ok((
        python_json(&rank, false)?,
        python_json(&json!([[rank, native]]), true)?,
    ))
}

/// Same archive type, but an independent local-only scope: local caches can
/// exist, provider bindings and provider rows cannot. The separate
/// configured policy is stricter about segment and provider state.
pub(super) fn unbound_scoped_state(tx: &Transaction<'_>, verify_schema: bool) -> Result<()> {
    if verify_schema {
        super::opencode_configured_local::verify_canonical_schema(tx)?;
    }
    let unsafe_state = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key NOT IN
             ('receipt_key','archive_instance_id','tui_auto_sync','import_failures')
          OR (key='tui_auto_sync' AND value<>'false')
          OR (key='import_failures' AND value<>'[]'))
         OR EXISTS(SELECT 1 FROM main.source_map)
         OR EXISTS(SELECT 1 FROM main.sync_jobs)
         OR EXISTS(SELECT 1 FROM main.source_receipts)
         OR EXISTS(SELECT 1 FROM main.registered_sources)
         OR EXISTS(SELECT 1 FROM main.outbound_revisions)
         OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
         OR EXISTS(SELECT 1 FROM temp.sqlite_schema)",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if unsafe_state {
        return Err(NO);
    }
    Ok(())
}

fn scoped_source_checkpoints(tx: &Transaction<'_>) -> Result<()> {
    let unsafe_state = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'message-alias:*')
         OR EXISTS(SELECT 1 FROM main.checkpoints AS p WHERE p.key GLOB 'codex:*'
              AND NOT EXISTS(SELECT 1 FROM main.checkpoints AS related
                 WHERE related.key='codex-source-conversations:'||p.key))
         OR EXISTS(SELECT 1 FROM main.checkpoints AS p
              WHERE p.key GLOB 'codex-source-conversations:*'
              AND NOT EXISTS(SELECT 1 FROM main.checkpoints AS related
                 WHERE related.key=substr(p.key,length('codex-source-conversations:')+1)))",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if unsafe_state {
        return Err(NO);
    }
    Ok(())
}

fn require_unique_source(
    tx: &Transaction<'_>,
    metadata_key: &str,
    external_id: &str,
) -> Result<()> {
    // Do not adopt an existing thread as this source's own if a different
    // rollout also claims it, or if other metadata cannot be classified.
    let ambiguous = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints AS p
          WHERE p.key GLOB 'codex-source-conversations:*' AND p.key<>?1 AND
            CASE WHEN json_valid(p.value) THEN
              CASE WHEN json_type(p.value)='array' THEN EXISTS(
                SELECT 1 FROM json_each(p.value) AS j WHERE j.type<>'text' OR j.value=?2
              ) ELSE 1 END
            ELSE 1 END)",
            params![metadata_key, external_id],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if ambiguous {
        return Err(NO);
    }
    Ok(())
}

fn validate_replay(
    tx: &Transaction<'_>,
    metadata_key: &str,
    records: &[Value],
    scoped: bool,
) -> Result<()> {
    validate_replay_with_index(tx, metadata_key, records, scoped, None)
}

fn validate_replay_with_index(
    tx: &Transaction<'_>,
    metadata_key: &str,
    records: &[Value],
    scoped: bool,
    index_receipt: Option<&str>,
) -> Result<()> {
    let c = reviewed(records)?;
    require_no_alternate(tx, &c.id)?;
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'message-alias:*')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?
    {
        return Err(NO);
    }
    matched_conversation(tx, &c, &model_bytes(&c.models))?
        .filter(|p| !p.clock_advanced)
        .ok_or(NO)?;
    let prefix = matched_prefix(tx, &c, false, None)?;
    if prefix.length != c.messages.len()
        || !prefix.restore_versions.is_empty()
        || !prefix.advance_versions.is_empty()
    {
        return Err(NO);
    }
    if scoped {
        require_unique_source(tx, metadata_key, c.external_id)?;
        let file_key = metadata_key
            .strip_prefix("codex-source-conversations:")
            .ok_or(NO)?;
        let index: Option<String> = tx
            .query_row(
                "SELECT value FROM main.checkpoints WHERE key=?1",
                [format!("codex-index:{file_key}:{}", c.external_id)],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage)?;
        if index.as_deref() != index_receipt {
            return Err(NO);
        }
    } else {
        let expected_checkpoints = 4
            + c.messages.len()
            + c.messages
                .iter()
                .filter(|message| version(&c, message).is_some())
                .count();
        let cardinality: (usize, usize, usize) = tx
            .query_row(
                "SELECT (SELECT count(*) FROM main.conversations),
                (SELECT count(*) FROM main.messages),
                (SELECT count(*) FROM main.checkpoints)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(storage)?;
        if cardinality != (1, c.messages.len(), expected_checkpoints) {
            return Err(NO);
        }
    }
    let (rank, order) = ranks(&c)?;
    let exact = |key: &str, expected: &str| -> Result<()> {
        let value: Option<String> = tx
            .query_row(
                "SELECT value FROM main.checkpoints WHERE key=?1",
                [key],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage)?;
        if value.as_deref() != Some(expected) {
            return Err(NO);
        }
        Ok(())
    };
    exact(metadata_key, &python_json(&json!([c.external_id]), false)?)?;
    exact(&format!("codex-order:{}", c.id), &order)?;
    exact(&format!("codex-meta-rank:{}", c.id), &rank)?;
    for m in &c.messages {
        exact(&format!("codex-message-rank:{}", m.id), &rank)?;
    }
    Ok(())
}

/// Read-only verdict, not an import receipt or authorization to publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExactCodexReplay {
    VerifiedUnchanged,
    NeedsLegacy,
}

fn replay_data_version(owner: &Connection) -> Result<i64> {
    owner
        .pragma_query_value(Some(rusqlite::DatabaseName::Main), "data_version", |r| {
            r.get(0)
        })
        .map_err(storage)
}

fn replay_read_owner(owner: &Connection) -> Result<()> {
    if !owner.is_autocommit()
        || !owner
            .is_readonly(rusqlite::DatabaseName::Main)
            .map_err(storage)?
    {
        return Err(DetachedImportError::OwnerRequired);
    }
    Ok(())
}

fn read_exact_replay(
    owner: &mut Connection,
    file_key: &str,
    fingerprint: &str,
    records: &[Value],
    final_donor_witness: impl FnOnce() -> Result<()>,
) -> Result<()> {
    replay_read_owner(owner)?;
    let before = replay_data_version(owner)?;
    let tx = owner
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(storage)?;
    // Establish a main-database read snapshot before validating the owner.
    tx.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| {
        r.get::<_, i64>(0)
    })
    .map_err(storage)?;
    crate::validate_live_owner(&tx).map_err(|_| NO)?;
    // Deliberately only the unbound, canonical local scope. The file key may
    // be the proved direct-directory receipt, never an indexed or aliased source.
    unbound_scoped_state(&tx, true)?;
    scoped_source_checkpoints(&tx)?;
    if !tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value='[]')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?
    {
        return Err(NO);
    }
    let metadata_key = format!("codex-source-conversations:{file_key}");
    if !known_id(&tx, file_key, &metadata_key, fingerprint)? {
        return Err(NO);
    }
    // Reuse the exact existing replay comparison; this checks committed
    // conversation identity, all rows and clocks, ranks, order, membership,
    // competing source claims, and absence of reconciliation obligations.
    validate_replay(&tx, &metadata_key, records, true)?;
    final_donor_witness()?;

    // No commit or writer call. data_version inside a pinned snapshot can
    // remain unchanged even when another connection commits; release first.
    tx.rollback().map_err(storage)?;
    if replay_data_version(owner)? != before {
        return Err(NO);
    }
    Ok(())
}

fn replay_verdict(result: Result<()>) -> Result<ExactCodexReplay> {
    match result {
        Ok(()) => Ok(ExactCodexReplay::VerifiedUnchanged),
        Err(
            DetachedImportError::RequiresReconciliation | DetachedImportError::UnsupportedState,
        ) => Ok(ExactCodexReplay::NeedsLegacy),
        Err(error) => Err(error),
    }
}

fn probe_open_codex_replay(
    owner: &mut Connection,
    source: &mut ClosedSource,
    fingerprint: &str,
    content_sha256: &str,
) -> Result<ExactCodexReplay> {
    let result = (|| -> Result<()> {
        replay_read_owner(owner)?;
        let (binding, raw) = snapshot_rollout(source)?;
        if binding.0 != fingerprint || binding.1 != content_sha256 {
            return Err(NO);
        }
        // Decode only the exact bytes witnessed above, never caller-supplied
        // normalized records that could describe a different donor.
        let records = super::codex_rollout_decode::decode(&raw)?;
        let file_key = source.receipt_key()?;
        read_exact_replay(owner, &file_key, fingerprint, &records, || {
            if source.witness()? != binding {
                return Err(NO);
            }
            Ok(())
        })
    })();
    replay_verdict(result)
}

/// Probe an explicit closed Codex donor against already committed membership.
/// The caller must retain the existing archive lease, secure read-only owner
/// and archive inode/identity fence through consumption of this verdict.
/// A fresh data_version check on this same owner is needed if consumption is
/// deferred. It is evidence at the checked snapshot, not a durable receipt.
/// No writer, ingestion, checkpoint repair, provider, or CLI dispatch here.
/// NeedsLegacy is safe to route through the ordinary legacy path before any
/// effects; an operational error is distinct from a supported exact replay.
pub fn verify_exact_codex_replay(
    owner: &mut Connection,
    selected: &Path,
    fingerprint: &str,
    content_sha256: &str,
) -> std::result::Result<ExactCodexReplay, DetachedImportError> {
    replay_read_owner(owner)?;
    let source = (|| -> Result<ClosedSource> {
        private_ancestors(selected.parent().ok_or(NO)?)?;
        ClosedSource::open(selected.to_path_buf())
    })();
    match source {
        Ok(mut source) => probe_open_codex_replay(owner, &mut source, fingerprint, content_sha256),
        Err(NO) => Ok(ExactCodexReplay::NeedsLegacy),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "codex_exact_replay_tests.rs"]
mod codex_exact_replay_tests;

fn utc_millis(clock: &str) -> Option<i64> {
    let clock_bytes = clock.as_bytes();
    if clock_bytes.len() != 24 {
        return None;
    }
    for (i, c) in clock_bytes.iter().copied().enumerate() {
        if !match i {
            4 | 7 => c == b'-',
            10 => c == b'T',
            13 | 16 => c == b':',
            19 => c == b'.',
            23 => c == b'Z',
            _ => c.is_ascii_digit(),
        } {
            return None;
        }
    }
    // Fixed-width UTC strings sort identically to chronological Python
    // datetime objects, and are directly comparable in Python's rank tuple.
    crate::storage::aware_timestamp_micros(clock)
}

fn append_exact(
    tx: &Transaction<'_>,
    file_key: &str,
    metadata_key: &str,
    old_fingerprint: &str,
    new_fingerprint: &str,
    records: &[Value],
    scoped: bool,
) -> Result<Value> {
    append_with_index(
        tx,
        file_key,
        metadata_key,
        old_fingerprint,
        new_fingerprint,
        records,
        scoped,
        None,
    )
}

pub(super) fn append_indexed(
    tx: &Transaction<'_>,
    file_key: &str,
    metadata_key: &str,
    old_fingerprint: &str,
    new_fingerprint: &str,
    records: &[Value],
    receipt: &str,
) -> Result<Value> {
    scoped_source_checkpoints(tx)?;
    append_with_index(
        tx,
        file_key,
        metadata_key,
        old_fingerprint,
        new_fingerprint,
        records,
        true,
        Some(receipt),
    )
}

fn append_with_index(
    tx: &Transaction<'_>,
    file_key: &str,
    metadata_key: &str,
    old_fingerprint: &str,
    new_fingerprint: &str,
    records: &[Value],
    scoped: bool,
    index_receipt: Option<&str>,
) -> Result<Value> {
    let valid_fingerprint = |value: &str| {
        value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    if !valid_fingerprint(old_fingerprint)
        || !valid_fingerprint(new_fingerprint)
        || old_fingerprint == new_fingerprint
        || !known_id(tx, file_key, metadata_key, old_fingerprint)?
    {
        return Err(NO);
    }
    let c = reviewed(records)?;
    let count: usize = tx
        .query_row(
            "SELECT count(*) FROM main.messages WHERE conversation_id=?1",
            [&c.id],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if count == 0 || count >= c.messages.len() {
        return Err(NO);
    }
    let mut previous = records[0].clone();
    previous["messages"]
        .as_array_mut()
        .ok_or(NO)?
        .truncate(count);
    let (old_clock, revision): (Option<String>, i64) = tx
        .query_row(
            "SELECT updated_at,revision FROM main.conversations WHERE id=?1",
            [&c.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(storage)?
        .ok_or(NO)?;
    let next_revision = revision
        .checked_add(1)
        .filter(|_| revision >= 1)
        .ok_or(NO)?;
    // A longer capture with the same maximum clock is still a suffix, but
    // must not hide a backdated message. Admit canonical UTC clocks only.
    let old = old_clock.as_deref().and_then(utc_millis).ok_or(NO)?;
    let new = c.updated_at.and_then(utc_millis).ok_or(NO)?;
    if new < old {
        return Err(NO);
    }
    let mut latest = old;
    for (offset, message) in c.messages[count..].iter().enumerate() {
        let clock = message.timestamp.and_then(utc_millis).ok_or(NO)?;
        if clock < latest || (new > old && offset == 0 && clock == old) {
            return Err(NO);
        }
        latest = clock;
    }
    if latest != new {
        return Err(NO);
    }
    if old_clock.as_deref() != c.updated_at {
        previous["updated_at"] = json!(old_clock);
    }
    // The original clock reconstructs each old version according to the same
    // per-message override rule. No content/identity/metadata mutation may be
    // concealed by a clock advance: the entire old rank and prefix must match.
    // At equal clocks the new longer order wins; at canonical newer clocks the
    // new clock sorts above the old one with the exact same full ID prefix.
    validate_replay_with_index(tx, metadata_key, &[previous], scoped, index_receipt)?;
    // Scoped archives may contain unrelated checkpoints. A dangling receipt
    // for a proposed new message is not ours to overwrite, even if its
    // value happens to match. The IMMEDIATE transaction pins this admission.
    let mut exists = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?1)")
        .map_err(storage)?;
    for m in &c.messages[count..] {
        for key in [
            format!("codex-message-rank:{}", m.id),
            format!("message-version:{}", m.id),
        ] {
            if exists
                .query_row([key], |r| r.get::<_, bool>(0))
                .map_err(storage)?
            {
                return Err(NO);
            }
        }
    }
    drop(exists);
    let (rank, order) = ranks(&c)?;
    let receipt = |key: &str, value: &str| -> Result<()> {
        tx.execute(
            "INSERT OR REPLACE INTO main.checkpoints VALUES (?1,?2)",
            params![key, value],
        )
        .map_err(storage)?;
        Ok(())
    };
    receipt(&format!("codex-order:{}", c.id), &order)?;
    receipt(&format!("codex-meta-rank:{}", c.id), &rank)?;
    for (i, m) in c.messages.iter().enumerate() {
        receipt(&format!("codex-message-rank:{}", m.id), &rank)?;
        if i >= count {
            tx.execute(
                "INSERT INTO main.messages(id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![m.id,c.id,m.native_id,m.sequence,m.role,m.kind,m.text,m.timestamp,m.model,m.content_hash],
            )
            .map_err(storage)?;
        }
        if let Some(clock) = version(&c, m) {
            receipt(&format!("message-version:{}", m.id), clock)?;
        }
    }
    let changed = tx
        .execute(
            "UPDATE main.conversations SET updated_at=?2,revision=?3 WHERE id=?1 AND revision=?4",
            params![c.id, c.updated_at, next_revision, revision],
        )
        .map_err(storage)?;
    if changed != 1 {
        return Err(NO);
    }
    if scoped {
        tx.execute(
            "UPDATE main.segments SET content_hash='' WHERE state='open' AND id IN (
              SELECT sm.segment_id FROM main.segment_messages AS sm
              JOIN main.messages AS m ON m.id=sm.message_id WHERE m.conversation_id=?1)",
            [&c.id],
        )
        .map_err(storage)?;
    }
    receipt(file_key, new_fingerprint)?;
    receipt(metadata_key, &python_json(&json!([c.external_id]), false)?)?;
    tx.execute(
        "INSERT INTO main.settings VALUES ('import_failures','[]') ON CONFLICT(key) DO NOTHING",
        [],
    )
    .map_err(storage)?;
    Ok(
        json!({"imported_conversations":1,"conversation_ids":[c.id],"unchanged":false,
        "sources_without_visible_messages":0,"failed_files":0,"file_failures":[]}),
    )
}

#[cfg(test)]
#[path = "codex_suffix_append_tests.rs"]
mod suffix_append_tests;

fn collect_first(
    owner: &mut Connection,
    src: &mut ClosedSource,
    packet: Packet,
    guard: impl Fn(&Transaction<'_>) -> Result<()>,
    after_writes: impl FnOnce(),
) -> Result<Value> {
    write_settings(owner, "wal")?;
    let tx = owner
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    if packet.scoped_local || packet.configured_local.is_some() {
        let modes = usize::from(packet.fresh_only)
            + usize::from(packet.replay_only)
            + usize::from(packet.append_from.is_some());
        if modes != 1 || packet.normalized.is_none() {
            return Err(NO);
        }
        if let Some(scope) = packet.configured_local.as_deref() {
            super::opencode_configured_local::witness(&tx, scope, true)?;
        } else {
            unbound_scoped_state(&tx, true)?;
        }
        if packet.scoped_local {
            scoped_source_checkpoints(&tx)?;
        }
        if packet.replay_only && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value='[]')",
            [],
            |r| r.get::<_, bool>(0),
        ).map_err(storage)? {
            return Err(NO);
        }
    } else {
        offline_state(&tx)?;
    }
    guard(&tx)?;
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value<>'[]')",
        [], |r| r.get::<_,bool>(0),
    ).map_err(storage)? {
        return Err(NO);
    }
    let wanted = (packet.fingerprint, packet.content_sha256);
    if src.witness()? != wanted {
        return Err(NO);
    }

    let file_key = src.receipt_key()?;
    let metadata_key = format!("codex-source-conversations:{file_key}");
    let report;
    let is_append = packet.append_from.is_some();
    if let Some(old_fingerprint) = packet.append_from {
        if packet.fresh_only || packet.replay_only {
            return Err(NO);
        }
        report = append_exact(
            &tx,
            &file_key,
            &metadata_key,
            &old_fingerprint,
            &wanted.0,
            packet.normalized.as_deref().ok_or(NO)?,
            packet.scoped_local,
        )?;
    } else if known_id(&tx, &file_key, &metadata_key, &wanted.0)? {
        if packet.fresh_only {
            return Err(NO);
        }
        if let Some(records) = &packet.normalized {
            validate_replay(&tx, &metadata_key, records, packet.scoped_local)?;
        } else if packet.replay_only {
            return Err(NO);
        }
        report = json!({"imported_conversations":0,"conversation_ids":[],"unchanged":true,
            "sources_without_visible_messages":0,"failed_files":0,"file_failures":[]});
    } else {
        if packet.replay_only {
            return Err(NO);
        }
        let normalized = packet.normalized.ok_or(NO)?;
        let c = &reviewed(&normalized)?;
        let already: bool = if packet.scoped_local {
            require_unique_source(&tx, &metadata_key, c.external_id)?;
            require_no_alternate(&tx, &c.id)?;
            let mut checkpoint = tx
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?1)")
                .map_err(storage)?;
            for key in [
                format!("codex-order:{}", c.id),
                format!("codex-meta-rank:{}", c.id),
                format!("codex-index:{file_key}:{}", c.external_id),
            ] {
                if checkpoint
                    .query_row([key], |r| r.get::<_, bool>(0))
                    .map_err(storage)?
                {
                    return Err(NO);
                }
            }
            for m in &c.messages {
                for key in [
                    format!("message-version:{}", m.id),
                    format!("codex-message-rank:{}", m.id),
                ] {
                    if checkpoint
                        .query_row([key], |r| r.get::<_, bool>(0))
                        .map_err(storage)?
                    {
                        return Err(NO);
                    }
                }
            }
            tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.conversations WHERE id=?1
                    OR (platform='codex' AND account='local' AND external_id=?2))",
                params![c.id, c.external_id],
                |r| r.get(0),
            )
            .map_err(storage)?
        } else {
            tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.conversations)
                 OR EXISTS(SELECT 1 FROM main.messages)
                 OR EXISTS(SELECT 1 FROM main.checkpoints)",
                [],
                |r| r.get(0),
            )
            .map_err(storage)?
        };
        if already {
            return Err(NO);
        }
        let (rank_text, order_text) = ranks(c)?;
        let receipt = |key: &str, value: &str| -> Result<()> {
            tx.execute(
                "INSERT INTO main.checkpoints VALUES (?1,?2)",
                params![key, value],
            )
            .map_err(storage)?;
            Ok(())
        };

        receipt(&format!("codex-order:{}", c.id), &order_text)?;
        receipt(&format!("codex-meta-rank:{}", c.id), &rank_text)?;
        insert_conversation(&tx, c, &model_bytes(&c.models))?;
        for m in &c.messages {
            receipt(&format!("codex-message-rank:{}", m.id), &rank_text)?;
            tx.execute(
                "INSERT INTO main.messages(id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![m.id,c.id,m.native_id,m.sequence,m.role,m.kind,m.text,m.timestamp,m.model,m.content_hash],
            ).map_err(storage)?;
            if let Some(clock) = version(c, m) {
                receipt(&format!("message-version:{}", m.id), clock)?;
            }
        }
        receipt(&file_key, &wanted.0)?;
        receipt(&metadata_key, &python_json(&json!([c.external_id]), false)?)?;
        tx.execute(
            "INSERT INTO main.settings VALUES ('import_failures','[]') ON CONFLICT(key) DO NOTHING",
            [],
        )
        .map_err(storage)?;
        report = json!({"imported_conversations":1,"conversation_ids":[c.id],"unchanged":false,
            "sources_without_visible_messages":0,"failed_files":0,"file_failures":[]});
    }
    after_writes();
    if src.witness()? != wanted {
        return Err(NO);
    }
    guard(&tx)?;
    if let Some(scope) = packet.configured_local.as_deref() {
        super::opencode_configured_local::witness(&tx, scope, false)?;
    } else if packet.scoped_local {
        unbound_scoped_state(&tx, false)?;
    }
    if packet.scoped_local {
        scoped_source_checkpoints(&tx)?;
    }
    // An append or directory import must still describe the same donor after
    // the final archive/scope guard, not just before it. Refuse and roll back
    // late mutation observed here. This is not a lock against a hostile writer.
    if (is_append || src.directory_root.is_some()) && src.witness()? != wanted {
        return Err(NO);
    }
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(report)
}

#[test]
#[ignore = "standalone fixture helper, no live/default archive production routing"]
fn smoke_codex_first_rollout_helper() {
    let cwd = env::current_dir().unwrap().canonicalize().unwrap();
    assert!(
        cwd.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-codex-first-")
    );
    let data = cwd.join("data");
    let meta = fs::symlink_metadata(&data).unwrap();
    assert!(meta.is_dir() && meta.mode() & 0o7777 == 0o700 && meta.uid() == geteuid().as_raw());
    let db = data.join("conversations.sqlite");
    assert!(private_file(&fs::symlink_metadata(&db).unwrap()));
    let dir = File::from(
        open(
            &data,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .unwrap(),
    );
    flock(&dir, FlockOperation::NonBlockingLockExclusive).unwrap();

    let mut source = ClosedSource::open(cwd.join("input/rollout-synthetic.jsonl")).unwrap();
    let mut framed = Vec::new();
    io::stdin()
        .lock()
        .take(MAX + 1)
        .read_to_end(&mut framed)
        .unwrap();
    assert!(framed.len() <= MAX as usize);
    let packet: Packet = serde_json::from_slice(&framed).unwrap();
    let scoped_fixture = packet.scoped_local;
    let wait = packet.wait_after_writes;
    let wait_after_commit = packet.wait_after_commit;
    let mut owner = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    owner
        .execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .unwrap();
    let result = collect_first(
        &mut owner,
        &mut source,
        packet,
        |tx| {
            if scoped_fixture {
                // The scoped test deliberately admits no synthetic extra
                // setting: authenticate the second disposable fixture here,
                // outside the production archive policy, before doing SQL.
                let marker_path = cwd.join("scoped-codex-test-marker");
                let meta = fs::symlink_metadata(&marker_path).map_err(|_| NO)?;
                if !private_file(&meta)
                    || meta.size() != MARKER.len() as u64
                    || fs::read(&marker_path).map_err(|_| NO)? != MARKER.as_bytes()
                {
                    return Err(NO);
                }
                return Ok(());
            }
            let marker: String = tx
                .query_row(
                    "SELECT value FROM settings WHERE key='codex_first_test_marker'",
                    [],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            if marker != json!(MARKER).to_string() {
                return Err(NO);
            }
            Ok(())
        },
        || {
            if wait {
                fs::write(cwd.join("fixture-writes-staged"), b"staged").unwrap();
                let until = Instant::now() + Duration::from_secs(10);
                while !cwd.join("fixture-resume").exists() {
                    assert!(Instant::now() < until);
                    thread::sleep(Duration::from_millis(10));
                }
            }
        },
    );
    match result {
        Ok(value) => {
            if wait_after_commit {
                fs::write(cwd.join("fixture-committed"), b"committed before receipt").unwrap();
                let until = Instant::now() + Duration::from_secs(10);
                while !cwd.join("fixture-resume").exists() {
                    assert!(Instant::now() < until);
                    thread::sleep(Duration::from_millis(10));
                }
            }
            println!("CODEX_FIRST_RESULT {value}");
        }
        Err(DetachedImportError::RequiresReconciliation) => {
            println!("CODEX_FIRST_RESULT {{\"refused\":true}}")
        }
        Err(err) => panic!("unexpected synthetic WAL error: {err:?}"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectorySource {
    root: PathBuf,
    device: u64,
    inode: u64,
}

impl DirectorySource {
    fn check(&self, source: &Path) -> Result<()> {
        // The basename fingerprint is exactly the ordinary relative-path
        // fingerprint only for a direct child. Never accept a caller key.
        if source.parent() != Some(self.root.as_path())
            || self.root.canonicalize().ok().as_deref() != Some(self.root.as_path())
            || self.root.ancestors().any(|p| {
                matches!(
                    p.file_name().and_then(|n| n.to_str()),
                    Some("sessions" | "archived_sessions")
                )
            })
        {
            return Err(NO);
        }
        private_ancestors(&self.root)?;
        let meta = fs::symlink_metadata(&self.root).map_err(|_| NO)?;
        if !meta.is_dir()
            || meta.uid() != geteuid().as_raw()
            || meta.mode() & 0o7777 != 0o700
            || (meta.dev(), meta.ino()) != (self.device, self.inode)
        {
            return Err(NO);
        }
        // Match the portable sidecar candidate range, conservatively refusing
        // even broken or unsupported candidates. Check again before commit.
        for n in 1..=128 {
            match fs::symlink_metadata(self.root.join(format!("state_{n}.sqlite"))) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                _ => return Err(NO),
            }
        }
        let after = fs::symlink_metadata(&self.root).map_err(|_| NO)?;
        if (after.dev(), after.ino()) != (self.device, self.inode) {
            return Err(NO);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerRequest {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    source: PathBuf,
    fingerprint: String,
    content_sha256: String,
    #[serde(default)]
    fresh_only: bool,
    #[serde(default)]
    replay_only: bool,
    #[serde(default)]
    append_from: Option<String>,
    #[serde(default)]
    configured_local: Option<String>,
    #[serde(default)]
    scoped_local: bool,
    #[serde(default)]
    directory: Option<DirectorySource>,
    normalized: Vec<Value>,
}

pub(super) fn closed_companion(archive: &Path, suffix: &str) -> PathBuf {
    let mut name = archive.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub(super) fn private_ancestors(path: &Path) -> Result<()> {
    let uid = geteuid().as_raw();
    for dir in path.ancestors() {
        let info = fs::symlink_metadata(dir).map_err(|_| NO)?;
        if !info.is_dir()
            || !matches!(info.uid(), 0) && info.uid() != uid
            || (info.mode() & 0o022) != 0
        {
            return Err(NO);
        }
    }
    Ok(())
}

fn owner_lease(archive: &Path) -> Result<()> {
    use rustix::{fs::fstat, io::Errno, process::getppid};
    let lock_path = closed_companion(archive, ".sync.lock");
    let expected = fs::symlink_metadata(&lock_path).map_err(|_| NO)?;
    if !private_file(&expected) {
        return Err(NO);
    }
    let stdin = io::stdin();
    let inherited = fstat(&stdin).map_err(|_| NO)?;
    if (inherited.st_dev, inherited.st_ino) != (expected.dev(), expected.ino()) {
        return Err(NO);
    }
    let parent = getppid().ok_or(NO)?.as_raw_pid().to_string();
    let mut state = String::new();
    File::open("/proc/self/fdinfo/0")
        .map_err(|_| NO)?
        .take(4097)
        .read_to_string(&mut state)
        .map_err(|_| NO)?;
    if state.len() > 4096
        || !state.lines().any(|line| {
            let pieces: Vec<_> = line.split_ascii_whitespace().collect();
            pieces.len() == 9
                && pieces[0] == "lock:"
                && pieces[2..6] == ["FLOCK", "ADVISORY", "WRITE", parent.as_str()]
                && pieces[7..] == ["0", "EOF"]
        })
    {
        return Err(NO);
    }
    let distinct = open(
        &lock_path,
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| NO)?;
    let peer = fstat(&distinct).map_err(|_| NO)?;
    if (peer.st_dev, peer.st_ino) != (expected.dev(), expected.ino())
        || flock(&distinct, FlockOperation::NonBlockingLockExclusive) != Err(Errno::WOULDBLOCK)
    {
        return Err(NO);
    }
    // Reacquire only on the inherited description; the child never unlocks it.
    flock(&stdin, FlockOperation::NonBlockingLockExclusive).map_err(|_| NO)
}

pub(super) fn check_archive_path(archive: &Path, expected: (u64, u64)) -> Result<()> {
    check_archive_file(archive, expected)?;
    owner_lease(archive)
}

pub(super) fn check_archive_file(archive: &Path, expected: (u64, u64)) -> Result<()> {
    let parent = archive.parent().ok_or(NO)?;
    private_ancestors(parent)?;
    let cwd = env::current_dir()
        .map_err(|_| NO)?
        .canonicalize()
        .map_err(|_| NO)?;
    if archive != &cwd.join("data/conversations.sqlite")
        || archive.canonicalize().ok().as_deref() != Some(archive)
    {
        return Err(NO);
    }
    let directory = fs::symlink_metadata(parent).map_err(|_| NO)?;
    if !directory.is_dir()
        || directory.uid() != geteuid().as_raw()
        || directory.mode() & 0o7777 != 0o700
    {
        return Err(NO);
    }
    let metadata = fs::symlink_metadata(archive).map_err(|_| NO)?;
    if !private_file(&metadata) || (metadata.dev(), metadata.ino()) != expected {
        return Err(NO);
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        match fs::symlink_metadata(closed_companion(archive, suffix)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(m) if suffix != "-journal" && private_file(&m) => {}
            _ => return Err(NO),
        }
    }
    Ok(())
}

pub(super) fn sealed_archive_packet(fd: &str, name: &str) -> Result<Vec<u8>> {
    use rustix::fs::{SealFlags, fcntl_get_seals};
    if geteuid().as_raw() == 0 {
        return Err(NO);
    }
    let fd: u32 = fd.parse().ok().filter(|n| *n > 2).ok_or(NO)?;
    let link = PathBuf::from(format!("/proc/self/fd/{fd}"));
    let target = fs::read_link(&link).map_err(|_| NO)?;
    if target != Path::new(&format!("/memfd:{name} (deleted)")) {
        return Err(NO);
    }
    let packet_file = File::open(&link).map_err(|_| NO)?;
    if !fcntl_get_seals(&packet_file)
        .map_err(|_| NO)?
        .contains(SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE)
    {
        return Err(NO);
    }
    let mut bytes = Vec::new();
    packet_file
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| NO)?;
    if bytes.len() > MAX as usize {
        return Err(NO);
    }
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrepareSourceRequest {
    version: u8,
    source: PathBuf,
}

/// Resolve the explicit spelling without traversing aliases. Home expansion
/// belongs to the caller, not the pinned helper.
fn canonical_explicit_codex_source(source: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let bytes = source.as_os_str().as_encoded_bytes();
    if bytes.is_empty()
        || bytes.starts_with(b"~")
        || (bytes.starts_with(b"//") && !bytes.starts_with(b"///"))
    {
        return Err(NO);
    }
    let absolute = if source.is_absolute() {
        source.to_owned()
    } else {
        env::current_dir().map_err(|_| NO)?.join(source)
    };
    let mut lexical = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            _ => lexical.push(component.as_os_str()),
        }
    }
    let selected = absolute.canonicalize().map_err(|_| NO)?;
    if selected != lexical {
        return Err(NO);
    }
    Ok(selected)
}

/// The private sealed file-selection helper keeps its original file-only scope.
fn select_explicit_codex_source(source: &Path) -> Result<PathBuf> {
    let selected = canonical_explicit_codex_source(source)?;
    if selected.extension().is_none_or(|ext| ext != "jsonl") {
        return Err(NO);
    }
    if selected.ancestors().skip(1).any(|part| {
        matches!(
            part.file_name().and_then(|name| name.to_str()),
            Some("sessions" | "archived_sessions")
        )
    }) || !fs::symlink_metadata(&selected).map_err(|_| NO)?.is_file()
    {
        return Err(NO);
    }
    Ok(selected)
}

/// Ordinary directory admission is deliberately narrower than Python's recursive
/// enumeration: one direct, regular, uncompressed rollout, no index or aliases.
/// Preserve the directory receipt namespace and fence the enumeration before
/// using it, during the transaction, and before returning the result.
struct OrdinaryDirectory {
    proof: DirectorySource,
    stamp: (u64, u64, u64, i64, i64, i64, i64),
}

impl OrdinaryDirectory {
    fn check(&self, source: &Path) -> Result<()> {
        self.proof.check(source)?;
        if identity(&fs::symlink_metadata(&self.proof.root).map_err(|_| NO)?) != self.stamp {
            return Err(NO);
        }
        Ok(())
    }
}

fn select_ordinary_codex_source(source: &Path) -> Result<(PathBuf, Option<OrdinaryDirectory>)> {
    let root = canonical_explicit_codex_source(source)?;
    let metadata = fs::symlink_metadata(&root).map_err(|_| NO)?;
    if !metadata.is_dir() {
        return Ok((select_explicit_codex_source(source)?, None));
    }
    private_ancestors(&root)?;
    if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o7777 != 0o700 {
        return Err(NO);
    }
    let directory = OrdinaryDirectory {
        proof: DirectorySource {
            root: root.clone(),
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        stamp: identity(&metadata),
    };
    let mut selected = None;
    for (i, entry) in fs::read_dir(&root).map_err(|_| NO)?.enumerate() {
        if i >= 256 {
            return Err(NO);
        }
        let path = entry.map_err(|_| NO)?.path();
        let meta = fs::symlink_metadata(&path).map_err(|_| NO)?;
        if !meta.is_file() {
            return Err(NO);
        }
        let name = path.file_name().and_then(|name| name.to_str()).ok_or(NO)?;
        if name.ends_with(".jsonl.zst") {
            return Err(NO);
        }
        if name.ends_with(".jsonl") {
            if selected.is_some() || !private_file(&meta) {
                return Err(NO);
            }
            selected = Some(path);
        }
    }
    let selected = selected.ok_or(NO)?;
    directory.check(&selected)?;
    Ok((selected, Some(directory)))
}

fn open_ordinary_codex_source(
    selected: &Path,
    directory: Option<&OrdinaryDirectory>,
) -> Result<ClosedSource> {
    let mut source = ClosedSource::open(selected.to_path_buf())?;
    if let Some(directory) = directory {
        directory.check(selected)?;
        source.directory_root = Some(directory.proof.root.clone());
    }
    Ok(source)
}

/// Sealed selection request; no archive access or writer authorization.
pub fn run_private_select(fd: &str) -> std::result::Result<Value, &'static str> {
    let inner = || -> Result<Value> {
        let wire = sealed_archive_packet(fd, "memory-codex-select-packet")?;
        let request: PrepareSourceRequest = serde_json::from_slice(&wire).map_err(|_| NO)?;
        if request.version != 1 {
            return Err(NO);
        }
        let selected = select_explicit_codex_source(&request.source)?;
        let selected = selected.to_str().ok_or(NO)?;
        Ok(json!({"version": 1, "source": selected}))
    };
    inner().map_err(|_| "codex_select_legacy")
}

/// Read-only source receipt for ordinary wheel-paired Codex collect.
/// The caller compares initial and final receipts and owns the writer lease.
/// The writer independently rechecks the source at its transaction fences.
pub fn run_private_prepare(fd: &str) -> std::result::Result<Value, &'static str> {
    let inner = || -> Result<Value> {
        let wire = sealed_archive_packet(fd, "memory-codex-prepare-packet")?;
        let request: PrepareSourceRequest = serde_json::from_slice(&wire).map_err(|_| NO)?;
        if request.version != 1 {
            return Err(NO);
        }
        private_ancestors(request.source.parent().ok_or(NO)?)?;
        let mut source = ClosedSource::open(request.source)?;
        let before = source.file.metadata().map_err(|_| NO)?;
        // The Python initial reader refuses empty files, even though the
        // lower-level closed witness can represent an empty byte stream.
        if before.size() == 0 {
            return Err(NO);
        }
        let (fingerprint, content_sha256) = source.witness()?;
        if identity(&before) != identity(&source.file.metadata().map_err(|_| NO)?)
            || identity(&before) != identity(&fs::symlink_metadata(&source.path).map_err(|_| NO)?)
        {
            return Err(NO);
        }
        let ns = |sec: i64, partial: i64| {
            sec.checked_mul(1_000_000_000)
                .and_then(|n| n.checked_add(partial))
                .ok_or(NO)
        };
        Ok(json!({
            "version": 1,
            "fingerprint": fingerprint,
            "content_sha256": content_sha256,
            "identity": [
                before.dev(),
                before.ino(),
                before.size(),
                ns(before.mtime(), before.mtime_nsec())?,
                ns(before.ctime(), before.ctime_nsec())?
            ]
        }))
    };
    inner().map_err(|_| "codex_prepare_legacy")
}

fn worker(fd: &str) -> Result<Value> {
    let bytes = sealed_archive_packet(fd, "memory-codex-first-packet")?;
    // The indexed metadata writer has a disjoint sealed request schema.
    if let Ok(request) = serde_json::from_slice::<super::indexed_codex_refresh::Request>(&bytes) {
        return super::indexed_codex_refresh::run(request);
    }
    let request: WorkerRequest = serde_json::from_slice(&bytes).map_err(|_| NO)?;
    let check_archive = || check_archive_path(&request.archive, (request.device, request.inode));
    if request.version != 1
        || [&request.fingerprint, &request.content_sha256]
            .into_iter()
            .any(|sha| {
                sha.len() != 64
                    || !sha
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    {
        return Err(NO);
    }
    check_archive()?;
    private_ancestors(request.source.parent().ok_or(NO)?)?;
    let mut source = ClosedSource::open(request.source.clone())?;
    if let Some(directory) = &request.directory {
        if !request.scoped_local
            || request.configured_local.is_some()
            || request.replay_only
            || request.fresh_only == request.append_from.is_some()
        {
            return Err(NO);
        }
        directory.check(&request.source)?;
        source.directory_root = Some(directory.root.clone());
    }
    let mut owner = Connection::open_with_flags(
        &request.archive,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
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
    let result = collect_first(
        &mut owner,
        &mut source,
        Packet {
            fingerprint: request.fingerprint.clone(),
            content_sha256: request.content_sha256.clone(),
            normalized: Some(request.normalized.clone()),
            fresh_only: request.fresh_only,
            replay_only: request.replay_only,
            append_from: request.append_from.clone(),
            configured_local: request.configured_local.clone(),
            scoped_local: request.scoped_local,
            #[cfg(test)]
            wait_after_writes: false,
            #[cfg(test)]
            wait_after_commit: false,
        },
        |_| {
            check_archive()?;
            if let Some(directory) = &request.directory {
                directory.check(&request.source)?;
            }
            Ok(())
        },
        || {},
    )?;
    owner
        .close()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    check_archive().map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(json!({"version":1,"result":result}))
}

/// Ordinary owner for one closed local rollout (file or admitted directory):
/// first write, committed exact replay, or monotonic suffix append. Compatibility is eligible only
/// before write effects or after a proved rollback.
pub fn ordinary_cli_codex(
    archive: &Path,
    argument: &Path,
) -> Option<std::result::Result<Vec<u8>, &'static str>> {
    if geteuid().as_raw() == 0
        || [
            "AI_MEMORY_RUST_CODEX_FIRST_BINARY",
            "AI_MEMORY_RUST_CODEX_FIRST_BINARY_SHA256",
            "AI_MEMORY_RUST_CODEX_FIRST_SOURCE_SHA256",
        ]
        .iter()
        .any(|name| env::var_os(name).is_some())
    {
        return None;
    }
    let identity = fs::symlink_metadata(archive)
        .ok()
        .map(|m| (m.dev(), m.ino()))?;
    check_archive_file(archive, identity).ok()?;
    let (selected, directory) = select_ordinary_codex_source(argument).ok()?;
    private_ancestors(selected.parent()?).ok()?;
    let path = closed_companion(archive, ".sync.lock");
    let lease = open(
        &path,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .ok()?;
    let lease_info = rustix::fs::fstat(&lease).ok()?;
    let verify_path = || {
        check_archive_file(archive, identity)?;
        let named = fs::symlink_metadata(&path).map_err(|_| NO)?;
        if !private_file(&named)
            || (named.dev(), named.ino()) != (lease_info.st_dev, lease_info.st_ino)
        {
            return Err(NO);
        }
        if let Some(directory) = &directory {
            directory.check(&selected)?;
        }
        Ok(())
    };
    verify_path().ok()?;
    flock(&lease, FlockOperation::NonBlockingLockExclusive).ok()?;
    verify_path().ok()?;
    let mut owner = Connection::open_with_flags(
        archive,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    owner.busy_timeout(Duration::from_millis(250)).ok()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    owner.progress_handler(1_000, Some(move || std::time::Instant::now() >= deadline));
    owner
        .execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .ok()?;
    write_settings(&owner, "wal").ok()?;
    let snapshot = owner.transaction().ok()?;
    offline_state(&snapshot).ok()?;
    if directory.is_some() {
        // Refuse an unsupported scoped owner before dispatching the writer.
        unbound_scoped_state(&snapshot, true).ok()?;
        scoped_source_checkpoints(&snapshot).ok()?;
    }
    let empty = snapshot
        .query_row(
            "SELECT NOT (EXISTS(SELECT 1 FROM main.conversations)
          OR EXISTS(SELECT 1 FROM main.messages)
          OR EXISTS(SELECT 1 FROM main.checkpoints)
          OR EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value<>'[]'))",
            [],
            |row| row.get::<_, bool>(0),
        )
        .ok()?;
    snapshot.rollback().ok()?;
    if !empty {
        // A repeated, byte-identical rollout can finish in Rust under the
        // same lease, but must never use the archive's writable connection.
        verify_path().ok()?;
        let mut reader = Connection::open_with_flags(
            archive,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .ok()?;
        reader.busy_timeout(Duration::from_millis(250)).ok()?;
        reader
            .execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
            .ok()?;
        reader.progress_handler(1_000, Some(move || std::time::Instant::now() >= deadline));
        let mut donor = open_ordinary_codex_source(&selected, directory.as_ref()).ok()?;
        let (fingerprint, sha256) = donor.witness().ok()?;
        let before = replay_data_version(&reader).ok()?;
        match probe_open_codex_replay(&mut reader, &mut donor, &fingerprint, &sha256).ok()? {
            ExactCodexReplay::NeedsLegacy => {
                reader.close().ok()?;
                return ordinary_cli_append(owner, donor, (fingerprint, sha256), &verify_path);
            }
            ExactCodexReplay::VerifiedUnchanged => {}
        }
        if donor.witness().ok()? != (fingerprint, sha256)
            || replay_data_version(&reader).ok()? != before
        {
            return None;
        }
        verify_path().ok()?;
        return Some(report_bytes(&json!({
            "imported_conversations":0,"conversation_ids":[],"unchanged":true,
            "sources_without_visible_messages":0,"failed_files":0,"file_failures":[]
        })));
    }
    verify_path().ok()?;

    let mut source = open_ordinary_codex_source(&selected, directory.as_ref()).ok()?;
    let ((fingerprint, content_sha256), raw) = snapshot_rollout(&mut source).ok()?;
    let normalized = super::codex_rollout_decode::decode(&raw).ok()?;
    ranks(&reviewed(&normalized).ok()?).ok()?;

    const UNCONFIRMED: &str = "codex_commit_unconfirmed";
    let result = collect_first(
        &mut owner,
        &mut source,
        Packet {
            fingerprint,
            content_sha256,
            normalized: Some(normalized),
            fresh_only: true,
            replay_only: false,
            append_from: None,
            configured_local: None,
            scoped_local: directory.is_some(),
            #[cfg(test)]
            wait_after_writes: false,
            #[cfg(test)]
            wait_after_commit: false,
        },
        |_| verify_path(),
        || {},
    );
    Some((|| {
        let result = result.map_err(|_| UNCONFIRMED)?;
        owner.close().map_err(|_| UNCONFIRMED)?;
        verify_path().map_err(|_| UNCONFIRMED)?;
        // The existing installed worker returns a sorted object, and the
        // Python frontend preserves that order in its pretty JSON stdout.
        // Keep it here even though the portable adapter orders keys differently.
        report_bytes(&result)
    })())
}

// The caller retains the same archive lease through the native operation
// and the fallback decision. Only a proved rollback can turn unsupported native append back
// into a compatibility-path admission; COMMIT uncertainty is terminal.
fn ordinary_cli_append(
    mut owner: Connection,
    mut donor: ClosedSource,
    expected: (String, String),
    verify_path: impl Fn() -> Result<()>,
) -> Option<std::result::Result<Vec<u8>, &'static str>> {
    const UNCONFIRMED: &str = "codex_commit_unconfirmed";
    let (binding, raw) = snapshot_rollout(&mut donor).ok()?;
    if binding != expected {
        return None;
    }
    let records = super::codex_rollout_decode::decode(&raw).ok()?;
    let file_key = donor.receipt_key().ok()?;
    let metadata_key = format!("codex-source-conversations:{file_key}");
    let tx = owner
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .ok()?;
    let checked = (|| -> Result<Value> {
        offline_state(&tx)?;
        unbound_scoped_state(&tx, true)?;
        scoped_source_checkpoints(&tx)?;
        verify_path()?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT value FROM main.checkpoints WHERE key=?1",
                [&file_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?;
        let report = append_exact(
            &tx,
            &file_key,
            &metadata_key,
            &previous.ok_or(NO)?,
            &binding.0,
            &records,
            true,
        )?;
        if donor.witness()? != binding {
            return Err(NO);
        }
        verify_path()?;
        Ok(report)
    })();
    let report = match checked {
        Ok(report) => report,
        Err(failure) => {
            if tx.rollback().is_err() || verify_path().is_err() {
                return Some(Err(UNCONFIRMED));
            }
            return match failure {
                DetachedImportError::RequiresReconciliation
                | DetachedImportError::UnsupportedState
                | DetachedImportError::UnsupportedArchive => None,
                _ => Some(Err(UNCONFIRMED)),
            };
        }
    };
    // Serialize before commit so a local representation error cannot
    // create a successful import with a missing result.
    let bytes = match report_bytes(&report) {
        Ok(bytes) => bytes,
        Err(_) => return Some(Err(UNCONFIRMED)),
    };
    if tx.commit().is_err() || owner.close().is_err() || verify_path().is_err() {
        return Some(Err(UNCONFIRMED));
    }
    Some(Ok(bytes))
}

fn report_bytes(result: &Value) -> std::result::Result<Vec<u8>, &'static str> {
    let mut report = serde_json::to_vec_pretty(result).map_err(|_| "codex_commit_unconfirmed")?;
    report.push(b'\n');
    Ok(report)
}

/// Private worker binary entrypoint, requiring the caller's inherited lock
/// plus sealed request FD. A failed worker is never a fallback permit.
pub fn run_private_worker(fd: &str) -> std::result::Result<Value, &'static str> {
    worker(fd).map_err(|error| match error {
        DetachedImportError::CommitUnconfirmed | DetachedImportError::Storage => {
            "codex_commit_unconfirmed"
        }
        _ => "codex_scope_refused",
    })
}
