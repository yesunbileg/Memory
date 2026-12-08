//! Read-only evidence for an existing successful OpenCode collector checkpoint.
//!
//! The Python collector still resolves paths, fingerprints dependencies, and
//! atomically persists rows and their source checkpoint. Do not use this probe
//! as a write receipt, a live writer fence, or permission to skip a fresh scan.

use crate::validate_live_owner;
use rusqlite::{Transaction, params};
use std::path::Path;

const MAX_ACCOUNT_BYTES: usize = 1024;
const MAX_PATH_BYTES: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointMatch {
    ExactMatch,
    NeedsImport,
}

/// Compare the checkpoint for one explicitly selected OpenCode source with a
/// caller-fingerprinted dependency set. Follows the Python collector's single
/// source key (opencode:{account}:{selected_path}); independent directory
/// entries and Codex metadata sidecars are not this contract.
///
/// The selected path must already be the exact path returned by source selection;
/// neither the source file nor the archive is opened here. The caller supplies
/// a trusted, pinned read-only WAL transaction and a lowercase SHA-256 digest.
/// Only an enum leaves the database. Even a match is evidence at that snapshot
/// only, not authority to skip after files or the archive may have changed.
pub fn probe_opencode_source_checkpoint(
    tx: &Transaction<'_>,
    account: &str,
    selected_path: &Path,
    fingerprint: &str,
) -> Result<CheckpointMatch, &'static str> {
    let path = selected_path
        .to_str()
        .filter(|value| {
            selected_path.is_absolute() && value.len() <= MAX_PATH_BYTES && !value.contains('\0')
        })
        .ok_or("invalid_source_checkpoint_request")?;
    if account.is_empty()
        || account.len() > MAX_ACCOUNT_BYTES
        || account.contains('\0')
        || fingerprint.len() != 64
        || !fingerprint
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
    {
        return Err("invalid_source_checkpoint_request");
    }
    validate_live_owner(tx)?;
    let key = format!("opencode:{account}:{path}");
    let equal: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints
             WHERE key=?1 COLLATE BINARY AND typeof(value)='text' AND value=?2 COLLATE BINARY)",
            params![key, fingerprint],
            |r| r.get(0),
        )
        .map_err(|_| "archive_unavailable")?;
    Ok(if equal {
        CheckpointMatch::ExactMatch
    } else {
        CheckpointMatch::NeedsImport
    })
}

/// File identity captured by the caller's existing source-selection policy.
/// This does not open, resolve, or stat paths and is not a stability proof.
#[cfg(unix)]
pub struct SourceStamp<'a> {
    pub path: &'a Path,
    pub metadata: &'a std::fs::Metadata,
}

/// Hash an OpenCode SQLite source and its optional WAL in collector order.
/// The caller must resolve and stat both inputs under its own source guard and
/// ensure these stamps are still current before relying on a match.
#[cfg(unix)]
pub fn fingerprint_opencode_database(
    database: SourceStamp<'_>,
    wal: Option<SourceStamp<'_>>,
) -> Result<String, &'static str> {
    use sha2::{Digest, Sha256};

    let database_path = source_path(database.path)?;
    if database.path.file_name().and_then(|part| part.to_str()) != Some("opencode.db") {
        return Err("invalid_source_stamp");
    }
    let mut hash = Sha256::new();
    hash.update(b"[");
    hash_stamp(&mut hash, database_path, database.metadata)?;
    if let Some(wal) = wal {
        let path = source_path(wal.path)?;
        if path.strip_suffix("-wal") != Some(database_path) {
            return Err("invalid_source_stamp");
        }
        hash.update(b", ");
        hash_stamp(&mut hash, path, wal.metadata)?;
    }
    hash.update(b"]");
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(unix)]
fn source_path(path: &Path) -> Result<&str, &'static str> {
    path.to_str()
        .filter(|value| {
            path.is_absolute() && value.len() <= MAX_PATH_BYTES && !value.contains('\0')
        })
        .ok_or("invalid_source_stamp")
}

#[cfg(unix)]
fn hash_stamp(
    hash: &mut sha2::Sha256,
    path: &str,
    metadata: &std::fs::Metadata,
) -> Result<(), &'static str> {
    use sha2::Digest;
    use std::os::unix::fs::MetadataExt;

    if !metadata.is_file() {
        return Err("invalid_source_stamp");
    }
    // Python json.dumps ensure_ascii=True emits DEL as an escape and
    // non-BMP code points as two lowercase UTF-16 escapes.
    hash.update(b"[\"");
    for ch in path.chars() {
        match ch {
            '"' => hash.update(b"\\\""),
            '\\' => hash.update(b"\\\\"),
            '\u{8}' => hash.update(b"\\b"),
            '\u{c}' => hash.update(b"\\f"),
            '\n' => hash.update(b"\\n"),
            '\r' => hash.update(b"\\r"),
            '\t' => hash.update(b"\\t"),
            ' '..='~' => hash.update([ch as u8]),
            _ => {
                let mut buffer = [0; 2];
                for unit in ch.encode_utf16(&mut buffer) {
                    hash.update(format!("\\u{unit:04x}").as_bytes());
                }
            }
        }
    }
    let ns = |sec: i64, fraction: i64| i128::from(sec) * 1_000_000_000 + i128::from(fraction);
    hash.update(format!(
        "\", {}, {}, {}, {}]",
        metadata.ino(),
        metadata.size(),
        ns(metadata.mtime(), metadata.mtime_nsec()),
        ns(metadata.ctime(), metadata.ctime_nsec()),
    ));
    Ok(())
}
