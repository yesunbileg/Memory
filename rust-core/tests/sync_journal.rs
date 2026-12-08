use memory_rust_catalog::sync_journal::{Attempt, Failure, Report, run};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

fn title(revision: i64) -> String {
    let hash = format!("{:x}", Sha256::digest(b"fixture"));
    format!("SEG-001-r{revision}-{}.md", &hash[..16])
}

fn fixture() -> (std::path::PathBuf, Connection) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let file = std::env::temp_dir().join(format!(
        "memory-sync-journal-{}-{}.sqlite",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    assert!(!file.exists());
    let db = open(&file);
    db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         INSERT INTO segments(id,revision,state,content_hash,created_at)
         VALUES('SEG-001',1,'sealed','local-hash','2026-12-05T00:00:00Z');",
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(1,'SEG-001',1,?1)",
        [title(1)],
    )
    .unwrap();
    db.execute(
        "INSERT INTO outbound_revisions VALUES('SEG-001',1,3,?1,?2)",
        params![format!("{:x}", Sha256::digest(b"fixture")), b"fixture"],
    )
    .unwrap();
    (file, db)
}

fn open(file: &std::path::Path) -> Connection {
    let db = Connection::open(file).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .unwrap();
    db
}

fn state(db: &Connection) -> (String, Option<String>, Option<String>) {
    db.query_row(
        "SELECT stage,prior_source_ids,new_source_id FROM sync_jobs WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

fn attempt() -> Attempt<'static> {
    Attempt {
        job_id: 1,
        now: 10.0,
        masking_policy: 3,
        approved_bytes: b"fixture",
        prior_sources: &["existing"],
    }
}

#[test]
fn fake_outcomes_are_durable_and_never_replay_after_reopen() {
    for (fake, expected) in [
        (Ok("created"), Report::Registered),
        (Err(Failure::Timeout), Report::Held(Failure::Timeout)),
        (Err(Failure::Disconnect), Report::Held(Failure::Disconnect)),
        (Err(Failure::AckLost), Report::Held(Failure::AckLost)),
        (Ok("existing"), Report::Held(Failure::InvalidRegistration)),
    ] {
        let (file, mut db) = fixture();
        let mut sends = 0;
        let report = run(&mut db, attempt(), |title, bytes| {
            sends += 1;
            assert_eq!(
                (title, bytes),
                (self::title(1).as_str(), b"fixture".as_slice())
            );
            let mut observed = open(&file);
            assert_eq!(
                state(&observed),
                ("uploading".into(), Some("[\"existing\"]".into()), None)
            );
            assert_eq!(
                run(&mut observed, attempt(), |_, _| panic!("competing send")).unwrap(),
                Report::NotEligible
            );
            fake.map(str::to_owned)
        })
        .unwrap();
        assert_eq!(report, expected);
        drop(db);
        let mut db = open(&file);
        assert_eq!(
            run(&mut db, attempt(), |_, _| panic!("duplicated send")).unwrap(),
            Report::NotEligible
        );
        assert_eq!(sends, 1);
        let registration: i64 = db
            .query_row("SELECT count(*) FROM registered_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(registration, i64::from(expected == Report::Registered));
        if expected == Report::Registered {
            assert_eq!(state(&db).2.as_deref(), Some("created"));
        } else {
            assert_eq!(state(&db).0, "uncertain");
        }
        drop(db);
        std::fs::remove_file(file).unwrap();
    }
}

#[test]
fn interrupted_upload_and_newer_sibling_remain_held() {
    const CHILD: &str = "MEMORY_SYNC_JOURNAL_CRASH_FIXTURE";
    if let Some(file) = std::env::var_os(CHILD) {
        let mut db = open(std::path::Path::new(&file));
        let _ = run(&mut db, attempt(), |_, _| std::process::exit(71));
        panic!("transfer was not invoked");
    }

    let (file, db) = fixture();
    drop(db);
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "interrupted_upload_and_newer_sibling_remain_held",
        ])
        .env(CHILD, &file)
        .status()
        .unwrap();
    assert_eq!(child.code(), Some(71));
    let mut db = open(&file);
    assert_eq!(state(&db).0, "uploading");
    db.execute_batch(
        "UPDATE segments SET revision=2;
         INSERT INTO outbound_revisions SELECT segment_id,2,masking_policy,sha256,snapshot FROM outbound_revisions WHERE revision=1;
         INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(2,'SEG-001',2,'new.md');",
    ).unwrap();
    db.execute("UPDATE sync_jobs SET title=?1 WHERE id=2", [title(2)])
        .unwrap();
    assert_eq!(
        run(
            &mut db,
            Attempt {
                job_id: 2,
                ..attempt()
            },
            |_, _| panic!("leapfrogged uncertain send")
        )
        .unwrap(),
        Report::NotEligible
    );
    drop(db);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn invalid_snapshot_and_preexisting_attempt_do_not_claim() {
    let (file, mut db) = fixture();
    assert_eq!(
        run(
            &mut db,
            Attempt {
                approved_bytes: b"changed",
                ..attempt()
            },
            |_, _| panic!("unapproved bytes")
        )
        .unwrap(),
        Report::NotEligible
    );
    db.execute("UPDATE sync_jobs SET prior_source_ids='[]' WHERE id=1", [])
        .unwrap();
    assert_eq!(
        run(&mut db, attempt(), |_, _| panic!("preexisting attempt")).unwrap(),
        Report::NotEligible
    );
    assert_eq!(state(&db), ("pending".into(), Some("[]".into()), None));
    drop(db);
    std::fs::remove_file(file).unwrap();
}

fn add_local_only_membership(db: &Connection) {
    db.execute_batch(
        "INSERT INTO conversations (id,external_id,platform,account,models)
         VALUES ('private','dot:fixture','chatgpt','account','[]');
         INSERT INTO messages (id,conversation_id,native_id,sequence,role,kind,text,content_hash)
         VALUES ('message','private','one',1,'user','text','fixture','hash');
         INSERT INTO segment_messages VALUES ('SEG-001','message',0);",
    )
    .unwrap();
}

#[test]
fn local_only_membership_never_crosses_the_claim_boundary() {
    let (file, mut db) = fixture();
    add_local_only_membership(&db);
    assert_eq!(
        run(&mut db, attempt(), |_, _| panic!(
            "local-only content reached transfer"
        ))
        .unwrap(),
        Report::NotEligible
    );
    assert_eq!(state(&db), ("pending".into(), None, None));
    drop(db);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn earlier_uncertain_attempt_holds_a_new_segment_in_the_same_lineage() {
    let (file, mut db) = fixture();
    db.execute_batch(
        "INSERT INTO segments(id, revision, state, content_hash, created_at)
         VALUES ('SEG-002',1,'retired','middle','fixture'), ('SEG-003',1,'retired','parent','fixture');
         INSERT INTO segment_parents VALUES ('SEG-001','SEG-002'), ('SEG-002','SEG-003');
         INSERT INTO sync_jobs(id,segment_id,revision,title,stage,prior_source_ids)
         VALUES (2,'SEG-003',1,'history.md','uncertain','[]');",
    )
    .unwrap();
    assert_eq!(
        run(&mut db, attempt(), |_, _| panic!(
            "descendant bypassed uncertain attempt"
        ))
        .unwrap(),
        Report::NotEligible
    );
    assert_eq!(state(&db), ("pending".into(), None, None));
    drop(db);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn cold_archive_plan_is_outside_the_detached_claim_scope() {
    let (file, mut db) = fixture();
    db.execute(
        "INSERT INTO settings VALUES ('cold_archive_plan',?1)",
        [r#"{"parents":[],"children":["SEG-001"]}"#],
    )
    .unwrap();
    assert_eq!(
        run(&mut db, attempt(), |_, _| panic!(
            "cold-archive transition reached transfer"
        ))
        .unwrap(),
        Report::NotEligible
    );
    assert_eq!(state(&db), ("pending".into(), None, None));
    drop(db);
    std::fs::remove_file(file).unwrap();
}

mod reconciliation {
    use super::*;
    use memory_rust_catalog::{
        sync_batch::Inventory,
        sync_journal::{Candidate, Error, Evidence, Reconciled, reconcile},
    };

    fn candidate<'a>(id: &'a str, title: &'a str, content: Option<&'a [u8]>) -> Candidate<'a> {
        Candidate { id, title, content }
    }

    fn evidence<'a>(candidates: &'a [Candidate<'a>]) -> Evidence<'a> {
        Evidence {
            job_id: 1,
            masking_policy: 3,
            approved_bytes: b"fixture",
            inventory: Inventory::Complete,
            candidates,
        }
    }

    fn actions(db: &Connection) -> (i64, i64, i64) {
        db.query_row(
            "SELECT (SELECT count(*) FROM checkpoints WHERE key LIKE 'source-adoption:%'),
                    (SELECT count(*) FROM source_map),
                    (SELECT count(*) FROM source_receipts)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    }

    #[test]
    fn unique_exact_new_source_after_ack_loss_is_adopted_without_publication() {
        let (file, mut db) = fixture();
        let sent = run(&mut db, attempt(), |_, _| Err(Failure::AckLost)).unwrap();
        assert_eq!(sent, Report::Held(Failure::AckLost));
        drop(db);
        let mut db = open(&file);
        let expected_title = title(1);
        let inventory = [
            candidate("existing", &expected_title, Some(b"fixture")),
            candidate("different-bytes", &expected_title, Some(b"fixture\n")),
            candidate("other-title", "unrelated", None),
            candidate("new", &expected_title, Some(b"fixture")),
        ];
        assert_eq!(
            reconcile(&mut db, evidence(&inventory)).unwrap(),
            Reconciled::Adopted
        );
        drop(db);
        let mut db = open(&file);
        assert_eq!(
            state(&db),
            (
                "processing".into(),
                Some("[\"existing\"]".into()),
                Some("new".into())
            )
        );
        let phase: String = db
            .query_row("SELECT failure_phase FROM sync_jobs WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(phase, "finalize_uncertain");
        assert_eq!(actions(&db), (1, 0, 0));
        let witness: String = db
            .query_row(
                "SELECT value FROM checkpoints WHERE key='source-adoption:new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(witness, "discovered");
        assert_eq!(
            reconcile(&mut db, evidence(&inventory)).unwrap(),
            Reconciled::NotEligible
        );
        assert_eq!(
            run(&mut db, attempt(), |_, _| panic!(
                "duplicate send after adoption"
            ))
            .unwrap(),
            Report::NotEligible
        );
        drop(db);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn absent_ambiguous_inaccessible_or_inconsistent_candidates_are_non_mutating() {
        let (file, mut db) = fixture();
        run(&mut db, attempt(), |_, _| Err(Failure::Timeout)).unwrap();
        let held_state = state(&db);
        let expected_title = title(1);
        for candidates in [
            vec![],
            vec![candidate("existing", &expected_title, Some(b"fixture"))],
            vec![
                candidate("new", &expected_title, Some(b"fixture")),
                candidate("another", &expected_title, Some(b"fixture")),
            ],
            vec![
                candidate("new", &expected_title, Some(b"fixture")),
                candidate("unknown", &expected_title, None),
            ],
            vec![
                candidate("new", &expected_title, Some(b"fixture")),
                candidate("new", "other-title", None),
            ],
        ] {
            assert_eq!(
                reconcile(&mut db, evidence(&candidates)).unwrap(),
                Reconciled::Held
            );
            assert_eq!(state(&db), held_state);
            assert_eq!(actions(&db), (0, 0, 0));
        }
        let candidates = [candidate("new", &expected_title, Some(b"fixture"))];
        assert_eq!(
            reconcile(
                &mut db,
                Evidence {
                    inventory: Inventory::Partial,
                    ..evidence(&candidates)
                }
            )
            .unwrap(),
            Reconciled::Held
        );
        assert_eq!(
            reconcile(
                &mut db,
                Evidence {
                    approved_bytes: b"different",
                    ..evidence(&candidates)
                }
            )
            .unwrap(),
            Reconciled::NotEligible
        );
        db.execute("INSERT INTO registered_sources VALUES('new')", [])
            .unwrap();
        assert_eq!(
            reconcile(&mut db, evidence(&candidates)).unwrap(),
            Reconciled::Held
        );
        assert_eq!(state(&db), held_state);
        assert_eq!(actions(&db), (0, 0, 0));
        drop(db);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn local_only_membership_cannot_acquire_an_adoption_witness() {
        let (file, mut db) = fixture();
        run(&mut db, attempt(), |_, _| Err(Failure::AckLost)).unwrap();
        add_local_only_membership(&db);
        let held_state = state(&db);
        let expected_title = title(1);
        let candidates = [candidate("new", &expected_title, Some(b"fixture"))];
        assert_eq!(
            reconcile(&mut db, evidence(&candidates)).unwrap(),
            Reconciled::NotEligible
        );
        assert_eq!(state(&db), held_state);
        assert_eq!(actions(&db), (0, 0, 0));
        drop(db);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn adoption_commit_failure_rolls_back_both_witness_and_stage() {
        let (file, mut db) = fixture();
        run(&mut db, attempt(), |_, _| Err(Failure::Disconnect)).unwrap();
        let expected_title = title(1);
        let candidates = [candidate("new", &expected_title, Some(b"fixture"))];
        db.commit_hook(Some(|| true));
        let held_state = state(&db);
        assert_eq!(
            reconcile(&mut db, evidence(&candidates)),
            Err(Error::OutcomeUnconfirmed)
        );
        drop(db);
        let mut db = open(&file);
        assert_eq!(state(&db), held_state);
        assert_eq!(actions(&db), (0, 0, 0));
        assert_eq!(
            run(&mut db, attempt(), |_, _| panic!(
                "restarted uncertain upload"
            ))
            .unwrap(),
            Report::NotEligible
        );
        assert_eq!(
            reconcile(&mut db, evidence(&candidates)).unwrap(),
            Reconciled::Adopted
        );
        assert_eq!(actions(&db), (1, 0, 0));
        drop(db);
        std::fs::remove_file(file).unwrap();
    }
}
