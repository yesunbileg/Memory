//! Disposable-archive rehearsal. Policy 4 is not active. This test-only
//! transaction does not accept replacement text or expose a publication route.

use super::{JOBS, MAX_BLOB, MAX_JOBS, decode_hex_32, inspect_evidence, job_hold, receipt_marker};
use rusqlite::{Connection, Transaction, TransactionBehavior, TransactionState, params};
use sha2::{Digest, Sha256};

type Result<T> = rusqlite::Result<T>;

fn rehearsal(tx: &Transaction<'_>, job: i64) -> Result<Option<i64>> {
    if tx.transaction_state(None)? != TransactionState::Write
        || tx.pragma_query_value(None, "trusted_schema", |r| r.get::<_, bool>(0))?
        || inspect_evidence(tx)?.candidates == 0
    {
        return Ok(None);
    }
    let key: String = tx.query_row(
        "SELECT value FROM settings WHERE key='receipt_key'",
        [],
        |r| r.get(0),
    )?;
    let key = serde_json::from_str::<String>(&key)
        .ok()
        .and_then(|s| decode_hex_32(&s))
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let qualified = {
        let mut statement = tx.prepare(JOBS)?;
        let mut rows = statement.query([MAX_BLOB as i64, MAX_JOBS as i64 + 1])?;
        let mut hit = None;
        while let Some(row) = rows.next()? {
            if row.get::<_, i64>(24)? != job || job_hold(row, &key)?.is_some() {
                continue;
            }
            hit = Some((
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Vec<u8>>(17)?,
            ));
            break;
        }
        hit
    };
    let Some((segment, old_revision, old)) = qualified else {
        return Ok(None);
    };
    let Some(revision) = old_revision.checked_add(1) else {
        return Ok(None);
    };
    let schema = if old.starts_with(b"---\nschema: 2\n") {
        2
    } else {
        1
    };
    let old_header = header(&key, &segment, old_revision, schema, 3);
    let new_header = header(&key, &segment, revision, schema, 4);
    let Some(body) = old.strip_prefix(old_header.as_bytes()) else {
        return Ok(None);
    };
    // Policy 4 has no admissible renderer yet. Rehearse only an identity-body
    // change with the approved synthetic marker, never caller-supplied bytes.
    let copy = [new_header.as_bytes(), body].concat();
    let sha = format!("{:x}", Sha256::digest(&copy));
    let title = format!("{segment}-r{revision}-{}.md", &sha[..16]);
    if tx.execute(
        "UPDATE main.segments SET revision=?1 WHERE id=?2 AND revision=?3",
        params![revision, segment, old_revision],
    )? != 1
        || tx.execute(
            "UPDATE main.sync_jobs SET stage='superseded' WHERE id=?1 AND stage IN ('pending','blocked')",
            [job],
        )? != 1
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.execute(
        "INSERT INTO main.outbound_revisions VALUES(?1,?2,4,?3,?4)",
        params![segment, revision, sha, copy],
    )?;
    // The new policy is not in force. The rehearsal row deliberately carries
    // no dispatch permission. The old immutable bytes and title are kept.
    tx.execute(
        "INSERT INTO main.sync_jobs(segment_id,revision,title,stage) VALUES(?1,?2,?3,'blocked')",
        params![segment, revision, title],
    )?;
    Ok(Some(revision))
}

fn header(key: &[u8; 32], segment: &str, revision: i64, schema: u8, policy: u8) -> String {
    let marker = receipt_marker(key, segment, revision, policy);
    format!(
        "---\nschema: {schema}\nsegment_id: {segment}\nmasking_policy: {policy}\narchive_receipt: {marker}\n"
    )
}

const KEY: [u8; 32] = [17; 32];

fn archive() -> (Connection, Vec<u8>) {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
        .unwrap();
    conn.execute_batch(include_str!(
        "../../src/ai_memory/archive-schema-revisions.sql"
    ))
    .unwrap();
    conn.execute_batch("PRAGMA user_version=3; PRAGMA trusted_schema=OFF;")
        .unwrap();
    conn.execute(
        "UPDATE settings SET value=?1 WHERE key='receipt_key'",
        [format!("\"{}\"", "11".repeat(32))],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO segments(id,state,revision,content_hash,created_at) VALUES('SEG-001','sealed',1,?1,'fixture')",
        ["a".repeat(64)],
    ).unwrap();
    let body = "timezone: Asia/Ulaanbaatar\n---\n\nМонгол synthetic masked body ⭐\n";
    let original = (header(&KEY, "SEG-001", 1, 2, 3) + body).into_bytes();
    let sha = format!("{:x}", Sha256::digest(&original));
    conn.execute(
        "INSERT INTO outbound_revisions VALUES('SEG-001',1,3,?1,?2)",
        params![sha, original],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_jobs(segment_id,revision,title) VALUES('SEG-001',1,?1)",
        [format!("SEG-001-r1-{}.md", &sha[..16])],
    )
    .unwrap();
    (conn, original)
}

