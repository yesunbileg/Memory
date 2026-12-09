//! Exact local source occupancy admitted before the ordinary first upload.
//! This is a read-only archive witness, not provider-ready or send authorization.
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const MAX_PRIOR_BODY: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MappedPrior {
    pub source_id: String,
    pub segment: String,
    pub revision: i64,
    pub title: String,
    pub sha256: String,
    pub original_hash: String,
    pub job_id: i64,
    pub verified_bits: u64,
    state: String,
    created: String,
    registered: bool,
    attempts: i64,
    prior_source_ids: Option<String>,
}

fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl MappedPrior {
    /// Intended after first claim: recheck only the exact established row,
    /// leaving new registration/map counts to the stage's journal guards.
    pub fn verify_unchanged(&self, db: &Connection) -> bool {
        read_mapped(db, &self.source_id).as_ref() == Some(self)
    }
}

fn read_mapped(db: &Connection, source_id: &str) -> Option<MappedPrior> {
    let (witness, snapshot) = db
        .query_row(
            "SELECT m.source_id,m.segment_id,m.revision,j.title,o.sha256,s.content_hash,j.id,
            r.verified_at,s.state,s.created_at,
            EXISTS(SELECT 1 FROM main.registered_sources reg WHERE reg.source_id=m.source_id),
            j.attempts,j.prior_source_ids,o.snapshot
         FROM main.source_map m
         JOIN main.segments s ON s.id=m.segment_id AND s.revision=m.revision
         JOIN main.source_receipts r ON r.source_id=m.source_id
              AND r.segment_id=m.segment_id AND r.revision=m.revision
         JOIN main.outbound_revisions o ON o.segment_id=m.segment_id AND o.revision=m.revision
              AND o.sha256=r.sha256 AND o.masking_policy=r.masking_policy
         JOIN main.sync_jobs j ON j.segment_id=m.segment_id AND j.revision=m.revision
              AND j.new_source_id=m.source_id
         WHERE m.source_id=?1 AND m.revision>0
           AND s.state IN ('open','sealed') AND typeof(s.content_hash)='text'
           AND r.remote_state='ready' AND r.masking_policy=4
           AND j.stage='done' AND j.id>0 AND j.error IS NULL AND j.failure_phase IS NULL
           AND j.next_attempt=0 AND j.attempts BETWEEN 0 AND 65535
           AND j.old_source_ids='[]'
           AND typeof(o.snapshot)='blob' AND length(o.snapshot) BETWEEN 1 AND ?2",
            params![source_id, MAX_PRIOR_BODY],
            |r| {
                Ok((
                    MappedPrior {
                        source_id: r.get(0)?,
                        segment: r.get(1)?,
                        revision: r.get(2)?,
                        title: r.get(3)?,
                        sha256: r.get(4)?,
                        original_hash: r.get(5)?,
                        job_id: r.get(6)?,
                        verified_bits: r.get::<_, f64>(7)?.to_bits(),
                        state: r.get(8)?,
                        created: r.get(9)?,
                        registered: r.get(10)?,
                        attempts: r.get(11)?,
                        prior_source_ids: r.get(12)?,
                    },
                    r.get::<_, Vec<u8>>(13)?,
                ))
            },
        )
        .optional()
        .ok()??;
    let verified = f64::from_bits(witness.verified_bits);
    if !identifier(&witness.source_id)
        || !verified.is_finite()
        || verified < 0.0
        || !hex(&witness.sha256)
        || !hex(&witness.original_hash)
        || !witness
            .segment
            .strip_prefix("SEG-")
            .is_some_and(|s| (3..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
        || witness.title
            != format!(
                "{}-r{}-{}.md",
                witness.segment,
                witness.revision,
                &witness.sha256[..16]
            )
        || format!("{:x}", Sha256::digest(&snapshot)) != witness.sha256
        || crate::local_archive_build::original_digest(db, &witness.segment, &witness.created)
            .as_deref()
            != Some(witness.original_hash.as_str())
    {
        return None;
    }
    if let Some(raw) = &witness.prior_source_ids {
        if raw.len() > 65_536 {
            return None;
        }
        let ids: Vec<String> = serde_json::from_str(raw).ok()?;
        let mut unique = HashSet::new();
        if ids.len() >= 49
            || ids
                .iter()
                .any(|id| !identifier(id) || id == &witness.source_id || !unique.insert(id))
        {
            return None;
        }
    }
    Some(witness)
}

/// Unsupported/ambiguous is outer None. Some(None) proves an empty local
/// baseline with just the fresh candidate. Some(Some(witness)) proves exactly
/// one separate, current, done mapped Markdown segment and no extra history.
pub fn read_baseline(
    db: &Connection,
    fresh_segment: &str,
    fresh_job_id: i64,
) -> Option<Option<MappedPrior>> {
    let (jobs, segments, outbound, maps, receipts, registered, membership_ok):
        (i64, i64, i64, i64, i64, i64, bool) =
        db.query_row(
            "SELECT (SELECT count(*) FROM main.sync_jobs),
                    (SELECT count(*) FROM main.segments),
                    (SELECT count(*) FROM main.outbound_revisions),
                    (SELECT count(*) FROM main.source_map),
                    (SELECT count(*) FROM main.source_receipts),
                    (SELECT count(*) FROM main.registered_sources),
                    NOT EXISTS(SELECT 1 FROM main.messages m
                        WHERE (SELECT count(*) FROM main.segment_messages sm WHERE sm.message_id=m.id)!=1)",
            [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)),
        ).ok()?;
    if !membership_ok {
        return None;
    }
    match (jobs, segments, outbound, maps, receipts, registered) {
        (1, 1, 1, 0, 0, 0) => Some(None),
        (2, 2, 2, 1, 1, 0 | 1) => {
            let source: String = db
                .query_row("SELECT source_id FROM main.source_map", [], |r| r.get(0))
                .ok()?;
            let prior = read_mapped(db, &source)?;
            (prior.job_id != fresh_job_id
                && prior.segment != fresh_segment
                && i64::from(prior.registered) == registered)
                .then_some(Some(prior))
        }
        _ => None,
    }
}

/// Exact built-but-unapproved local Markdown shape. This is a read-only
/// witness; the caller must retain its archive generation and transaction
/// while verifying the candidate digest and deciding whether to enqueue.
/// Outer None is a decline. Some(None) is the unowned first segment;
/// Some(Some(prior)) is one independent already mapped, ready segment.
pub fn read_unapproved_baseline(db: &Connection, new_segment: &str) -> Option<Option<MappedPrior>> {
    if !new_segment
        .strip_prefix("SEG-")
        .is_some_and(|s| (3..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let (created, hash): (String, String) = db
        .query_row(
            "SELECT created_at,content_hash FROM main.segments s
          WHERE id=?1 AND revision>0 AND state IN ('open','sealed')
            AND EXISTS(SELECT 1 FROM main.segment_messages sm WHERE sm.segment_id=s.id)
            AND NOT EXISTS(SELECT 1 FROM main.sync_jobs j WHERE j.segment_id=s.id)
            AND NOT EXISTS(SELECT 1 FROM main.outbound_revisions o WHERE o.segment_id=s.id)
            AND NOT EXISTS(SELECT 1 FROM main.source_map m WHERE m.segment_id=s.id)
            AND NOT EXISTS(SELECT 1 FROM main.source_receipts r WHERE r.segment_id=s.id)",
            [new_segment],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()??;
    if !hex(&hash)
        || crate::local_archive_build::original_digest(db, new_segment, &created).as_deref()
            != Some(hash.as_str())
    {
        return None;
    }
    let (jobs, segments, outbound, maps, receipts, registered, safe):
        (i64, i64, i64, i64, i64, i64, bool) = db.query_row(
        "SELECT (SELECT count(*) FROM main.sync_jobs),
                (SELECT count(*) FROM main.segments),
                (SELECT count(*) FROM main.outbound_revisions),
                (SELECT count(*) FROM main.source_map),
                (SELECT count(*) FROM main.source_receipts),
                (SELECT count(*) FROM main.registered_sources),
                NOT EXISTS(SELECT 1 FROM main.messages m LEFT JOIN main.conversations c ON c.id=m.conversation_id
                           WHERE c.id IS NULL OR (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                             OR (SELECT count(*) FROM main.segment_messages sm WHERE sm.message_id=m.id)!=1
                             OR NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                                 JOIN main.segment_metadata f ON f.segment_id=sm.segment_id
                                     AND f.conversation_id=m.conversation_id WHERE sm.message_id=m.id))
                AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
                AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
                AND NOT EXISTS(SELECT 1 FROM main.checkpoints cp WHERE NOT EXISTS(
                    SELECT 1 FROM main.messages m WHERE cp.key='message-version:' || m.id))",
        [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)),
    ).ok()?;
    if !safe {
        return None;
    }
    match (jobs, segments, outbound, maps, receipts, registered) {
        (0, 1, 0, 0, 0, 0) => Some(None),
        (1, 2, 1, 1, 1, 0 | 1) => {
            let source: String = db
                .query_row("SELECT source_id FROM main.source_map", [], |r| r.get(0))
                .ok()?;
            let prior = read_mapped(db, &source)?;
            (prior.segment != new_segment && i64::from(prior.registered) == registered)
                .then_some(Some(prior))
        }
        _ => None,
    }
}

/// Exactly one ready mapped historical revision of the same segment and one
/// new prepared revision. This is local pre-claim evidence, not provider
/// readiness, retirement/deletion ownership, or dispatch authority.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReplacementPrior {
    pub source_id: String,
    pub segment: String,
    pub revision: i64,
    pub title: String,
    pub sha256: String,
    pub job_id: i64,
    pub verified_bits: u64,
    pub fresh_revision: i64,
    pub fresh_job_id: i64,
    fresh_sha256: String,
    fresh_title: String,
    original_hash: String,
    created: String,
    state: String,
    registered: bool,
    attempts: i64,
    prior_source_ids: Option<String>,
}

impl ReplacementPrior {
    /// Read again under the same authenticated archive and generation before
    /// claiming the pending row. A later stage must use its own journal witness.
    pub fn verify_unchanged(&self, db: &Connection) -> bool {
        read_replacement_baseline(db, &self.segment, self.fresh_revision, self.fresh_job_id)
            .as_ref()
            == Some(self)
    }
    /// Recheck the active successor's immutable evidence independently of
    /// its journal stage. Rules for that stage still belong to the caller.
    pub fn matches_fresh(&self, db: &Connection, sha: &str, title: &str) -> bool {
        if sha != self.fresh_sha256 || title != self.fresh_title {
            return false;
        }
        let snapshot = db.query_row(
            "SELECT o.snapshot FROM main.segments s
             JOIN main.sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
             JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=s.revision
             WHERE s.id=?1 AND s.revision=?2 AND j.id=?3 AND j.title=?4 AND o.sha256=?5
               AND s.content_hash=?6 AND s.created_at=?7 AND s.state=?8 AND o.masking_policy=4
               AND typeof(o.snapshot)='blob' AND length(o.snapshot) BETWEEN 1 AND ?9",
            params![
                self.segment,
                self.fresh_revision,
                self.fresh_job_id,
                title,
                sha,
                self.original_hash,
                self.created,
                self.state,
                MAX_PRIOR_BODY
            ],
            |r| r.get::<_, Vec<u8>>(0),
        );
        snapshot.is_ok_and(|bytes| {
            replacement_snapshot(db, &self.segment, self.fresh_revision, title, sha, &bytes)
                && crate::local_archive_build::original_digest(db, &self.segment, &self.created)
                    .as_deref()
                    == Some(self.original_hash.as_str())
        })
    }

    /// Recheck the old mapped predecessor while the successor job advances.
    pub fn verify_old(&self, db: &Connection) -> bool {
        self.verify_history(db, true)
    }

    /// After the caller's exact map CAS, recheck immutable former ownership,
    /// without requiring the old source to remain the current mapping.
    pub fn verify_old_history(&self, db: &Connection) -> bool {
        self.verify_history(db, false)
    }

    fn verify_history(&self, db: &Connection, require_map: bool) -> bool {
        let row = db.query_row(
            "SELECT o.snapshot,r.verified_at FROM main.sync_jobs j
             JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             JOIN main.source_receipts r ON r.segment_id=j.segment_id AND r.revision=j.revision
                   AND r.source_id=j.new_source_id AND r.sha256=o.sha256
                   AND r.masking_policy=o.masking_policy
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.new_source_id=?4
               AND j.title=?5 AND o.sha256=?6 AND o.masking_policy IN (3,4) AND r.remote_state='ready'
               AND j.stage='done' AND j.error IS NULL AND j.failure_phase IS NULL
               AND j.next_attempt=0 AND j.attempts=?7 AND j.prior_source_ids IS ?8
               AND j.old_source_ids='[]'
               AND EXISTS(SELECT 1 FROM main.registered_sources reg WHERE reg.source_id=?4)=?9
               AND (?10=0 OR EXISTS(SELECT 1 FROM main.source_map m
                         WHERE m.segment_id=?2 AND m.revision=?3 AND m.source_id=?4))
               AND typeof(o.snapshot)='blob' AND length(o.snapshot) BETWEEN 1 AND ?11",
            params![
                self.job_id,
                self.segment,
                self.revision,
                self.source_id,
                self.title,
                self.sha256,
                self.attempts,
                self.prior_source_ids,
                self.registered,
                require_map,
                MAX_PRIOR_BODY
            ],
            |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, f64>(1)?.to_bits())),
        );
        row.is_ok_and(|(bytes, verified)| {
            verified == self.verified_bits
                && replacement_snapshot(
                    db,
                    &self.segment,
                    self.revision,
                    &self.title,
                    &self.sha256,
                    &bytes,
                )
        })
    }
}

