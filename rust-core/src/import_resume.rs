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
