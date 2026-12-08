//! Candidate for local receipt ownership at a bound browser write. The
//! observation must come from a trusted read adapter, never the socket caller.
//! Deliberately test-only until a real authenticated adapter is installed.

use super::{DetachedImportError, Result, storage};
use rusqlite::{OptionalExtension as _, Transaction, params};
use sha2::{Digest as _, Sha256};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
const MASKING_POLICY: i64 = 3;
const MAX_SNAPSHOT: i64 = 16 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub(super) struct ReceiptReview {
    notebook: String,
    source: String,
    segment: String,
    revision: i64,
    sha256: String,
}

// A typed value held on the service side. This is deliberately not Deserialize;
// the Unix client can neither assert provider identity nor spoof a ready read.
pub(super) struct AdapterObservation<'a> {
    pub notebook: &'a str,
    pub source: &'a str,
    pub ready: bool,
    pub snapshot: &'a [u8],
}

impl ReceiptReview {
    pub(super) fn matches(&self, result: AdapterObservation<'_>) -> bool {
        result.ready
            && result.notebook == self.notebook
            && result.source == self.source
            && result.snapshot.len() <= MAX_SNAPSHOT as usize
            && format!("{:x}", Sha256::digest(result.snapshot)) == self.sha256
    }
}

pub(super) fn review(tx: &Transaction<'_>, job: i64, conversation: &str) -> Result<ReceiptReview> {
    // One narrow class only: already linked, pending cleanup, no historical
    // unknown predecessor set. For all other jobs leave existing ownership
    // unchanged rather than treating an archive-local source ID as authority.
    let proof = tx
        .query_row(
            "SELECT n.value,r.source_id,r.segment_id,r.revision,r.sha256,o.snapshot
          FROM main.sync_jobs AS j
          JOIN main.segments AS s ON s.id=j.segment_id AND s.revision=j.revision
          JOIN main.source_map AS m ON m.segment_id=j.segment_id
              AND m.revision=j.revision AND m.source_id=j.new_source_id
          JOIN main.registered_sources AS g ON g.source_id=m.source_id
          JOIN main.source_receipts AS r ON r.source_id=m.source_id
              AND r.segment_id=m.segment_id AND r.revision=m.revision
          JOIN main.outbound_revisions AS o ON o.segment_id=r.segment_id
              AND o.revision=r.revision AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
          JOIN main.settings AS n ON n.key='notebook_id'
          WHERE j.id=?1 AND s.state='sealed' AND j.stage='cleanup'
            AND j.prior_source_ids='[]' AND j.old_source_ids='[]'
            AND j.error IS NULL AND j.failure_phase IS NULL
            AND r.remote_state='ready' AND r.masking_policy=?3
            AND typeof(r.verified_at) IN ('integer','real') AND r.verified_at>0
            AND typeof(o.snapshot)='blob' AND length(o.snapshot) BETWEEN 1 AND ?4
            AND typeof(r.source_id)='text' AND length(r.source_id) BETWEEN 1 AND 128
            AND EXISTS(SELECT 1 FROM main.segment_messages AS sm
                       JOIN main.messages AS q ON q.id=sm.message_id
                       WHERE sm.segment_id=s.id AND q.conversation_id=?2)",
            params![job, conversation, MASKING_POLICY, MAX_SNAPSHOT],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Vec<u8>>(5)?,
                ))
            },
        )
        .optional()
        .map_err(storage)?
        .ok_or(NO)?;
    let (notebook, source, segment, revision, sha256, snapshot) = proof;
    let notebook: String = serde_json::from_str(&notebook).map_err(|_| NO)?;
    if revision < 1
        || !source
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        || format!("{:x}", Sha256::digest(snapshot)) != sha256
    {
        return Err(NO);
    }
    Ok(ReceiptReview {
        notebook,
        source,
        segment,
        revision,
        sha256,
    })
}