#[doc(hidden)]
pub fn replacement_snapshot(
    db: &Connection,
    segment: &str,
    revision: i64,
    title: &str,
    sha: &str,
    bytes: &[u8],
) -> bool {
    if !hex(sha)
        || title != format!("{segment}-r{revision}-{}.md", &sha[..16])
        || format!("{:x}", Sha256::digest(bytes)) != sha
    {
        return false;
    }
    let Some(marker) = crate::local_archive_build::receipt(db, segment, revision) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let policy = db.query_row(
        "SELECT masking_policy FROM main.outbound_revisions
         WHERE segment_id=?1 AND revision=?2 AND sha256=?3 AND snapshot=?4",
        params![segment, revision, sha, bytes],
        |r| r.get::<_, i64>(0),
    );
    let Ok(policy @ (3 | 4)) = policy else {
        return false;
    };
    [1, 2].into_iter().any(|schema| {
        let header = format!("---\nschema: {schema}\nsegment_id: {segment}\nmasking_policy: {policy}\narchive_receipt: {marker}\ntimezone: Asia/Ulaanbaatar\n---\n\n# {segment}\n\n");
        text.strip_prefix(&header).is_some_and(|body| !body.trim().is_empty())
    })
}

pub fn read_replacement_baseline(
    db: &Connection,
    segment: &str,
    fresh_revision: i64,
    fresh_job_id: i64,
) -> Option<ReplacementPrior> {
    // One common first replacement. Multi-revision history/lineage remains
    // on its original path, rather than assuming old evidence is disposable.
    if fresh_revision != 2
        || fresh_job_id <= 0
        || !segment
            .strip_prefix("SEG-")
            .is_some_and(|s| (3..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let (prior, old_snapshot, fresh_snapshot) = db.query_row(
        "SELECT m.source_id,s.id,m.revision,j.title,o.sha256,j.id,r.verified_at,
                n.revision,n.id,p.sha256,n.title,s.content_hash,s.created_at,s.state,
                EXISTS(SELECT 1 FROM main.registered_sources reg WHERE reg.source_id=m.source_id),
                j.attempts,j.prior_source_ids,o.snapshot,p.snapshot
         FROM main.segments s
         JOIN main.source_map m ON m.segment_id=s.id AND m.revision=1
         JOIN main.sync_jobs j ON j.segment_id=s.id AND j.revision=m.revision
                  AND j.new_source_id=m.source_id
         JOIN main.source_receipts r ON r.source_id=m.source_id
                  AND r.segment_id=s.id AND r.revision=m.revision
         JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=m.revision
                  AND o.sha256=r.sha256 AND o.masking_policy=r.masking_policy
         JOIN main.sync_jobs n ON n.segment_id=s.id AND n.revision=s.revision
         JOIN main.outbound_revisions p ON p.segment_id=s.id AND p.revision=s.revision
         WHERE s.id=?1 AND s.revision=?2 AND n.id=?3 AND j.id>0 AND j.id<n.id
           AND s.state IN ('open','sealed') AND typeof(s.content_hash)='text'
           AND r.remote_state='ready' AND r.masking_policy IN (3,4) AND p.masking_policy=4
           AND j.stage='done' AND j.error IS NULL AND j.failure_phase IS NULL
           AND j.next_attempt=0 AND j.attempts BETWEEN 0 AND 65535 AND j.old_source_ids='[]'
           AND n.stage='pending' AND n.error IS NULL AND n.failure_phase IS NULL
           AND n.next_attempt=0 AND n.attempts=0 AND n.old_source_ids='[]'
           AND n.new_source_id IS NULL AND n.prior_source_ids IS NULL
           AND typeof(o.snapshot)='blob' AND length(o.snapshot) BETWEEN 1 AND ?4
           AND typeof(p.snapshot)='blob' AND length(p.snapshot) BETWEEN 1 AND ?4
           AND (j.prior_source_ids IS NULL OR
               (typeof(j.prior_source_ids)='text' AND length(CAST(j.prior_source_ids AS BLOB))<=65536))
           AND (SELECT count(*) FROM main.segments)=1
           AND (SELECT count(*) FROM main.sync_jobs)=2
           AND (SELECT count(*) FROM main.outbound_revisions)=2
           AND (SELECT count(*) FROM main.source_map)=1
           AND (SELECT count(*) FROM main.source_receipts)=1
           AND NOT EXISTS(SELECT 1 FROM main.registered_sources reg WHERE reg.source_id!=m.source_id)
           AND EXISTS(SELECT 1 FROM main.segment_messages sm WHERE sm.segment_id=s.id)
           AND NOT EXISTS(SELECT 1 FROM main.messages msg
               LEFT JOIN main.conversations c ON c.id=msg.conversation_id
               WHERE c.id IS NULL OR (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
               OR (SELECT count(*) FROM main.segment_messages sm
                        WHERE sm.segment_id=s.id AND sm.message_id=msg.id)!=1
               OR NOT EXISTS(SELECT 1 FROM main.segment_metadata f
                                  WHERE f.segment_id=s.id AND f.conversation_id=c.id))
           AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                 LEFT JOIN main.messages msg ON msg.id=sm.message_id
                 WHERE sm.segment_id!=s.id OR msg.id IS NULL)
           AND NOT EXISTS(SELECT 1 FROM main.segment_metadata f
                 WHERE f.segment_id!=s.id OR NOT EXISTS(
                     SELECT 1 FROM main.messages msg WHERE msg.conversation_id=f.conversation_id))
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
           AND NOT EXISTS(SELECT 1 FROM main.checkpoints cp WHERE NOT EXISTS(
                  SELECT 1 FROM main.messages msg WHERE cp.key='message-version:' || msg.id))
           AND NOT EXISTS(SELECT 1 FROM main.settings WHERE
                key IN ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names')
                OR (key='sync_preflight_errors' AND value!='[]')
                OR (key='tui_auto_sync' AND value NOT IN ('null','false')))",
        params![segment, fresh_revision, fresh_job_id, MAX_PRIOR_BODY],
        |r| Ok((
            ReplacementPrior {
                source_id: r.get(0)?, segment: r.get(1)?, revision: r.get(2)?,
                title: r.get(3)?, sha256: r.get(4)?, job_id: r.get(5)?,
                verified_bits: r.get::<_, f64>(6)?.to_bits(),
                fresh_revision: r.get(7)?, fresh_job_id: r.get(8)?,
                fresh_sha256: r.get(9)?, fresh_title: r.get(10)?, original_hash: r.get(11)?,
                created: r.get(12)?, state: r.get(13)?, registered: r.get(14)?,
                attempts: r.get(15)?, prior_source_ids: r.get(16)?,
            },
            r.get::<_, Vec<u8>>(17)?, r.get::<_, Vec<u8>>(18)?,
        )),
    ).optional().ok()??;
    let verified = f64::from_bits(prior.verified_bits);
    if !identifier(&prior.source_id)
        || !verified.is_finite()
        || verified < 0.0
        || !hex(&prior.original_hash)
        || crate::local_archive_build::original_digest(db, segment, &prior.created).as_deref()
            != Some(prior.original_hash.as_str())
        || !replacement_snapshot(db, segment, 1, &prior.title, &prior.sha256, &old_snapshot)
        || !replacement_snapshot(
            db,
            segment,
            2,
            &prior.fresh_title,
            &prior.fresh_sha256,
            &fresh_snapshot,
        )
    {
        return None;
    }
    if let Some(raw) = &prior.prior_source_ids {
        let ids: Vec<String> = serde_json::from_str(raw).ok()?;
        let mut unique = HashSet::new();
        if ids.len() >= 49
            || ids
                .iter()
                .any(|id| !identifier(id) || id == &prior.source_id || !unique.insert(id))
        {
            return None;
        }
    }
    Some(prior)
}

/// One exact current raw revision with established historical read-only
/// ownership, before the new immutable snapshot/job exists.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UnapprovedReplacement {
    pub segment: String,
    pub revision: i64,
    pub original_hash: String,
    pub source_id: String,
    created: String,
    state: String,
    old_job_id: i64,
    old_title: String,
    old_sha256: String,
    old_verified_bits: u64,
    old_registered: bool,
    old_attempts: i64,
    old_prior_source_ids: Option<String>,
}

impl UnapprovedReplacement {
    pub fn work_proof(&self) -> (&str, &str) {
        (&self.old_title, &self.old_sha256)
    }

    pub fn verify_unchanged(&self, db: &Connection) -> bool {
        read_unapproved_replacement(db, &self.segment).as_ref() == Some(self)
    }

    /// Called after provisional enqueue SQL, under the same write owner,
    /// before staging the new work file or committing. The caller still
    /// supplies exact normal Policy3, file, lock, and provider fences.
    pub fn prepared(&self, db: &Connection, new_job_id: i64) -> Option<ReplacementPrior> {
        let ready = read_replacement_baseline(db, &self.segment, self.revision, new_job_id)?;
        (ready.source_id == self.source_id
            && ready.created == self.created
            && ready.state == self.state
            && ready.original_hash == self.original_hash
            && ready.job_id == self.old_job_id
            && ready.title == self.old_title
            && ready.sha256 == self.old_sha256
            && ready.verified_bits == self.old_verified_bits
            && ready.registered == self.old_registered
            && ready.attempts == self.old_attempts
            && ready.prior_source_ids == self.old_prior_source_ids)
            .then_some(ready)
    }
}

pub fn read_unapproved_replacement(
    db: &Connection,
    segment: &str,
) -> Option<UnapprovedReplacement> {
    read_unapproved_replacement_at(db, segment, 2)
}

pub(crate) fn read_append_predecessor(
    db: &Connection,
    segment: &str,
) -> Option<UnapprovedReplacement> {
    read_unapproved_replacement_at(db, segment, 1)
}

impl UnapprovedReplacement {
    pub(crate) fn historical_work_proof(&self) -> (&str, &str) {
        (&self.old_title, &self.old_sha256)
    }

    pub(crate) fn follows_append(&self, prior: &Self) -> bool {
        prior.revision == 1
            && self.revision == 2
            && self.segment == prior.segment
            && self.original_hash != prior.original_hash
            && self.source_id == prior.source_id
            && self.created == prior.created
            && self.state == prior.state
            && self.state == "open"
            && self.old_job_id == prior.old_job_id
            && self.old_title == prior.old_title
            && self.old_sha256 == prior.old_sha256
            && self.old_verified_bits == prior.old_verified_bits
            && self.old_registered == prior.old_registered
            && self.old_attempts == prior.old_attempts
            && self.old_prior_source_ids == prior.old_prior_source_ids
    }
}

fn read_unapproved_replacement_at(
    db: &Connection,
    segment: &str,
    revision: i64,
) -> Option<UnapprovedReplacement> {
    if !segment
        .strip_prefix("SEG-")
        .is_some_and(|s| (3..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let (w, snapshot) = db.query_row(
        "SELECT s.id,s.revision,s.content_hash,m.source_id,s.created_at,s.state,
                j.id,j.title,o.sha256,r.verified_at,
                EXISTS(SELECT 1 FROM main.registered_sources reg WHERE reg.source_id=m.source_id),
                j.attempts,j.prior_source_ids,o.snapshot
         FROM main.segments s
         JOIN main.source_map m ON m.segment_id=s.id AND m.revision=1
         JOIN main.sync_jobs j ON j.segment_id=s.id AND j.revision=m.revision
                  AND j.new_source_id=m.source_id
         JOIN main.source_receipts r ON r.source_id=m.source_id
                  AND r.segment_id=s.id AND r.revision=m.revision
         JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=m.revision
                  AND o.sha256=r.sha256 AND o.masking_policy=r.masking_policy
         WHERE s.id=?1 AND s.revision=?3 AND j.id>0
           AND (?3=2 OR s.state='open')
           AND s.state IN ('open','sealed') AND typeof(s.content_hash)='text'
           AND r.remote_state='ready' AND r.masking_policy IN (3,4)
           AND j.stage='done' AND j.error IS NULL AND j.failure_phase IS NULL
           AND j.next_attempt=0 AND j.attempts BETWEEN 0 AND 65535 AND j.old_source_ids='[]'
           AND typeof(o.snapshot)='blob' AND length(o.snapshot) BETWEEN 1 AND ?2
           AND (j.prior_source_ids IS NULL OR
               (typeof(j.prior_source_ids)='text' AND length(CAST(j.prior_source_ids AS BLOB))<=65536))
           AND (SELECT count(*) FROM main.segments)=1
           AND (SELECT count(*) FROM main.sync_jobs)=1
           AND (SELECT count(*) FROM main.outbound_revisions)=1
           AND (SELECT count(*) FROM main.source_map)=1
           AND (SELECT count(*) FROM main.source_receipts)=1
           AND (SELECT count(*) FROM main.registered_sources)=1
           AND EXISTS(SELECT 1 FROM main.registered_sources reg WHERE reg.source_id=m.source_id)
           AND EXISTS(SELECT 1 FROM main.segment_messages sm WHERE sm.segment_id=s.id)
           AND NOT EXISTS(SELECT 1 FROM main.messages msg
               LEFT JOIN main.conversations c ON c.id=msg.conversation_id
               WHERE c.id IS NULL OR (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
               OR (?3=2 AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                        WHERE sm.segment_id=s.id AND sm.message_id=msg.id))
               OR ((?3=2 OR EXISTS(SELECT 1 FROM main.segment_messages sm
                        WHERE sm.segment_id=s.id AND sm.message_id=msg.id))
                   AND NOT EXISTS(SELECT 1 FROM main.segment_metadata f
                                  WHERE f.segment_id=s.id AND f.conversation_id=c.id)))
           AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                 LEFT JOIN main.messages msg ON msg.id=sm.message_id
                 WHERE sm.segment_id!=s.id OR msg.id IS NULL)
           AND NOT EXISTS(SELECT 1 FROM main.segment_metadata f
                 WHERE f.segment_id!=s.id OR NOT EXISTS(
                     SELECT 1 FROM main.messages msg WHERE msg.conversation_id=f.conversation_id))
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
           AND NOT EXISTS(SELECT 1 FROM main.checkpoints cp WHERE NOT EXISTS(
                  SELECT 1 FROM main.messages msg WHERE cp.key='message-version:' || msg.id))
           AND NOT EXISTS(SELECT 1 FROM main.settings WHERE
                key IN ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names')
                OR (key='sync_preflight_errors' AND value!='[]')
                OR (key='tui_auto_sync' AND value NOT IN ('null','false')))",
        params![segment, MAX_PRIOR_BODY, revision],
        |r| Ok((
            UnapprovedReplacement {
                segment:r.get(0)?, revision:r.get(1)?, original_hash:r.get(2)?, source_id:r.get(3)?,
                created:r.get(4)?, state:r.get(5)?, old_job_id:r.get(6)?, old_title:r.get(7)?,
                old_sha256:r.get(8)?, old_verified_bits:r.get::<_,f64>(9)?.to_bits(),
                old_registered:r.get(10)?, old_attempts:r.get(11)?, old_prior_source_ids:r.get(12)?,
            }, r.get::<_,Vec<u8>>(13)?,
        )),
    ).optional().ok()??;
    let verified = f64::from_bits(w.old_verified_bits);
    if !identifier(&w.source_id)
        || !verified.is_finite()
        || verified < 0.0
        || !hex(&w.original_hash)
        || crate::local_archive_build::original_digest(db, segment, &w.created).as_deref()
            != Some(w.original_hash.as_str())
        || !replacement_snapshot(db, segment, 1, &w.old_title, &w.old_sha256, &snapshot)
    {
        return None;
    }
    if let Some(raw) = &w.old_prior_source_ids {
        let ids: Vec<String> = serde_json::from_str(raw).ok()?;
        let mut unique = HashSet::new();
        if ids.len() >= 49
            || ids
                .iter()
                .any(|id| !identifier(id) || id == &w.source_id || !unique.insert(id))
        {
            return None;
        }
    }
    Some(w)
}

#[cfg(test)]
mod unapproved_tests {
    use super::*;

    pub(super) fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
            .unwrap();
        db.execute_batch(include_str!(
            "../../src/ai_memory/archive-schema-revisions.sql"
        ))
        .unwrap();
        db
    }

    pub(super) fn add_segment(db: &Connection, id: &str, state: &str) {
        let created = "2026-01-01T00:00:00Z";
        db.execute(
            "INSERT INTO conversations(id,external_id,platform,account,models)
            VALUES(?1,?1,'chatgpt','synthetic-local','[]')",
            [id],
        )
        .unwrap();
        db.execute("INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
            VALUES(?1,?1,?1,1,'user','text','synthetic text','hash')", [id]).unwrap();
        db.execute(
            "INSERT INTO segments(id,state,revision,created_at) VALUES(?1,?2,1,?3)",
            params![id, state, created],
        )
        .unwrap();
        db.execute("INSERT INTO segment_messages VALUES(?1,?1,0)", [id])
            .unwrap();
        db.execute(
            "INSERT INTO segment_metadata SELECT id,id,json_object(
            'id',id,'external_id',external_id,'platform',platform,'account',account,
            'title',title,'models',json(models),'project',project,'created_at',created_at,
            'updated_at',updated_at,'source_url',source_url) FROM conversations WHERE id=?1",
            [id],
        )
        .unwrap();
        let hash = crate::local_archive_build::original_digest(db, id, created).unwrap();
        db.execute(
            "UPDATE segments SET content_hash=?1 WHERE id=?2",
            params![hash, id],
        )
        .unwrap();
    }

    fn mapped() -> Connection {
        let db = fixture();
        add_segment(&db, "SEG-001", "sealed");
        add_segment(&db, "SEG-002", "open");
        let bytes = b"Previously approved synthetic Markdown.\n";
        let hash = format!("{:x}", Sha256::digest(bytes));
        let title = format!("SEG-001-r1-{}.md", &hash[..16]);
        db.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-001',1,4,?1,?2)",
            params![hash, bytes],
        )
        .unwrap();
        db.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id,prior_source_ids)
             VALUES(7,'SEG-001',1,?1,'done','source-old','[]')",[title]).unwrap();
        db.execute(
            "INSERT INTO source_map VALUES('SEG-001','source-old',1)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO source_receipts VALUES('source-old','SEG-001',1,4,?1,123.5,'ready')",
            [hash],
        )
        .unwrap();
        db
    }

    #[test]
    fn shared_witness_is_read_only_and_keeps_prior_exact() {
        let plain = fixture();
        add_segment(&plain, "SEG-001", "open");
        assert_eq!(read_unapproved_baseline(&plain, "SEG-001"), Some(None));
        for registered in [false, true] {
            let db = mapped();
            if registered {
                db.execute("INSERT INTO registered_sources VALUES('source-old')", [])
                    .unwrap();
            }
            let changes = db.total_changes();
            let witness = read_unapproved_baseline(&db, "SEG-002").unwrap().unwrap();
            assert_eq!(witness.source_id, "source-old");
            assert_eq!(witness.job_id, 7);
            assert_eq!(witness.verified_bits, 123.5_f64.to_bits());
            assert!(witness.verify_unchanged(&db));
            assert_eq!(db.total_changes(), changes);
            assert_eq!(read_unapproved_baseline(&db, "SEG-001"), None);
        }
    }

    #[test]
    fn refuses_extra_or_changed_history_and_inexact_horizon() {
        for corruption in [
            "UPDATE source_receipts SET remote_state='unready'",
            "UPDATE sync_jobs SET stage='cleanup'",
            "UPDATE outbound_revisions SET snapshot=x'00'",
            "UPDATE messages SET text='changed old text' WHERE id='SEG-001'",
            "UPDATE messages SET text='changed fresh text' WHERE id='SEG-002'",
            "INSERT INTO registered_sources VALUES('unrelated-source')",
            "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(8,'SEG-002',1,'other')",
            "INSERT INTO segment_messages VALUES('SEG-001','SEG-002',1)",
            "DELETE FROM segment_metadata WHERE segment_id='SEG-002'",
            "INSERT INTO checkpoints VALUES('remote-absence:SEG-001:1','null')",
        ] {
            let db = mapped();
            db.execute_batch(corruption).unwrap();
            let changes = db.total_changes();
            assert_eq!(
                read_unapproved_baseline(&db, "SEG-002"),
                None,
                "{corruption}"
            );
            assert_eq!(db.total_changes(), changes);
        }
    }
}

