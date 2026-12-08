//! Fake-only lifecycle parity against tests/test_sync.py:
//! test_replace_waits_for_ready_and_unchanged_sync_is_noop,
//! test_ambiguous_upload_reconciles_after_restart_without_duplicate,
//! test_offline_retry_and_cleanup_persist, test_resumed_cleanup_preserves_predecessor_until_replacement_verified.
use memory_rust_catalog::privacy::snapshot_sha256;
use memory_rust_catalog::sync_engine::{
    BoundProgress, DeleteOutcome, GoogleAuthScope, NotebookLmAdapter, NotebookLmTransport,
    RemoteMarkdown, SyncEngine, SyncPayload, UploadOutcome,
};
use rusqlite::{Connection, params};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

const FIRST: &str = "Synthetic first 🧪é\r\npassword = \"synthetic-fixture\"\r\nSID=fixture\nEND ж";
const SECOND: &str = "Synthetic second revision.\r\npassword = f\"{fixture}\"";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "phase5-bound-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        let fixture = Self(path);
        let db = fixture.open();
        db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
        INSERT INTO settings VALUES('notebook_id','\"synthetic-notebook\"');
        INSERT INTO settings VALUES('archive_instance_id','\"synthetic-archive\"');
        INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES('SEG-001','sealed',1,'2026-01-01','local-first');").unwrap();
        enqueue(&db, 1, FIRST);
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
fn enqueue(db: &Connection, revision: i64, content: &str) {
    db.execute(
        "UPDATE segments SET revision=?1,content_hash='local-updated' WHERE id='SEG-001'",
        [revision],
    )
    .unwrap();
    let hash = snapshot_sha256(content);
    db.execute(
        "INSERT INTO outbound_revisions VALUES('SEG-001',?1,4,?2,?3)",
        params![revision, hash, content.as_bytes()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(?1,'SEG-001',?1,?2)",
        params![revision, format!("SEG-001-r{revision}-{}.md", &hash[..16])],
    )
    .unwrap();
}
fn stage(db: &Connection, id: i64) -> String {
    db.query_row("SELECT stage FROM sync_jobs WHERE id=?1", [id], |r| {
        r.get(0)
    })
    .unwrap()
}
fn mapped(db: &Connection) -> Option<String> {
    use rusqlite::OptionalExtension;
    db.query_row(
        "SELECT source_id FROM source_map WHERE segment_id='SEG-001'",
        [],
        |r| r.get(0),
    )
    .optional()
    .unwrap()
}
fn due(db: &Connection) {
    db.execute("UPDATE sync_jobs SET next_attempt=0", [])
        .unwrap();
}
fn scope() -> GoogleAuthScope {
    GoogleAuthScope {
        account_subject: "synthetic-subject".into(),
        notebook_id: "synthetic-notebook".into(),
    }
}
#[derive(Default)]
struct Fake {
    sources: BTreeMap<String, RemoteMarkdown>,
    sends: usize,
    deletes: usize,
    lose_ack: bool,
    lose_delete_ack: bool,
    fail_delete: bool,
    inventory_partial: bool,
    wrong_scope: bool,
}
impl NotebookLmTransport for Fake {
    fn verified_scope(&mut self) -> Option<GoogleAuthScope> {
        let mut observed = scope();
        if self.wrong_scope {
            observed.account_subject = "other-subject".into();
        }
        Some(observed)
    }
    fn upload_once(
        &mut self,
        expected: &GoogleAuthScope,
        title: &str,
        payload: &SyncPayload,
    ) -> UploadOutcome {
        assert_eq!(expected, &scope());
        assert_eq!(payload.content_sha256, snapshot_sha256(&payload.content));
        self.sends += 1;
        let id = format!("source-{}", self.sends);
        self.sources.insert(
            id.clone(),
            RemoteMarkdown {
                id: id.clone(),
                title: title.into(),
                content: Some(payload.content.clone()),
                ready: false,
                markdown: true,
            },
        );
        if self.lose_ack {
            self.lose_ack = false;
            UploadOutcome::Uncertain {
                reason: "lost ACK".into(),
            }
        } else {
            UploadOutcome::Confirmed { remote_id: id }
        }
    }
    fn complete_inventory(&mut self, expected: &GoogleAuthScope) -> Option<Vec<RemoteMarkdown>> {
        assert_eq!(expected, &scope());
        (!self.inventory_partial).then(|| self.sources.values().cloned().collect())
    }
    fn delete_once(&mut self, expected: &GoogleAuthScope, id: &str) -> DeleteOutcome {
        assert_eq!(expected, &scope());
        self.deletes += 1;
        if self.fail_delete {
            return DeleteOutcome::DefinitiveFailure;
        }
        assert!(self.sources.remove(id).is_some());
        if self.lose_delete_ack {
            self.lose_delete_ack = false;
            DeleteOutcome::Uncertain
        } else {
            DeleteOutcome::Confirmed
        }
    }
}
type Engine = SyncEngine<NotebookLmAdapter<Fake>>;
fn engine(fake: Fake) -> Engine {
    SyncEngine::new(NotebookLmAdapter::new(scope(), fake).unwrap())
}
fn step(engine: &mut Engine, db: &mut Connection, id: i64, now: f64) -> BoundProgress {
    engine.advance_bound(db, id, now).unwrap()
}
fn ready(engine: &mut Engine, id: &str) {
    engine
        .provider_mut()
        .transport_mut()
        .sources
        .get_mut(id)
        .unwrap()
        .ready = true;
}
#[test]
fn lost_ack_reconciles_after_restart_and_publishes_only_ready_exact_content() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake {
        lose_ack: true,
        ..Fake::default()
    });
    assert_eq!(step(&mut worker, &mut db, 1, 10.), BoundProgress::Held);
    assert_eq!(stage(&db, 1), "uncertain");
    assert_eq!(mapped(&db), None);
    let fake = worker.into_provider().into_transport();
    drop(db);
    let mut db = fixture.open();
    let mut worker = engine(fake);
    due(&db);
    worker.provider_mut().transport_mut().inventory_partial = true;
    assert_eq!(step(&mut worker, &mut db, 1, 20.), BoundProgress::Held);
    assert_eq!(stage(&db, 1), "uncertain");
    worker.provider_mut().transport_mut().inventory_partial = false;
    due(&db);
    assert_eq!(step(&mut worker, &mut db, 1, 30.), BoundProgress::Adopted);
    assert_eq!(stage(&db, 1), "processing");
    assert_eq!(step(&mut worker, &mut db, 1, 31.), BoundProgress::Held);
    assert_eq!(mapped(&db), None);
    assert_eq!(step(&mut worker, &mut db, 1, 32.), BoundProgress::Deferred);
    ready(&mut worker, "source-1");
    due(&db);
    assert_eq!(step(&mut worker, &mut db, 1, 70.), BoundProgress::Linked);
    assert_eq!(stage(&db, 1), "cleanup");
    assert_eq!(mapped(&db).as_deref(), Some("source-1"));
    assert_eq!(step(&mut worker, &mut db, 1, 71.), BoundProgress::Done);
    assert_eq!(stage(&db, 1), "done");
    assert_eq!(
        step(&mut worker, &mut db, 1, 72.),
        BoundProgress::NotEligible
    );
    assert_eq!(worker.provider().transport().sends, 1);
    assert_eq!(worker.provider().transport().deletes, 0);
}
#[test]
fn replacement_readiness_and_cleanup_restart_keep_owned_predecessor_until_verified() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake::default());
    assert_eq!(
        step(&mut worker, &mut db, 1, 10.),
        BoundProgress::Registered
    );
    ready(&mut worker, "source-1");
    assert_eq!(step(&mut worker, &mut db, 1, 11.), BoundProgress::Linked);
    assert_eq!(step(&mut worker, &mut db, 1, 12.), BoundProgress::Done);
    enqueue(&db, 2, SECOND);
    assert_eq!(
        step(&mut worker, &mut db, 2, 20.),
        BoundProgress::Registered
    );
    assert_eq!(step(&mut worker, &mut db, 2, 21.), BoundProgress::Held);
    assert_eq!(mapped(&db).as_deref(), Some("source-1"));
    assert_eq!(worker.provider().transport().deletes, 0);
    ready(&mut worker, "source-2");
    due(&db);
    assert_eq!(step(&mut worker, &mut db, 2, 50.), BoundProgress::Linked);
    assert_eq!(mapped(&db).as_deref(), Some("source-2"));
    worker.provider_mut().transport_mut().fail_delete = true;
    assert_eq!(step(&mut worker, &mut db, 2, 51.), BoundProgress::Held);
    assert_eq!(stage(&db, 2), "cleanup");
    assert!(
        worker
            .provider()
            .transport()
            .sources
            .contains_key("source-1")
    );
    let fake = worker.into_provider().into_transport();
    drop(db);
    let mut db = fixture.open();
    let mut worker = engine(fake);
    worker.provider_mut().transport_mut().fail_delete = false;
    worker
        .provider_mut()
        .transport_mut()
        .sources
        .get_mut("source-2")
        .unwrap()
        .ready = false;
    due(&db);
    assert_eq!(step(&mut worker, &mut db, 2, 80.), BoundProgress::Held);
    assert_eq!(worker.provider().transport().deletes, 1);
    ready(&mut worker, "source-2");
    worker.provider_mut().transport_mut().lose_delete_ack = true;
    due(&db);
    assert_eq!(step(&mut worker, &mut db, 2, 100.), BoundProgress::Held);
    assert_eq!(stage(&db, 2), "cleanup");
    assert!(
        !worker
            .provider()
            .transport()
            .sources
            .contains_key("source-1")
    );
    due(&db);
    assert_eq!(step(&mut worker, &mut db, 2, 140.), BoundProgress::Done);
    assert_eq!(worker.provider().transport().sends, 2);
    assert_eq!(worker.provider().transport().deletes, 2);
    assert_eq!(mapped(&db).as_deref(), Some("source-2"));
    // The Python oracle retains both receipts and registered IDs as history.
    assert_eq!(
        db.query_row("SELECT count(*) FROM source_receipts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM registered_sources", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
}
#[test]
fn scope_mismatch_partial_inventory_and_wrong_content_never_advance() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake {
        wrong_scope: true,
        ..Fake::default()
    });
    assert_eq!(step(&mut worker, &mut db, 1, 10.), BoundProgress::Held);
    assert_eq!(stage(&db, 1), "pending");
    assert_eq!(worker.provider().transport().sends, 0);
    worker.provider_mut().transport_mut().wrong_scope = false;
    due(&db);
    assert_eq!(
        step(&mut worker, &mut db, 1, 20.),
        BoundProgress::Registered
    );
    ready(&mut worker, "source-1");
    worker
        .provider_mut()
        .transport_mut()
        .sources
        .get_mut("source-1")
        .unwrap()
        .content = Some("different content".into());
    assert_eq!(step(&mut worker, &mut db, 1, 21.), BoundProgress::Held);
    assert_eq!(mapped(&db), None);
    assert_eq!(worker.provider().transport().deletes, 0);
    assert_eq!(worker.provider().transport().sends, 1);
}

