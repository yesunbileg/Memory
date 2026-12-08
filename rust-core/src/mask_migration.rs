//! Read-only projection of locally proven policy-3 jobs on an owner-pinned copy.
//!
//! No result authorizes migration or publication. This never opens a path,
//! writes an archive, authorizes uploading, or verifies provider state.

use std::collections::BTreeSet;

use rusqlite::{DatabaseName, Row, Transaction, TransactionState, types::ValueRef};
use sha2::{Digest, Sha256};

const MAX_JOBS: usize = 1024;
const MAX_BLOB: usize = 8 * 1024 * 1024;
const TOTAL_BYTES: usize = 32 * 1024 * 1024;

// Keep this evidence projection aligned with the Python migration preview.
const JOBS: &str = "
SELECT j.stage,j.segment_id,j.revision,j.title,j.new_source_id,j.prior_source_ids,
       j.old_source_ids,j.failure_phase,j.attempts,j.next_attempt,j.error,
       s.revision,s.state,s.content_hash,o.masking_policy,o.sha256,length(o.snapshot),
       CASE WHEN typeof(o.snapshot)='blob' AND length(o.snapshot)<=?1
            THEN o.snapshot END,
       EXISTS(SELECT 1 FROM main.legacy_job_snapshots l WHERE l.job_id=j.id),
       EXISTS(SELECT 1 FROM main.checkpoints k WHERE k.key='markdown-upload-name:' || j.id),
       j.segment_id IN (SELECT r.segment_id FROM main.source_receipts r WHERE r.segment_id IS NOT NULL),
       EXISTS(SELECT 1 FROM main.source_map m WHERE m.segment_id=j.segment_id),
       EXISTS(
           SELECT 1 FROM main.sync_jobs previous
           WHERE previous.segment_id=j.segment_id AND previous.id!=j.id
             AND (
                previous.stage IS NOT 'superseded' OR previous.new_source_id IS NOT NULL
                OR previous.prior_source_ids IS NOT NULL OR previous.old_source_ids IS NOT '[]'
                OR previous.failure_phase IS NOT NULL OR previous.attempts IS NOT 0
                OR previous.next_attempt IS NOT 0 OR previous.error IS NOT NULL
                OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots l WHERE l.job_id=previous.id)
                OR EXISTS(SELECT 1 FROM main.checkpoints k WHERE k.key='markdown-upload-name:' || previous.id)
             )
       ),
       EXISTS(
           SELECT 1 FROM main.segment_parents lineage
           WHERE lineage.segment_id=j.segment_id OR lineage.parent_id=j.segment_id
       ),j.id
FROM main.sync_jobs j LEFT JOIN main.segments s ON s.id=j.segment_id
LEFT JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
WHERE j.stage IS NULL OR j.stage NOT IN ('done','superseded')
LIMIT ?2";

#[derive(Debug, Eq, PartialEq)]
pub struct MaskMigrationPreview {
    pub candidates: usize,
    pub holds: Vec<&'static str>,
}

fn held(reason: &'static str) -> MaskMigrationPreview {
    MaskMigrationPreview {
        candidates: 0,
        holds: vec![reason],
    }
}

/// Inspect only an already pinned, private detached copy with query_only=ON
/// and trusted_schema=OFF. The owner manages file identity, lock, and SQL
/// execution deadline, and must never use this preview as an apply endpoint.
pub fn plan_v4_preview(tx: &Transaction<'_>) -> MaskMigrationPreview {
    inspect(tx).unwrap_or_else(|_| held("invalid_snapshot"))
}

fn inspect(tx: &Transaction<'_>) -> rusqlite::Result<MaskMigrationPreview> {
    if !tx.pragma_query_value(None, "query_only", |r| r.get::<_, bool>(0))?
        || tx.transaction_state(Some(DatabaseName::Main))? != TransactionState::Read
    {
        return Ok(held("read_snapshot_required"));
    }
    if tx.pragma_query_value(None, "trusted_schema", |r| r.get::<_, bool>(0))? {
        return Ok(held("unsafe_owner_settings"));
    }
    inspect_evidence(tx)
}

