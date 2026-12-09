//! Queue parity against sync.py and tests/test_sync.py:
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
    crash_after_send: bool,
    mutate_during_inventory: Option<PathBuf>,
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
        if self.crash_after_send {
            panic!("synthetic crash after send");
        }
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
        if let Some(path) = self.mutate_during_inventory.take() {
            Connection::open(path)
                .unwrap()
                .execute(
                    "UPDATE segments SET revision=revision+1 WHERE id='SEG-001'",
                    [],
                )
                .unwrap();
        }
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
fn python_order(fixture: &Fixture) -> Vec<i64> {
    let script = r#"
import ast, pathlib, sqlite3, json, sys
queries = [n.value for n in ast.walk(ast.parse(pathlib.Path(sys.argv[1]).read_text()))
           if isinstance(n, ast.Constant) and isinstance(n.value, str)
           and 'SELECT id,segment_id FROM sync_jobs j WHERE stage NOT IN' in n.value
           and 'ORDER BY CASE WHEN stage IN' in n.value]
assert len(queries) == 1, queries
with sqlite3.connect(sys.argv[2]) as db:
    print(json.dumps([r[0] for r in db.execute(queries[0])]))
"#;
    let out = std::process::Command::new("python3")
        .args(["-I", "-B", "-c", script])
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../src/ai_memory/sync.py"))
        .arg(fixture.0.join("archive.sqlite"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn extra(db: &Connection, id: i64, segment: &str, revision: i64, stage: &str) {
    db.execute("INSERT OR IGNORE INTO segments(id,state,revision,created_at,content_hash) VALUES(?1,'sealed',?2,'2026-01-01','local')",params![segment,revision]).unwrap();
    let hash = snapshot_sha256(FIRST);
    db.execute(
        "INSERT INTO outbound_revisions VALUES(?1,?2,4,?3,?4)",
        params![segment, revision, hash, FIRST.as_bytes()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(?1,?2,?3,?4,?5)",
        params![
            id,
            segment,
            revision,
            format!("{segment}-r{revision}-{}.md", &hash[..16]),
            stage
        ],
    )
    .unwrap();
}

#[test]
fn queue_python_order_lost_ack_restart_and_missing_hold() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    db.execute("UPDATE sync_jobs SET id=10 WHERE id=1", [])
        .unwrap();
    let mut worker = engine(Fake {
        lose_ack: true,
        ..Fake::default()
    });
    assert_eq!(step(&mut worker, &mut db, 10, 10.), BoundProgress::Held);
    extra(&db, 2, "SEG-002", 1, "pending");
    extra(&db, 3, "SEG-003", 1, "missing");
    extra(&db, 4, "SEG-003", 2, "pending");
    assert_eq!(python_order(&fixture), vec![10, 2]);
    let transport = worker.into_provider().into_transport();
    drop(db);
    let mut db = fixture.open();
    let mut worker = engine(transport);
    let result = worker.advance_bound_queue(&mut db, None, 40.).unwrap();
    assert_eq!(
        result,
        vec![(10, BoundProgress::Adopted), (2, BoundProgress::Registered)]
    );
    assert_eq!(worker.provider().transport().sends, 2);
    assert_eq!(stage(&db, 4), "pending");
    assert_eq!(
        worker
            .advance_bound_queue(&mut db, Some(&["SEG-001"]), 41.)
            .unwrap(),
        vec![(10, BoundProgress::Held)]
    );
    assert_eq!(mapped(&db), None);
    ready(&mut worker, "source-1");
    assert_eq!(
        worker
            .advance_bound_queue(&mut db, Some(&["SEG-001"]), 110.)
            .unwrap(),
        vec![(10, BoundProgress::Linked)]
    );
    assert_eq!(
        worker
            .advance_bound_queue(&mut db, Some(&["SEG-001"]), 111.)
            .unwrap(),
        vec![(10, BoundProgress::Done)]
    );
    assert_eq!(mapped(&db).as_deref(), Some("source-1"));
    assert_eq!(worker.provider().transport().sends, 2);
}

#[test]
fn queue_crash_after_send_never_resends() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake {
        crash_after_send: true,
        ..Fake::default()
    });
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            worker.advance_bound_queue(&mut db, None, 10.)
        }))
        .is_err()
    );
    assert_eq!(stage(&db, 1), "uploading");
    let mut transport = worker.into_provider().into_transport();
    transport.crash_after_send = false;
    drop(db);
    let mut db = fixture.open();
    let mut worker = engine(transport);
    assert_eq!(
        worker.advance_bound_queue(&mut db, None, 11.).unwrap(),
        vec![(1, BoundProgress::Adopted)]
    );
    assert_eq!(worker.provider().transport().sends, 1);
}

#[test]
fn queue_stale_claim_stops_before_provider_write() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    extra(&db, 2, "SEG-002", 1, "pending");
    let mut worker = engine(Fake {
        mutate_during_inventory: Some(fixture.0.join("archive.sqlite")),
        ..Fake::default()
    });
    assert!(worker.advance_bound_queue(&mut db, None, 10.).is_err());
    assert_eq!(worker.provider().transport().sends, 0);
    assert_eq!(stage(&db, 1), "pending");
    assert_eq!(stage(&db, 2), "pending");
}

#[test]
fn queue_cleanup_waits_for_ready_and_lost_delete_ack_is_observe_only() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let mut worker = engine(Fake::default());
    assert_eq!(
        worker.advance_bound_queue(&mut db, None, 10.).unwrap(),
        vec![(1, BoundProgress::Registered)]
    );
    ready(&mut worker, "source-1");
    assert_eq!(
        worker.advance_bound_queue(&mut db, None, 11.).unwrap(),
        vec![(1, BoundProgress::Linked)]
    );
    assert_eq!(
        worker.advance_bound_queue(&mut db, None, 12.).unwrap(),
        vec![(1, BoundProgress::Done)]
    );
    enqueue(&db, 2, SECOND);
    assert_eq!(
        worker.advance_bound_queue(&mut db, None, 13.).unwrap(),
        vec![(2, BoundProgress::Registered)]
    );
    assert_eq!(
        worker.advance_bound_queue(&mut db, None, 14.).unwrap(),
        vec![(2, BoundProgress::Held)]
    );
    assert_eq!(mapped(&db).as_deref(), Some("source-1"));
    assert_eq!(worker.provider().transport().deletes, 0);
    ready(&mut worker, "source-2");
    assert_eq!(
        worker.advance_bound_queue(&mut db, None, 44.).unwrap(),
        vec![(2, BoundProgress::Linked)]
    );
    worker.provider_mut().transport_mut().lose_delete_ack = true;
    assert_eq!(
        worker.advance_bound_queue(&mut db, None, 45.).unwrap(),
        vec![(2, BoundProgress::Held)]
    );
    assert_eq!(worker.provider().transport().deletes, 1);
    let transport = worker.into_provider().into_transport();
    drop(db);
    let mut db = fixture.open();
    let mut worker = engine(transport);
    assert_eq!(
        worker.advance_bound_queue(&mut db, None, 105.).unwrap(),
        vec![(2, BoundProgress::Done)]
    );
    assert_eq!(worker.provider().transport().deletes, 1);
    assert_eq!(worker.provider().transport().sends, 2);
    assert_eq!(mapped(&db).as_deref(), Some("source-2"));
}