#[test]
fn mutated_snapshot_after_claim_cannot_be_adopted_even_with_exact_remote_match() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake {
        lose_ack: true,
        ..Fake::default()
    });
    assert_eq!(step(&mut worker, &mut db, 1, 10.), BoundProgress::Held);
    let hash = snapshot_sha256(SECOND);
    let title = format!("SEG-001-r1-{}.md", &hash[..16]);
    db.execute(
        "UPDATE outbound_revisions SET sha256=?1,snapshot=?2 WHERE revision=1",
        params![hash, SECOND.as_bytes()],
    )
    .unwrap();
    db.execute("UPDATE sync_jobs SET title=?1 WHERE id=1", [&title])
        .unwrap();
    let row = worker
        .provider_mut()
        .transport_mut()
        .sources
        .get_mut("source-1")
        .unwrap();
    row.title = title;
    row.content = Some(SECOND.into());
    row.ready = true;
    due(&db);
    assert_eq!(
        step(&mut worker, &mut db, 1, 100.),
        BoundProgress::NotEligible
    );
    assert_eq!(stage(&db, 1), "uncertain");
    assert_eq!(mapped(&db), None);
    assert_eq!(worker.provider().transport().sends, 1);
}

#[test]
fn missing_mapping_with_prior_publication_cannot_create_a_new_source() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake::default());
    assert_eq!(
        step(&mut worker, &mut db, 1, 10.),
        BoundProgress::Registered
    );
    ready(&mut worker, "source-1");
    assert_eq!(step(&mut worker, &mut db, 1, 11.), BoundProgress::Linked);
    assert_eq!(step(&mut worker, &mut db, 1, 12.), BoundProgress::Done);
    db.execute("DELETE FROM source_map WHERE segment_id='SEG-001'", [])
        .unwrap();
    enqueue(&db, 2, SECOND);
    assert_eq!(
        step(&mut worker, &mut db, 2, 20.),
        BoundProgress::NotEligible
    );
    assert_eq!(stage(&db, 2), "pending");
    assert_eq!(worker.provider().transport().sends, 1);
}