#[cfg(test)]
mod replacement_tests {
    use super::*;

    fn fixture() -> Connection {
        let db = super::unapproved_tests::fixture();
        super::unapproved_tests::add_segment(&db, "SEG-001", "open");
        db.execute_batch(
            "UPDATE segments SET revision=2;
            INSERT INTO source_map VALUES('SEG-001','source-old',1);
            INSERT INTO registered_sources VALUES('source-old');",
        )
        .unwrap();
        for revision in [1, 2] {
            let marker = crate::local_archive_build::receipt(&db, "SEG-001", revision).unwrap();
            let text = format!(
                "---\nschema: 2\nsegment_id: SEG-001\nmasking_policy: 4\narchive_receipt: {marker}\ntimezone: Asia/Ulaanbaatar\n---\n\n# SEG-001\n\nSynthetic revision {revision}.\n"
            );
            let sha = format!("{:x}", Sha256::digest(text.as_bytes()));
            let title = format!("SEG-001-r{revision}-{}.md", &sha[..16]);
            db.execute(
                "INSERT INTO outbound_revisions VALUES('SEG-001',?1,4,?2,?3)",
                params![revision, sha, text.as_bytes()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(?1,'SEG-001',?1,?2)",
                params![revision, title],
            )
            .unwrap();
            if revision == 1 {
                db.execute("INSERT INTO source_receipts VALUES('source-old','SEG-001',1,4,?1,12.5,'ready')", [&sha]).unwrap();
                db.execute("UPDATE sync_jobs SET stage='done', new_source_id='source-old', attempts=1 WHERE id=1", []).unwrap();
            }
        }
        db
    }

    #[test]
    fn unapproved_transition_requires_same_old_evidence_after_staging() {
        let mut db = fixture();
        let (title, sha, bytes): (String, String, Vec<u8>) = db
            .query_row(
                "SELECT j.title,o.sha256,o.snapshot FROM main.sync_jobs j
            JOIN main.outbound_revisions o USING(segment_id,revision) WHERE j.id=2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        db.execute_batch(
            "DELETE FROM sync_jobs WHERE id=2;
            DELETE FROM outbound_revisions WHERE revision=2;",
        )
        .unwrap();
        let prior = read_unapproved_replacement(&db, "SEG-001").unwrap();
        assert_eq!(prior.revision, 2);
        assert!(prior.verify_unchanged(&db));
        assert!(prior.prepared(&db, 2).is_none());
        let tx = db.transaction().unwrap();
        tx.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-001',2,4,?1,?2)",
            params![sha, bytes],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(2,'SEG-001',2,?1)",
            [title],
        )
        .unwrap();
        assert!(!prior.verify_unchanged(&tx));
        assert!(prior.prepared(&tx, 2).is_some());
        tx.execute("UPDATE source_receipts SET verified_at=99", [])
            .unwrap();
        assert!(read_replacement_baseline(&tx, "SEG-001", 2, 2).is_some());
        assert!(prior.prepared(&tx, 2).is_none());
        tx.rollback().unwrap();
        assert!(prior.verify_unchanged(&db));
    }

    #[test]
    fn unapproved_replacement_requires_exact_owned_old_and_current_raw() {
        for mutation in [
            "DELETE FROM registered_sources",
            "UPDATE registered_sources SET source_id='foreign'",
            "UPDATE outbound_revisions SET snapshot=x'42'",
            "UPDATE source_receipts SET remote_state='unready'",
            "UPDATE messages SET text='untracked raw edit'",
            "UPDATE conversations SET external_id='dot:example'",
            "UPDATE settings SET value=json_quote(hex(zeroblob(32))) WHERE key='receipt_key'",
            "INSERT INTO checkpoints VALUES('markdown-attempt-binding:2','{}')",
        ] {
            let db = fixture();
            db.execute_batch(
                "DELETE FROM sync_jobs WHERE id=2;
                DELETE FROM outbound_revisions WHERE revision=2;",
            )
            .unwrap();
            assert!(read_unapproved_replacement(&db, "SEG-001").is_some());
            db.execute_batch(mutation).unwrap();
            assert!(
                read_unapproved_replacement(&db, "SEG-001").is_none(),
                "{mutation}"
            );
        }
    }

    #[test]
    fn historical_and_current_attestations_survive_without_changes() {
        let db = fixture();
        let changes = db.total_changes();
        let witness = read_replacement_baseline(&db, "SEG-001", 2, 2).unwrap();
        assert_eq!(witness.source_id, "source-old");
        assert_eq!(witness.revision, 1);
        assert!(witness.verify_unchanged(&db));
        assert!(witness.verify_old(&db));
        assert!(witness.verify_old_history(&db));
        assert_eq!(db.total_changes(), changes);
        db.execute_batch("UPDATE sync_jobs SET stage='processing' WHERE id=2;")
            .unwrap();
        assert!(!witness.verify_unchanged(&db));
        assert!(witness.verify_old(&db));
        assert!(witness.matches_fresh(&db, &witness.fresh_sha256, &witness.fresh_title));
        assert!(!witness.matches_fresh(&db, &witness.sha256, &witness.fresh_title));
        db.execute_batch("UPDATE source_map SET source_id='source-fresh', revision=2;")
            .unwrap();
        assert!(!witness.verify_old(&db));
        assert!(witness.verify_old_history(&db));
        db.execute_batch("UPDATE source_receipts SET verified_at=13 WHERE source_id='source-old';")
            .unwrap();
        assert!(!witness.verify_old_history(&db));
        db.execute_batch("UPDATE messages SET text='edited during claim';")
            .unwrap();
        assert!(!witness.matches_fresh(&db, &witness.fresh_sha256, &witness.fresh_title));
    }

    #[test]
    fn rejects_changed_archive_or_journal_evidence() {
        for sql in [
            "UPDATE outbound_revisions SET snapshot=x'00' WHERE revision=1",
            "UPDATE outbound_revisions SET snapshot=x'00' WHERE revision=2",
            "UPDATE source_map SET revision=2",
            "UPDATE source_receipts SET remote_state='unready'",
            "UPDATE sync_jobs SET stage='uncertain' WHERE id=1",
            "UPDATE sync_jobs SET attempts=1 WHERE id=2",
            "UPDATE sync_jobs SET prior_source_ids='[]' WHERE id=2",
            "UPDATE sync_jobs SET old_source_ids='[\"source-old\"]' WHERE id=2",
            "UPDATE sync_jobs SET prior_source_ids='[\"source-old\"]' WHERE id=1",
            "INSERT INTO checkpoints VALUES('markdown-attempt-binding:2','{}')",
            "INSERT INTO registered_sources VALUES('foreign')",
            "UPDATE messages SET text='untracked change'",
            "UPDATE conversations SET external_id='dot:synthetic'",
            "DELETE FROM segment_metadata",
            "INSERT INTO settings VALUES('docs_web_session','{}')",
            "UPDATE settings SET value=json_quote(hex(zeroblob(32))) WHERE key='receipt_key'",
        ] {
            let db = fixture();
            db.execute_batch(sql).unwrap();
            let changes = db.total_changes();
            assert!(
                read_replacement_baseline(&db, "SEG-001", 2, 2).is_none(),
                "{sql}"
            );
            assert_eq!(db.total_changes(), changes);
        }
    }
}