#[test]
fn never_entered_rehearsal_retains_old_bytes_and_repeats_after_rollback() {
    let (mut conn, original) = archive();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(rehearsal(&tx, 1).unwrap(), Some(2));
    tx.rollback().unwrap();
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM outbound_revisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(rehearsal(&tx, 1).unwrap(), Some(2));
    tx.commit().unwrap();
    let (old, new): (Vec<u8>, Vec<u8>) = conn.query_row(
        "SELECT old.snapshot,new.snapshot FROM outbound_revisions old JOIN outbound_revisions new
         USING(segment_id) WHERE old.revision=1 AND new.revision=2 AND old.masking_policy=3 AND new.masking_policy=4",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(old, original);
    assert_eq!(
        new.strip_prefix(header(&KEY, "SEG-001", 2, 2, 4).as_bytes()),
        old.strip_prefix(header(&KEY, "SEG-001", 1, 2, 3).as_bytes()),
    );
    let states: (String, String) = conn
        .query_row(
            "SELECT old.stage,new.stage FROM sync_jobs old JOIN sync_jobs new USING(segment_id)
         WHERE old.revision=1 AND new.revision=2",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(states, ("superseded".into(), "blocked".into()));
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(rehearsal(&tx, 1).unwrap(), None);
    tx.commit().unwrap();
}

#[test]
fn uncertain_or_even_empty_prior_inventory_cannot_be_revised() {
    for update in [
        "UPDATE sync_jobs SET stage='uncertain'",
        "UPDATE sync_jobs SET prior_source_ids='[]'",
        "UPDATE sync_jobs SET attempts=1",
        "UPDATE outbound_revisions SET sha256='invalid'",
        "INSERT INTO settings VALUES('restored_from','{}')",
    ] {
        let (mut conn, original) = archive();
        conn.execute_batch(update).unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(rehearsal(&tx, 1).unwrap(), None);
        tx.commit().unwrap();
        let (actual, revision): (Vec<u8>, i64) = conn.query_row(
            "SELECT o.snapshot,s.revision FROM outbound_revisions o JOIN segments s ON s.id=o.segment_id",
            [], |r| Ok((r.get(0)?,r.get(1)?)),
        ).unwrap();
        assert_eq!((actual, revision), (original, 1));
    }
}

#[test]
#[ignore = "spawned only by the portable archive kill/reopen test"]
fn migration_child() {
    // This test binary, not the installed application, accepts a random
    // disposable fixture directory from its parent test.
    let Some(dir) = std::env::var_os("MEMORY_MASK_REHEARSAL_PRIVATE_FIXTURE") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    assert!(
        dir.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("memory-mask-rehearsal-"))
    );
    let mut conn = Connection::open(dir.join("fixture.sqlite")).unwrap();
    conn.execute_batch("PRAGMA trusted_schema=OFF;").unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(rehearsal(&tx, 1).unwrap(), Some(2));
    std::fs::write(dir.join("transaction-started"), b"ready").unwrap();
    // Parent kills the process here, while the complete state change is
    // uncommitted. A normal return would exercise rollback instead of crash.
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        std::hint::black_box(&tx);
    }
}

#[test]
fn killed_wal_owner_rolls_back_then_reopen_can_apply_once() {
    use std::{
        fs,
        process::{Command, Stdio},
        time::{Duration, Instant, SystemTime},
    };
    let dir = std::env::temp_dir().join(format!(
        "memory-mask-rehearsal-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("fixture.sqlite");
    let (seed, original) = archive();
    let mut disk = Connection::open(&path).unwrap();
    rusqlite::backup::Backup::new(&seed, &mut disk)
        .unwrap()
        .run_to_completion(32, Duration::from_millis(1), None)
        .unwrap();
    disk.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    drop(disk);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "mask_migration::rehearsal::migration_child",
        ])
        .env("MEMORY_MASK_REHEARSAL_PRIVATE_FIXTURE", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    let signal = dir.join("transaction-started");
    while !signal.exists() && Instant::now() < until && child.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(10));
    }
    let ready = signal.exists();
    let _ = child.kill();
    let _ = child.wait();
    assert!(ready, "fixture did not reach the uncommitted write");
    {
        let mut reopened = Connection::open(&path).unwrap();
        reopened
            .execute_batch("PRAGMA trusted_schema=OFF;")
            .unwrap();
        let observed: (Vec<u8>, i64) = reopened.query_row(
            "SELECT o.snapshot,s.revision FROM outbound_revisions o JOIN segments s ON s.id=o.segment_id",
            [], |r| Ok((r.get(0)?,r.get(1)?)),
        ).unwrap();
        assert_eq!(observed, (original, 1));
        let tx = reopened
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(rehearsal(&tx, 1).unwrap(), Some(2));
        tx.commit().unwrap();
    }
    let reopened = Connection::open(&path).unwrap();
    let count: i64 = reopened
        .query_row("SELECT count(*) FROM outbound_revisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
    drop(reopened);
    fs::remove_dir_all(dir).unwrap();
}