#[test]
fn detached_recovery_cannot_bypass_authenticated_claim() {
    use memory_rust_catalog::{
        sync_batch::Inventory,
        sync_journal::{Candidate, Evidence, Reconciled, reconcile},
    };
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake {
        lose_ack: true,
        ..Fake::default()
    });
    assert_eq!(step(&mut worker, &mut db, 1, 10.), BoundProgress::Held);
    let title = format!("SEG-001-r1-{}.md", &snapshot_sha256(FIRST)[..16]);
    let candidates = [Candidate {
        id: "source-1",
        title: &title,
        content: Some(FIRST.as_bytes()),
    }];
    assert_eq!(
        reconcile(
            &mut db,
            Evidence {
                job_id: 1,
                masking_policy: 4,
                approved_bytes: FIRST.as_bytes(),
                inventory: Inventory::Complete,
                candidates: &candidates
            }
        )
        .unwrap(),
        Reconciled::NotEligible
    );
    assert_eq!(stage(&db, 1), "uncertain");
    assert_eq!(mapped(&db), None);
}

#[test]
fn registration_identity_cannot_be_swapped_after_ack() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake::default());
    assert_eq!(
        step(&mut worker, &mut db, 1, 10.),
        BoundProgress::Registered
    );
    ready(&mut worker, "source-1");
    let mut foreign = worker.provider().transport().sources["source-1"].clone();
    foreign.id = "foreign".into();
    worker
        .provider_mut()
        .transport_mut()
        .sources
        .insert(foreign.id.clone(), foreign);
    db.execute("INSERT INTO registered_sources VALUES('foreign')", [])
        .unwrap();
    db.execute(
        "UPDATE sync_jobs SET new_source_id='foreign' WHERE id=1",
        [],
    )
    .unwrap();
    assert_eq!(
        step(&mut worker, &mut db, 1, 11.),
        BoundProgress::NotEligible
    );
    assert_eq!(mapped(&db), None);
    assert_eq!(worker.provider().transport().deletes, 0);
}

