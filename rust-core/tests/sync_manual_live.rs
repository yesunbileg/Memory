use memory_rust_catalog::sync_decision::read_manual_local;

#[test]
fn live_manual_requires_an_existing_read_only_transaction() {
    use rusqlite::Connection;
    let mut database = Connection::open_in_memory().unwrap();
    let transaction = database.transaction().unwrap();
    assert_eq!(
        read_manual_local(&transaction, 3).unwrap_err(),
        "readonly_owner_required"
    );
}

use memory_rust_catalog::sync_decision::{
    Access, Action, Binding, LocalStatus, Need, Reason, Recovery, Schedule,
};
use rusqlite::{Connection, OpenFlags, Transaction};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

const ORACLE: &str = include_str!("fixtures/sync_manual_live.json");
static NEXT: AtomicU32 = AtomicU32::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new(schema: &Value, inserts: &Value) -> (Self, Connection) {
        let directory = loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("memory-manual-sync-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create fixture: {error}"),
            }
        };
        let fixture = Fixture(directory);
        let db = Connection::open(fixture.0.join("archive.sqlite")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA user_version=3; BEGIN; PRAGMA defer_foreign_keys=ON;",
        )
        .unwrap();
        for q in schema
            .as_array()
            .unwrap()
            .iter()
            .chain(inserts.as_array().unwrap())
        {
            db.execute_batch(q.as_str().unwrap()).unwrap();
        }
        db.execute_batch("COMMIT;").unwrap();
        (fixture, db)
    }

    fn reader(&self, trusted_schema: bool) -> Connection {
        let db = Connection::open_with_flags(
            self.0.join("archive.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.pragma_update(None, "trusted_schema", trusted_schema)
            .unwrap();
        db
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pin(tx: &Transaction<'_>) {
    tx.query_row("SELECT count(*) FROM main.messages", [], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap();
}

#[test]
fn ordinary_manual_live_reader_matches_python_projection_in_synthetic_v3_archives() {
    let fixtures: Value = serde_json::from_str(ORACLE).unwrap();
    for case in fixtures["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let (fixture, _writer) = Fixture::new(&fixtures["schema"], &case["inserts"]);
        let mut reader = fixture.reader(false);
        let tx = reader.transaction().unwrap();
        pin(&tx);
        if case["python_only"] == true {
            assert_eq!(
                read_manual_local(&tx, 3).unwrap_err(),
                "manual_sync_requires_python",
                "{name}"
            );
            continue;
        }
        let state = read_manual_local(&tx, 3).unwrap_or_else(|e| panic!("{name}: {e}"));
        let actual = json!({
            "local_status": match state.local.status { LocalStatus::Pending => "pending", LocalStatus::UpToDate => "up_to_date", LocalStatus::NoSources => "no_sources", LocalStatus::Unknown => "unknown" },
            "unassigned_messages": state.local.unassigned_messages,
            "pending_conversations": state.local.pending_conversations,
            "pending_jobs": state.local.pending_jobs,
            "eligible_sources": state.local.eligible_sources,
            "import_failures": state.local.import_failures,
            "recovery": match state.local.recovery { Recovery::None=>"none", Recovery::MissingOnly=>"missing_only", Recovery::InFlight=>"in_flight", Recovery::Unknown=>"unknown" },
            "binding": match state.binding { Binding::Bound=>"bound", Binding::Unbound=>"unbound", Binding::Unknown=>"unknown" },
            "manual_due": match state.schedule { Schedule::At(time)=>json!(time), Schedule::None=>Value::Null, Schedule::Unknown=>json!("unknown") },
        });
        let mut expected = case["expected"].clone();
        if let Some(time) = expected["manual_due"].as_f64() {
            expected["manual_due"] = json!(time);
        }
        assert_eq!(actual, expected, "{name}");
        let decision = state.advise(1000.).unwrap();
        if name == "missing" {
            assert_eq!(
                (decision.action, decision.reason, decision.local_need),
                (Action::Reconcile, Reason::MissingHold, Need::Reconcile)
            );
        } else if name == "unbound" {
            assert_eq!(
                (decision.action, decision.reason),
                (Action::Blocked, Reason::MissingBinding)
            );
        } else {
            assert_eq!(decision.action, Action::Unknown, "{name}");
            assert!(matches!(
                decision.reason,
                Reason::NotebookAccess(Access::Unknown) | Reason::LocalStateUnverified
            ));
        }
    }
}

#[test]
fn manual_live_read_stays_pinned_while_a_local_writer_completes_the_job() {
    let fixtures: Value = serde_json::from_str(ORACLE).unwrap();
    let case = fixtures["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "uncertain")
        .unwrap();
    let (fixture, writer) = Fixture::new(&fixtures["schema"], &case["inserts"]);
    let mut reader = fixture.reader(false);
    let tx = reader.transaction().unwrap();
    assert_eq!(
        read_manual_local(&tx, 3).unwrap_err(),
        "snapshot_not_pinned"
    );
    pin(&tx);
    assert_eq!(
        read_manual_local(&tx, 3).unwrap().local.recovery,
        Recovery::InFlight
    );
    writer
        .execute("UPDATE sync_jobs SET stage='done'", [])
        .unwrap();
    assert_eq!(
        read_manual_local(&tx, 3).unwrap().local.recovery,
        Recovery::InFlight
    );
    drop(tx);
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(
        read_manual_local(&tx, 3).unwrap().local.recovery,
        Recovery::None
    );
    let mut unsafe_reader = fixture.reader(true);
    let tx = unsafe_reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(
        read_manual_local(&tx, 3).unwrap_err(),
        "unsafe_owner_settings"
    );
}