fn inspect_evidence(tx: &Transaction<'_>) -> rusqlite::Result<MaskMigrationPreview> {
    if tx.pragma_query_value(Some(DatabaseName::Main), "user_version", |r| {
        r.get::<_, i64>(0)
    })? != 3
    {
        return Ok(held("unsupported_schema"));
    }
    for (reason, query) in [
        (
            "invalid_snapshot",
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
             WHERE type IN ('view','trigger') OR sql LIKE 'CREATE VIRTUAL TABLE%')",
        ),
        (
            // Restore removes provider journals, so a plain pending row cannot
            // prove that the restored Markdown has never been sent.
            "restored_history_requires_review",
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='restored_from')",
        ),
        (
            "docs_or_cold_archive_review",
            "SELECT EXISTS(
              SELECT 1 FROM main.sqlite_schema WHERE type='table'
                AND name IN ('google_docs_parts','google_docs_publications')
              UNION ALL SELECT 1 FROM main.settings WHERE key IN ('docs_web_session','cold_archive_plan')
              UNION ALL SELECT 1 FROM main.checkpoints WHERE key GLOB 'docs-*')",
        ),
        (
            "mapped_sources_require_review",
            "SELECT EXISTS(SELECT 1 FROM main.source_map)",
        ),
        (
            "remote_registration_requires_review",
            "SELECT EXISTS(
              SELECT 1 FROM main.registered_sources
              UNION ALL SELECT 1 FROM main.checkpoints WHERE key GLOB 'source-adoption:*'
                   OR key GLOB 'remote-absence:*')",
        ),
    ] {
        if tx.query_row(query, [], |row| row.get::<_, bool>(0))? {
            return Ok(held(reason));
        }
    }
    let key = tx.query_row(
        "SELECT (SELECT value FROM main.settings WHERE key='receipt_key' AND typeof(value)='text'
                 AND length(CAST(value AS BLOB))=66)",
        [],
        |row| row.get::<_, Option<String>>(0),
    )?;
    let Some(key) = key else {
        return Ok(held("missing_v3_provenance"));
    };
    let Ok(key_json) = serde_json::from_str::<serde_json::Value>(&key) else {
        return Ok(held("invalid_snapshot"));
    };
    let Some(key) = key_json.as_str().and_then(decode_hex_32) else {
        return Ok(held("missing_v3_provenance"));
    };

    let mut query = tx.prepare(JOBS)?;
    let mut jobs = query.query([MAX_BLOB as i64, MAX_JOBS as i64 + 1])?;
    let mut candidates = 0;
    let mut holds = BTreeSet::new();
    let mut row_count = 0;
    let mut total = 0_usize;
    while let Some(row) = jobs.next()? {
        row_count += 1;
        let size = row.get::<_, Option<i64>>(16)?.unwrap_or(0);
        total = total.saturating_add(usize::try_from(size).unwrap_or(usize::MAX));
        if row_count > MAX_JOBS || total > TOTAL_BYTES {
            return Ok(held("preview_limit"));
        }
        if let Some(reason) = job_hold(row, &key)? {
            holds.insert(reason);
        } else {
            candidates += 1;
        }
    }
    Ok(MaskMigrationPreview {
        candidates,
        holds: holds.into_iter().collect(),
    })
}