#[test]
fn historical_registration_swap_cannot_authorize_replacement_cleanup() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake::default());
    assert_eq!(
        step(&mut worker, &mut db, 1, 10.),
        BoundProgress::Registered
    );
    ready(&mut worker, "source-1");
    assert_eq!(step(&mut worker, &mut db, 1, 11.), BoundProgress::Linked);
    assert_eq!(step(&mut worker, &mut db, 1, 12.), BoundProgress::Done);
    let mut foreign = worker.provider().transport().sources["source-1"].clone();
    foreign.id = "foreign".into();
    worker
        .provider_mut()
        .transport_mut()
        .sources
        .insert(foreign.id.clone(), foreign);
    db.execute("INSERT INTO registered_sources VALUES('foreign')", [])
        .unwrap();
    db.execute(
        "UPDATE sync_jobs SET new_source_id='foreign' WHERE id=1",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE source_map SET source_id='foreign' WHERE revision=1",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE source_receipts SET source_id='foreign' WHERE revision=1",
        [],
    )
    .unwrap();
    enqueue(&db, 2, SECOND);
    assert_eq!(
        step(&mut worker, &mut db, 2, 20.),
        BoundProgress::NotEligible
    );
    assert_eq!(worker.provider().transport().sends, 1);
    assert_eq!(worker.provider().transport().deletes, 0);
}

