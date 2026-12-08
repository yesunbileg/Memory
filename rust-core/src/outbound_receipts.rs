//! Transaction-local storage of raw revisions and exact historical receipts.
//! Adapted from the R94 recovery conversion. This module does not own opening,
//! migrating, committing or recovering an archive.
use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

pub const HISTORICAL_POLICY: i64 = 3;
pub const RAW_POLICY: i64 = 4;

pub fn known_policy(policy: i64) -> bool {
    matches!(policy, HISTORICAL_POLICY | RAW_POLICY)
}

pub fn snapshot_sha256(raw: &[u8]) -> String {
    format!("{:x}", Sha256::digest(raw))
}

/// Accept only the current format and exact immutable bytes, never create a
/// historical masking row and never relabel one already retained.
pub fn save_raw_outbound(
    tx: &Transaction<'_>,
    segment: &str,
    revision: i64,
    raw: &[u8],
) -> rusqlite::Result<Option<String>> {
    let sha = snapshot_sha256(raw);
    tx.execute(
        "INSERT OR IGNORE INTO main.outbound_revisions
         (segment_id,revision,masking_policy,sha256,snapshot) VALUES(?1,?2,?3,?4,?5)",
        params![segment, revision, RAW_POLICY, sha, raw],
    )?;
    let matched: Option<bool> = tx
        .query_row(
            "SELECT masking_policy=?3 AND sha256=?4 AND snapshot=?5 FROM main.outbound_revisions
         WHERE segment_id=?1 AND revision=?2",
            params![segment, revision, RAW_POLICY, sha, raw],
            |row| row.get(0),
        )
        .optional()?;
    Ok(matched.is_some_and(|matched| matched).then_some(sha))
}

/// Copy actual stored provenance, but only if it still agrees with the exact
/// policy/hash witness independently verified by the caller in this transaction.
pub fn attest_source(
    tx: &Transaction<'_>,
    source: &str,
    segment: &str,
    revision: i64,
    policy: i64,
    sha: &str,
    observed: f64,
) -> rusqlite::Result<bool> {
    if !known_policy(policy) || !observed.is_finite() || observed < 0.0 {
        return Ok(false);
    }
    Ok(tx.execute(
        "INSERT OR REPLACE INTO main.source_receipts
         (source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state)
         SELECT ?1,segment_id,revision,masking_policy,sha256,?6,'ready'
         FROM main.outbound_revisions WHERE segment_id=?2 AND revision=?3
           AND masking_policy=?4 AND sha256=?5
           AND NOT EXISTS(SELECT 1 FROM main.source_receipts r
                          WHERE r.source_id=?1 AND (r.segment_id!=?2 OR r.revision!=?3))",
        params![source, segment, revision, policy, sha, observed],
    )? == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn raw_insert_links_exact_bytes_without_relabeling_history() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE outbound_revisions(segment_id TEXT,revision INTEGER,masking_policy INTEGER,
              sha256 TEXT,snapshot BLOB,PRIMARY KEY(segment_id,revision));
             CREATE TABLE source_receipts(source_id TEXT PRIMARY KEY,segment_id TEXT,revision INTEGER,
              masking_policy INTEGER,sha256 TEXT,verified_at REAL,remote_state TEXT);",
        ).unwrap();
        let tx = db.transaction().unwrap();
        let old = b"synthetic historical snapshot";
        let raw = b"synthetic exact bytes";
        let old_sha = snapshot_sha256(old);
        tx.execute(
            "INSERT INTO outbound_revisions VALUES ('SEG-001',1,3,?1,?2)",
            params![old_sha, &old[..]],
        )
        .unwrap();
        assert_eq!(save_raw_outbound(&tx, "SEG-001", 1, old).unwrap(), None);
        assert!(attest_source(&tx, "old", "SEG-001", 1, 3, &old_sha, 1.).unwrap());
        assert!(!attest_source(&tx, "refuse", "SEG-001", 1, 4, &old_sha, 1.).unwrap());
        let raw_sha = save_raw_outbound(&tx, "SEG-001", 2, raw).unwrap().unwrap();
        assert_eq!(
            save_raw_outbound(&tx, "SEG-001", 2, raw).unwrap(),
            Some(raw_sha.clone())
        );
        assert_eq!(save_raw_outbound(&tx, "SEG-001", 2, old).unwrap(), None);
        assert!(!attest_source(&tx, "old", "SEG-001", 2, 4, &raw_sha, 2.).unwrap());
        assert!(attest_source(&tx, "new", "SEG-001", 2, 4, &raw_sha, 2.).unwrap());
        assert_eq!(
            tx.query_row(
                "SELECT snapshot FROM outbound_revisions WHERE revision=1",
                [],
                |row| row.get::<_, Vec<u8>>(0)
            )
            .unwrap(),
            old
        );
        assert_eq!(
            tx.query_row(
                "SELECT masking_policy FROM source_receipts WHERE source_id='old'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            3
        );
        assert_eq!(
            tx.query_row(
                "SELECT masking_policy FROM source_receipts WHERE source_id='new'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            4
        );
    }
}