fn job_hold(row: &Row<'_>, key: &[u8; 32]) -> rusqlite::Result<Option<&'static str>> {
    let stage = row.get::<_, Option<String>>(0)?;
    match stage.as_deref() {
        Some("pending" | "blocked") => {}
        Some("uploading" | "uncertain") => return Ok(Some("unresolved_upload")),
        Some("registered" | "processing" | "ready") => return Ok(Some("registered_or_finalizing")),
        Some("cleanup") => return Ok(Some("cleanup_required")),
        Some("missing") => return Ok(Some("confirmed_missing_hold")),
        _ => return Ok(Some("unknown_job_stage")),
    }
    if !matches!(row.get_ref(4)?, ValueRef::Null)
        || !matches!(row.get_ref(5)?, ValueRef::Null)
        || !matches!(row.get_ref(6)?, ValueRef::Text(b"[]"))
        || !matches!(row.get_ref(7)?, ValueRef::Null)
        || row.get::<_, Option<i64>>(8)? != Some(0)
        || row.get::<_, Option<f64>>(9)? != Some(0.0)
        || !matches!(row.get_ref(10)?, ValueRef::Null)
        || row.get::<_, bool>(18)?
        || row.get::<_, bool>(19)?
        || row.get::<_, bool>(20)?
        || row.get::<_, bool>(21)?
        || row.get::<_, bool>(22)?
    {
        return Ok(Some("not_proven_never_entered_upload"));
    }
    if row.get::<_, bool>(23)? {
        return Ok(Some("merged_lineage_requires_review"));
    }
    let missing = Some("missing_v3_provenance");
    let Some(revision) = row.get::<_, Option<i64>>(2)? else {
        return Ok(missing);
    };
    if revision < 1
        || row.get::<_, Option<i64>>(11)? != Some(revision)
        || !matches!(row.get_ref(12)?, ValueRef::Text(b"open" | b"sealed"))
        || row.get::<_, Option<i64>>(14)? != Some(3)
        || row
            .get::<_, Option<String>>(13)?
            .as_deref()
            .and_then(decode_hex_32)
            .is_none()
    {
        return Ok(missing);
    }
    let Some(segment) = row.get::<_, Option<String>>(1)? else {
        return Ok(missing);
    };
    if !segment.strip_prefix("SEG-").is_some_and(|digits| {
        (3..=32).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    }) {
        return Ok(missing);
    }
    let Some(sha) = row.get::<_, Option<String>>(15)? else {
        return Ok(missing);
    };
    let Some(expected) = decode_hex_32(&sha) else {
        return Ok(missing);
    };
    let ValueRef::Blob(snapshot) = row.get_ref(17)? else {
        return Ok(missing);
    };
    let digest: [u8; 32] = Sha256::digest(snapshot).into();
    if digest != expected
        || row.get::<_, Option<String>>(3)?.as_deref()
            != Some(&format!("{segment}-r{revision}-{}.md", &sha[..16]))
    {
        return Ok(missing);
    }
    let receipt = receipt_marker(key, &segment, revision, 3);
    if ![1, 2].iter().any(|schema| {
        let prefix = format!(
            "---\nschema: {schema}\nsegment_id: {segment}\nmasking_policy: 3\narchive_receipt: {receipt}\n"
        );
        snapshot.starts_with(prefix.as_bytes())
    }) || std::str::from_utf8(snapshot).is_err()
    {
        // Retained outbound Markdown is serialized as UTF-8. A matching owner
        // marker and stored digest are not enough to prove a decodable copy.
        return Ok(missing);
    }
    Ok(None)
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let hex: &[u8; 64] = hex.as_bytes().try_into().ok()?;
    let mut decoded = [0; 32];
    let digit = |b| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    for (i, byte) in decoded.iter_mut().enumerate() {
        *byte = (digit(hex[2 * i])? << 4) | digit(hex[2 * i + 1])?;
    }
    Some(decoded)
}

fn receipt_marker(key: &[u8; 32], segment: &str, revision: i64, policy: u8) -> String {
    // HMAC-SHA256, with a fixed 32-byte key (zero-padded to SHA-256's block size).
    let mut inner = [0x36; 64];
    let mut outer = [0x5c; 64];
    for (i, b) in key.iter().enumerate() {
        inner[i] ^= b;
        outer[i] ^= b;
    }
    let mut hash = Sha256::new();
    hash.update(inner);
    hash.update(format!(
        "ai-memory-outbound\n{policy}\n{segment}\n{revision}"
    ));
    let mut mac = Sha256::new();
    mac.update(outer);
    mac.update(hash.finalize());
    format!("{:x}", mac.finalize())
}

#[cfg(test)]
#[path = "mask_migration_rehearsal.rs"]
mod rehearsal;