#[test]
fn raw_bound_dispatch_bypasses_detector_budget_and_preserves_exact_bytes() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let raw = format!(
        "{}\r\npassword = f\"{{fixture}}\"\n🧪é",
        "x".repeat(memory_rust_catalog::detector::MAX_INPUT_BYTES + 1)
    );
    let hash = snapshot_sha256(&raw);
    db.execute(
        "UPDATE outbound_revisions SET snapshot=?1,sha256=?2 WHERE revision=1",
        params![raw.as_bytes(), hash],
    )
    .unwrap();
    db.execute(
        "UPDATE sync_jobs SET title=?1 WHERE id=1",
        [format!("SEG-001-r1-{}.md", &hash[..16])],
    )
    .unwrap();
    let mut worker = engine(Fake::default());
    assert_eq!(
        step(&mut worker, &mut db, 1, 10.),
        BoundProgress::Registered
    );
    assert_eq!(worker.provider().transport().sends, 1);
    assert_eq!(
        worker.provider().transport().sources["source-1"]
            .content
            .as_deref(),
        Some(raw.as_str())
    );
    ready(&mut worker, "source-1");
    assert_eq!(step(&mut worker, &mut db, 1, 11.), BoundProgress::Linked);
    let receipt: (i64, String) = db
        .query_row(
            "SELECT masking_policy,sha256 FROM source_receipts WHERE source_id='source-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(receipt, (4, hash));
}

#[test]
fn manual_policy4_coverage_never_counts_policy3_receipts() {
    use memory_rust_catalog::sync_decision::read_manual_local;
    use rusqlite::OpenFlags;
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake::default());
    assert_eq!(
        step(&mut worker, &mut db, 1, 10.),
        BoundProgress::Registered
    );
    ready(&mut worker, "source-1");
    assert_eq!(step(&mut worker, &mut db, 1, 11.), BoundProgress::Linked);
    assert_eq!(step(&mut worker, &mut db, 1, 12.), BoundProgress::Done);
    let eligible = |policy| {
        let mut reader = Connection::open_with_flags(
            fixture.0.join("archive.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader.pragma_update(None, "trusted_schema", false).unwrap();
        let tx = reader.transaction().unwrap();
        tx.query_row("SELECT count(*) FROM main.messages", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
        read_manual_local(&tx, policy)
            .unwrap()
            .local
            .eligible_sources
    };
    assert_eq!(eligible(4), Some(1));
    assert_eq!(eligible(3), Some(0));
    db.execute("UPDATE source_receipts SET masking_policy=3", [])
        .unwrap();
    db.execute("UPDATE outbound_revisions SET masking_policy=3", [])
        .unwrap();
    assert_eq!(eligible(3), Some(1));
    assert_eq!(eligible(4), Some(0));
}
