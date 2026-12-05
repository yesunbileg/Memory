use memory_rust_catalog::mask_migration::plan_v4_preview;
use rusqlite::Connection;
use serde_json::{Value, json};

const SEED: &str = include_str!("fixtures/mask_migration_seed.sql");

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
