use memory_rust_catalog::mask_migration::plan_v4_preview;
use rusqlite::Connection;
use serde_json::{Value, json};

const SEED: &str = include_str!("fixtures/mask_migration_seed.sql");

fn seed_journal_archive(db: &Connection) {
    db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    db.execute_batch("DELETE FROM settings WHERE key='receipt_key'")
        .unwrap();
    for table in ["segments", "settings", "outbound_revisions", "sync_jobs"] {
        let prefix = format!("INSERT INTO \"{table}\" ");
        db.execute_batch(SEED.lines().find(|line| line.starts_with(&prefix)).unwrap())
            .unwrap();
    }
}

#[test]
fn pinned_preview_matches_real_python_archive_oracle_without_mutation() {
    let cases: Value =
        serde_json::from_str(include_str!("fixtures/mask_migration_python_oracle.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(SEED).unwrap();
        db.execute_batch(case[1].as_str().unwrap()).unwrap();
        let read_snapshot = |db: &Connection| {
            db.query_row("SELECT hex(snapshot) FROM outbound_revisions", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
        };
        let before = read_snapshot(&db);
        let changes = db.total_changes();
        db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")
            .unwrap();
        let tx = db.transaction().unwrap();
        tx.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
        let plan = plan_v4_preview(&tx);
        assert_eq!(
            json!([plan.candidates, plan.holds]),
            json!([case[2], case[3]]),
            "{}",
            case[0]
        );
        assert_eq!(read_snapshot(&tx), before, "{}", case[0]);
        assert_eq!(tx.total_changes(), changes);
        tx.commit().unwrap();
    }
}

#[test]
fn weak_or_unsafe_owner_is_held_before_job_inspection() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(SEED).unwrap();
    let tx = db.transaction().unwrap();
    assert_eq!(plan_v4_preview(&tx).holds, ["read_snapshot_required"]);
    tx.rollback().unwrap();
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=ON")
        .unwrap();
    let tx = db.transaction().unwrap();
    assert_eq!(plan_v4_preview(&tx).holds, ["read_snapshot_required"]);
    tx.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap();
    assert_eq!(plan_v4_preview(&tx).holds, ["unsafe_owner_settings"]);
}

#[test]
fn migration_preview_stays_read_only_across_dispatch_crash_and_reopen() {
    use memory_rust_catalog::sync_journal::{Attempt, Report, run};
    use std::{env, fs, path::Path, process};

    const CRASH_DB: &str = "MEMORY_MASK_MIGRATION_TEST_CRASH_DB";

    fn preview(db: &mut Connection) -> (usize, Vec<&'static str>) {
        db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")
            .unwrap();
        let tx = db.transaction().unwrap();
        let before = archive_state(&tx);
        let changes = tx.total_changes();
        let plan = plan_v4_preview(&tx);
        assert_eq!(archive_state(&tx), before);
        assert_eq!(tx.total_changes(), changes);
        tx.commit().unwrap();
        (plan.candidates, plan.holds)
    }

    fn archive_state(db: &Connection) -> (String, Option<String>, String, String, String) {
        db.query_row(
            "SELECT stage, prior_source_ids, title, sha256, hex(snapshot)
             FROM sync_jobs JOIN outbound_revisions USING (segment_id,revision)",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap()
    }

    if let Some(path) = env::var_os(CRASH_DB) {
        let mut db = Connection::open(Path::new(&path)).unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL",
        )
        .unwrap();
        let approved: Vec<u8> = db
            .query_row("SELECT snapshot FROM outbound_revisions", [], |row| {
                row.get(0)
            })
            .unwrap();
        let outcome = run(
            &mut db,
            Attempt {
                job_id: 1,
                now: 10.0,
                masking_policy: 3,
                approved_bytes: &approved,
                prior_sources: &[],
            },
            |_, _| process::exit(71),
        );
        panic!("dispatch boundary not reached: {outcome:?}");
    }

    let directory = env::temp_dir().join(format!("memory-mask-crash-{}", process::id()));
    fs::create_dir(&directory).unwrap();
    let path = directory.join("archive.sqlite");
    let mut db = Connection::open(&path).unwrap();
    seed_journal_archive(&db);
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL")
        .unwrap();
    assert_eq!(preview(&mut db), (1, vec![]));
    let before = archive_state(&db);
    drop(db);

    let child = process::Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "migration_preview_stays_read_only_across_dispatch_crash_and_reopen",
        ])
        .env(CRASH_DB, &path)
        .status()
        .unwrap();
    assert_eq!(child.code(), Some(71));

    let mut db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL")
        .unwrap();
    let approved: Vec<u8> = db
        .query_row("SELECT snapshot FROM outbound_revisions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        run(
            &mut db,
            Attempt {
                job_id: 1,
                now: 20.0,
                masking_policy: 3,
                approved_bytes: &approved,
                prior_sources: &[],
            },
            |_, _| panic!("crash replay must not call transport"),
        )
        .unwrap(),
        Report::NotEligible,
    );
    let after = archive_state(&db);
    assert_eq!(
        after,
        (
            "uploading".into(),
            Some("[]".into()),
            before.2,
            before.3,
            before.4
        )
    );
    assert_eq!(preview(&mut db), (0, vec!["unresolved_upload"]));
    assert_eq!(archive_state(&db), after);
    drop(db);

    let mut db = Connection::open(&path).unwrap();
    db.execute_batch("UPDATE sync_jobs SET stage='pending'")
        .unwrap();
    // A pending status alone, without clearing the durable prior-inventory
    // record from the earlier claim, never proves an unsubmitted snapshot.
    assert_eq!(
        preview(&mut db),
        (0, vec!["not_proven_never_entered_upload"])
    );
    drop(db);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn invalid_utf8_is_not_a_policy_migration_candidate() {
    use sha2::{Digest, Sha256};

    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(SEED).unwrap();
    let mut snapshot: Vec<u8> = db
        .query_row("SELECT snapshot FROM outbound_revisions", [], |r| r.get(0))
        .unwrap();
    // Keep the owner marker and other provenance in sync. Legitimate outbound
    // Markdown still cannot have been written with this malformed encoding.
    snapshot.push(0xff);
    let sha = format!("{:x}", Sha256::digest(&snapshot));
    db.execute(
        "UPDATE outbound_revisions SET snapshot=?1,sha256=?2",
        rusqlite::params![snapshot, sha],
    )
    .unwrap();
    db.execute(
        "UPDATE sync_jobs SET title=?1",
        [format!("SEG-001-r1-{}.md", &sha[..16])],
    )
    .unwrap();
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")
        .unwrap();
    let tx = db.transaction().unwrap();
    tx.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap();
    let plan = plan_v4_preview(&tx);
    assert_eq!(plan.candidates, 0);
    assert_eq!(plan.holds, ["missing_v3_provenance"]);
}

