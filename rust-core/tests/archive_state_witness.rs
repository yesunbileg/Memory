//! Replay the original Python witness fingerprint against disposable archive copies.

use memory_rust_catalog::archive_state_witness::digest_pinned_archive;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const EXAMPLE: &str = include_str!("fixtures/archive_state_witness.sql");
const ORACLE: &str = include_str!("fixtures/archive_state_witness_oracle.txt");
const AFTER_NUL: &str =
    r#"UPDATE "odd "" table" SET name='Монгол'||char(0)||'different' WHERE rowid=-2"#;
const CHANGED_TYPE: &str = r#"UPDATE "odd "" table" SET value=CAST(value AS TEXT) WHERE rowid=-2"#;
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> (Self, Connection) {
        let directory = loop {
            let path = std::env::temp_dir().join(format!(
                "memory-state-witness-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("failed to create synthetic fixture: {e}"),
            }
        };
        let fixture = Self(directory);
        let writer = Connection::open(fixture.path()).unwrap();
        writer.execute_batch(SCHEMA).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        writer.execute_batch(EXAMPLE).unwrap();
        (fixture, writer)
    }

    fn path(&self) -> PathBuf {
        self.0.join("fixture.sqlite")
    }

    fn reader(&self, options: &str) -> Connection {
        let reader =
            Connection::open_with_flags(self.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader.execute_batch(options).unwrap();
        reader
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const SAFE: &str = "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;";

fn pin(tx: &Transaction) {
    tx.query_row("SELECT count(*) FROM main.sqlite_schema", [], |_| Ok(()))
        .unwrap();
}

fn render(result: Result<[u8; 32], &'static str>) -> String {
    match result {
        Ok(digest) => digest.iter().map(|byte| format!("{byte:02x}")).collect(),
        Err(code) => code.to_string(),
    }
}

fn expected(case: &str) -> &str {
    ORACLE
        .lines()
        .find_map(|line| {
            let (name, result) = line.split_once(' ').unwrap();
            (name == case).then_some(result)
        })
        .expect("capture all cases with the original Python witness")
}

#[test]
fn canonical_witness_replays_python_values_and_unsupported_schema_refusals() {
    for (case, mutation) in [
        ("original", ""),
        ("after_nul", AFTER_NUL),
        ("changed_type", CHANGED_TYPE),
        (
            "without_rowid",
            "CREATE TABLE unqualified(id TEXT PRIMARY KEY) WITHOUT ROWID",
        ),
        (
            "view",
            r#"CREATE VIEW unqualified AS SELECT name FROM "odd "" table""#,
        ),
        (
            "hidden_column",
            "CREATE TABLE unqualified(x INT, y INT GENERATED ALWAYS AS (x+1))",
        ),
        ("rowid_shadow", r#"CREATE TABLE unqualified("_RoWiD_" INT)"#),
        (
            "invalid_text",
            r#"UPDATE "odd "" table" SET name=CAST(x'ff' AS TEXT) WHERE rowid=-2"#,
        ),
    ] {
        let (fixture, writer) = Fixture::new();
        writer.execute_batch(mutation).unwrap();
        let mut reader = fixture.reader(SAFE);
        let tx = reader.transaction().unwrap();
        pin(&tx);
        assert_eq!(render(digest_pinned_archive(&tx)), expected(case), "{case}");
    }
}

#[test]
fn writer_rows_are_not_visible_until_the_next_read_snapshot_after_commit() {
    let (fixture, mut writer) = Fixture::new();
    let mut reader = fixture.reader(SAFE);
    let pending = writer
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    pending.execute_batch(AFTER_NUL).unwrap();
    let pinned = reader.transaction().unwrap();
    pin(&pinned);
    assert_eq!(render(digest_pinned_archive(&pinned)), expected("original"));
    pending.commit().unwrap();
    assert_eq!(render(digest_pinned_archive(&pinned)), expected("original"));
    pinned.rollback().unwrap();

    let fresh = reader.transaction().unwrap();
    pin(&fresh);
    assert_eq!(render(digest_pinned_archive(&fresh)), expected("after_nul"));
}

#[test]
fn refuses_unpinned_read_write_and_unsafe_schema_owners() {
    let (fixture, mut writer) = Fixture::new();
    writer.execute_batch(SAFE).unwrap();
    let writable = writer.transaction().unwrap();
    pin(&writable);
    assert_eq!(
        digest_pinned_archive(&writable),
        Err("readonly_owner_required")
    );

    let mut reader = fixture.reader(SAFE);
    let unpinned = reader.transaction().unwrap();
    assert_eq!(digest_pinned_archive(&unpinned), Err("snapshot_not_pinned"));

    let mut reader = fixture.reader("PRAGMA query_only=ON; PRAGMA trusted_schema=ON;");
    let unsafe_schema = reader.transaction().unwrap();
    pin(&unsafe_schema);
    assert_eq!(
        digest_pinned_archive(&unsafe_schema),
        Err("unsafe_owner_settings")
    );

    let mut reader = fixture.reader("PRAGMA query_only=OFF; PRAGMA trusted_schema=OFF;");
    let not_query_only = reader.transaction().unwrap();
    pin(&not_query_only);
    assert_eq!(
        digest_pinned_archive(&not_query_only),
        Err("unsafe_owner_settings")
    );
}
