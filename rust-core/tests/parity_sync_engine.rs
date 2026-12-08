//! Parity boundary from tests/test_sync.py::test_ambiguous_upload_reconciles_after_restart_without_duplicate.
use memory_rust_catalog::{
    privacy::snapshot_sha256,
    sync_batch::Inventory,
    sync_engine::{DurableError, SyncEngine, SyncPayload, SyncProvider, UploadOutcome},
    sync_journal::{Attempt, Candidate, Evidence, Failure, Reconciled, Report},
};
use rusqlite::{Connection, params};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
const CONTENT: &str = "Synthetic 🧪é\r\npassword = \"synthetic-fixture\"\r\nSID=fixture\nEND ж";
struct Fixture(PathBuf);
impl Fixture {
    fn new(content: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "parity-sync-engine-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let fixture = Self(dir);
        let db = fixture.open();
        db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            INSERT INTO segments(id,revision,state,content_hash,created_at)
            VALUES('SEG-001',1,'sealed','local-hash','2026-01-01');",
        )
        .unwrap();
        let hash = snapshot_sha256(content);
        db.execute(
            "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(1,'SEG-001',1,?1)",
            [format!("SEG-001-r1-{}.md", &hash[..16])],
        )
        .unwrap();
        db.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-001',1,4,?1,?2)",
            params![hash, content.as_bytes()],
        )
        .unwrap();
        fixture
    }
    fn open(&self) -> Connection {
        let db = Connection::open(self.0.join("archive.sqlite")).unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .unwrap();
        db
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn stage(db: &Connection) -> (String, Option<String>) {
    db.query_row(
        "SELECT stage,new_source_id FROM sync_jobs WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}
fn attempt(content: &str) -> Attempt<'_> {
    Attempt {
        job_id: 1,
        now: 10.,
        masking_policy: 4,
        approved_bytes: content.as_bytes(),
        prior_sources: &["old-source"],
    }
}
struct Fake<'a> {
    fixture: &'a Fixture,
    sends: usize,
    outcome: UploadOutcome,
}
impl SyncProvider for Fake<'_> {
    fn upload_segment(&mut self, payload: &SyncPayload) -> UploadOutcome {
        self.sends += 1;
        assert_eq!(stage(&self.fixture.open()), ("uploading".into(), None));
        assert_eq!(payload.segment_id, "SEG-001");
        assert_eq!(payload.content, CONTENT);
        assert_eq!(payload.content_sha256, snapshot_sha256(CONTENT));
        self.outcome.clone()
    }
}
#[test]
fn lost_ack_restart_and_exact_recovery_never_resend() {
    let fixture = Fixture::new(CONTENT);
    let mut db = fixture.open();
    let mut engine = SyncEngine::new(Fake {
        fixture: &fixture,
        sends: 0,
        outcome: UploadOutcome::Uncertain {
            reason: "synthetic ACK lost".into(),
        },
    });
    assert_eq!(
        engine.execute_durable(&mut db, attempt(CONTENT)),
        Ok(Report::Held(Failure::AckLost))
    );
    assert_eq!(stage(&db), ("uncertain".into(), None));
    drop(db);
    assert_eq!(engine.provider().sends, 1);
    let mut db = fixture.open();
    let mut restarted = SyncEngine::new(Fake {
        fixture: &fixture,
        sends: 0,
        outcome: UploadOutcome::Confirmed {
            remote_id: "duplicate".into(),
        },
    });
    assert_eq!(
        restarted.execute_durable(&mut db, attempt(CONTENT)),
        Ok(Report::NotEligible)
    );
    let title: String = db
        .query_row("SELECT title FROM sync_jobs WHERE id=1", [], |r| r.get(0))
        .unwrap();
    let candidates = [Candidate {
        id: "new-source",
        title: &title,
        content: Some(CONTENT.as_bytes()),
    }];
    let evidence = |inventory| Evidence {
        job_id: 1,
        masking_policy: 4,
        approved_bytes: CONTENT.as_bytes(),
        inventory,
        candidates: &candidates,
    };
    assert_eq!(
        restarted.reconcile_durable(&mut db, evidence(Inventory::Partial)),
        Ok(Reconciled::Held)
    );
    assert_eq!(stage(&db), ("uncertain".into(), None));
    assert_eq!(
        restarted.reconcile_durable(&mut db, evidence(Inventory::Complete)),
        Ok(Reconciled::Adopted)
    );
    assert_eq!(stage(&db), ("processing".into(), Some("new-source".into())));
    assert_eq!(
        restarted.execute_durable(&mut db, attempt(CONTENT)),
        Ok(Report::NotEligible)
    );
    assert_eq!(restarted.provider().sends, 0);
}
#[test]
fn confirmed_is_registered_not_published_and_wrong_bytes_never_send() {
    let fixture = Fixture::new(CONTENT);
    let mut db = fixture.open();
    let mut engine = SyncEngine::new(Fake {
        fixture: &fixture,
        sends: 0,
        outcome: UploadOutcome::Confirmed {
            remote_id: "new-source".into(),
        },
    });
    assert_eq!(
        engine.execute_durable(&mut db, attempt("Different clean text.")),
        Ok(Report::NotEligible)
    );
    assert_eq!(
        engine.execute_durable(&mut db, attempt(CONTENT)),
        Ok(Report::Registered)
    );
    assert_eq!(stage(&db), ("registered".into(), Some("new-source".into())));
    assert_eq!(
        db.query_row("SELECT count(*) FROM source_map", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(engine.provider().sends, 1);
}
#[test]
fn historical_policy3_is_not_relabelled_or_sent() {
    let fixture = Fixture::new(CONTENT);
    let mut db = fixture.open();
    db.execute("UPDATE outbound_revisions SET masking_policy=3", [])
        .unwrap();
    let mut engine = SyncEngine::new(Fake {
        fixture: &fixture,
        sends: 0,
        outcome: UploadOutcome::Confirmed {
            remote_id: "new-source".into(),
        },
    });
    assert_eq!(
        engine.execute_durable(
            &mut db,
            Attempt {
                masking_policy: 3,
                ..attempt(CONTENT)
            }
        ),
        Err(DurableError::UnsupportedPolicy)
    );
    assert_eq!(
        engine.execute_durable(&mut db, attempt(CONTENT)),
        Ok(Report::NotEligible)
    );
    assert_eq!(stage(&db), ("pending".into(), None));
    assert_eq!(engine.provider().sends, 0);
    assert_eq!(
        db.query_row("SELECT masking_policy FROM outbound_revisions", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        3
    );
}

#[test]
fn definitive_failure_without_durable_no_send_proof_is_held() {
    let fixture = Fixture::new(CONTENT);
    let mut db = fixture.open();
    let mut engine = SyncEngine::new(Fake {
        fixture: &fixture,
        sends: 0,
        outcome: UploadOutcome::DefinitiveFailure {
            reason: "claimed not sent".into(),
        },
    });
    assert_eq!(
        engine.execute_durable(&mut db, attempt(CONTENT)),
        Ok(Report::Held(Failure::AckLost))
    );
    assert_eq!(
        engine.execute_durable(&mut db, attempt(CONTENT)),
        Ok(Report::NotEligible)
    );
    assert_eq!(engine.provider().sends, 1);
}

use memory_rust_catalog::sync_engine::{GoogleAuthScope, NotebookLmAdapter, NotebookLmTransport};

struct FakeSession {
    scope: Option<GoogleAuthScope>,
    writes: usize,
}
impl NotebookLmTransport for FakeSession {
    fn verified_scope(&mut self) -> Option<GoogleAuthScope> {
        self.scope.clone()
    }
    fn upload_once(
        &mut self,
        scope: &GoogleAuthScope,
        title: &str,
        payload: &SyncPayload,
    ) -> UploadOutcome {
        assert_eq!(self.scope.as_ref(), Some(scope));
        assert_eq!(
            title,
            format!("SEG-001-r1-{}.md", &snapshot_sha256(CONTENT)[..16])
        );
        assert_eq!(payload.content, CONTENT);
        self.writes += 1;
        UploadOutcome::Uncertain {
            reason: "synthetic lost ACK".into(),
        }
    }
}

#[test]
fn notebook_adapter_requires_same_authenticated_scope_and_never_replays() {
    let expected = GoogleAuthScope {
        account_subject: "synthetic-account".into(),
        notebook_id: "synthetic-notebook".into(),
    };
    for observed in [
        None,
        Some(GoogleAuthScope {
            account_subject: "different-account".into(),
            ..expected.clone()
        }),
        Some(expected.clone()),
    ] {
        let fixture = Fixture::new(CONTENT);
        let mut db = fixture.open();
        let writes = usize::from(observed.as_ref() == Some(&expected));
        let adapter = NotebookLmAdapter::new(
            expected.clone(),
            FakeSession {
                scope: observed,
                writes: 0,
            },
        )
        .unwrap();
        let mut engine = SyncEngine::new(adapter);
        assert_eq!(
            engine.execute_durable(&mut db, attempt(CONTENT)),
            Ok(Report::Held(Failure::AckLost))
        );
        assert_eq!(engine.provider().transport().writes, writes);
        assert_eq!(
            engine.execute_durable(&mut db, attempt(CONTENT)),
            Ok(Report::NotEligible)
        );
        assert_eq!(engine.provider().transport().writes, writes);
    }
}

#[test]
fn detached_raw_dispatch_and_adapter_digest_gate() {
    use memory_rust_catalog::sync_engine::{JobDisposition, prepare_outbound_payload};
    #[derive(Default)]
    struct Recording(Vec<SyncPayload>);
    impl SyncProvider for Recording {
        fn upload_segment(&mut self, payload: &SyncPayload) -> UploadOutcome {
            self.0.push(payload.clone());
            UploadOutcome::Confirmed {
                remote_id: "synthetic".into(),
            }
        }
    }
    let mut engine = SyncEngine::new(Recording::default());
    assert_eq!(
        engine.execute_job(1, "SEG-001", CONTENT),
        JobDisposition::Completed {
            job_id: 1,
            remote_id: "synthetic".into(),
            content_sha256: snapshot_sha256(CONTENT),
        }
    );
    assert_eq!(
        engine.provider().0[0].content.as_bytes(),
        CONTENT.as_bytes()
    );
    let expected = GoogleAuthScope {
        account_subject: "synthetic-account".into(),
        notebook_id: "synthetic-notebook".into(),
    };
    let mut adapter = NotebookLmAdapter::new(
        expected.clone(),
        FakeSession {
            scope: Some(expected),
            writes: 0,
        },
    )
    .unwrap();
    let mut payload = prepare_outbound_payload(1, "SEG-001", CONTENT);
    let title = format!("SEG-001-r1-{}.md", &payload.content_sha256[..16]);
    payload.content_sha256 = "0".repeat(64);
    assert!(matches!(
        adapter.upload_named_segment(&title, &payload),
        UploadOutcome::DefinitiveFailure { .. }
    ));
    assert_eq!(adapter.transport().writes, 0);
    payload.content_sha256 = snapshot_sha256(CONTENT);
    assert!(matches!(
        adapter.upload_named_segment(&title, &payload),
        UploadOutcome::Uncertain { .. }
    ));
    assert_eq!(adapter.transport().writes, 1);
}