#[test]
fn superseded_ambiguous_revision_holds_pristine_successor_and_retains_both_snapshots() {
    use memory_rust_catalog::sync_journal::{Attempt, Failure, Report, run};
    use rusqlite::params;
    use sha2::{Digest, Sha256};

    fn snapshots(db: &Connection) -> Vec<(i64, i64, String, Vec<u8>)> {
        db.prepare("SELECT revision,masking_policy,sha256,snapshot FROM outbound_revisions ORDER BY revision")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    for ambiguous in [false, true] {
        let mut db = Connection::open("").unwrap();
        seed_journal_archive(&db);
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL",
        )
        .unwrap();
        let original = snapshots(&db).pop().unwrap();
        if ambiguous {
            assert_eq!(
                run(
                    &mut db,
                    Attempt {
                        job_id: 1,
                        now: 10.0,
                        masking_policy: 3,
                        approved_bytes: &original.3,
                        prior_sources: &[],
                    },
                    |_, bytes| {
                        assert_eq!(bytes, original.3);
                        Err(Failure::AckLost)
                    },
                )
                .unwrap(),
                Report::Held(Failure::AckLost),
            );
        }
        let previous = db
            .query_row(
                "SELECT stage,prior_source_ids,error FROM sync_jobs WHERE id=1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            previous,
            if ambiguous {
                (
                    "uncertain".into(),
                    Some("[]".into()),
                    Some("upload_uncertain".into()),
                )
            } else {
                ("pending".into(), None, None)
            }
        );

        // Simulate a later source revision on this disposable archive. Only the
        // old job's stage changes; any durable publication evidence stays put.
        // The independently computed marker is for the fixture's key, SEG-001/r2.
        let successor = concat!(
            "---\nschema: 2\nsegment_id: SEG-001\nmasking_policy: 3\narchive_receipt: ",
            "0d0d1a8d11d0a97d51b763f5feb372fbb8febf4d019443704d7ce412e170e007",
            "\n---\n\nSynthetic successor\n",
        )
        .as_bytes();
        let digest = format!("{:x}", Sha256::digest(successor));
        let tx = db.transaction().unwrap();
        tx.execute_batch(
            "UPDATE sync_jobs SET stage='superseded' WHERE id=1;
                          UPDATE segments SET revision=2 WHERE id='SEG-001'",
        )
        .unwrap();
        tx.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-001',2,3,?1,?2)",
            params![digest, successor],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(2,'SEG-001',2,?1)",
            [format!("SEG-001-r2-{}.md", &digest[..16])],
        )
        .unwrap();
        tx.commit().unwrap();

        let retained = vec![original, (2, 3, digest, successor.to_vec())];
        assert_eq!(snapshots(&db), retained);
        db.execute_batch("PRAGMA query_only=ON").unwrap();
        let tx = db.transaction().unwrap();
        assert_eq!(snapshots(&tx), retained); // Pin the exact snapshot before planning.
        let changes = tx.total_changes();
        let plan = plan_v4_preview(&tx);
        if ambiguous {
            assert_eq!(plan.candidates, 0);
            assert_eq!(plan.holds, ["not_proven_never_entered_upload"]);
        } else {
            assert_eq!(plan.candidates, 1);
            assert!(plan.holds.is_empty());
        }
        assert_eq!(tx.total_changes(), changes);
        tx.commit().unwrap();
        assert_eq!(snapshots(&db), retained);
    }
}
