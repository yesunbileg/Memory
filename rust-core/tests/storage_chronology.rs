use memory_rust_catalog::storage::chronological_first_page;
use rusqlite::{Connection, OpenFlags, Transaction};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    path: PathBuf,
    writer: Connection,
}

impl Fixture {
    fn new() -> Self {
        let dir = loop {
            let path = std::env::temp_dir().join(format!(
                "memory-storage-chronology-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create synthetic fixture: {error}"),
            }
        };
        let path = dir.join("chronological.sqlite");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA user_version=3;
             CREATE TABLE conversations(id TEXT PRIMARY KEY, created_at TEXT, updated_at TEXT,
                 revision INTEGER NOT NULL);
             CREATE TABLE messages(id TEXT PRIMARY KEY, conversation_id TEXT, text TEXT);
             CREATE INDEX chron_messages ON messages(conversation_id);
             CREATE TABLE segments(state TEXT);
             CREATE TABLE segment_messages(id TEXT);
             CREATE TABLE segment_metadata(id TEXT);
             CREATE TABLE segment_parents(id TEXT);
             CREATE TABLE source_map(id TEXT);
             CREATE TABLE sync_jobs(stage TEXT);
             CREATE TABLE checkpoints(key TEXT);
             CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE outbound_revisions(id TEXT);
             CREATE TABLE source_receipts(id TEXT);
             CREATE TABLE legacy_job_snapshots(id TEXT);
             CREATE TABLE registered_sources(id TEXT);
             INSERT INTO settings VALUES ('receipt_key', json_quote(lower(hex(zeroblob(32)))));",
            )
            .unwrap();
        Self { path, writer }
    }

    fn reader(&self) -> Connection {
        let db = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        db.pragma_update(None, "trusted_schema", "OFF").unwrap();
        db
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path.parent().unwrap());
    }
}

fn pin(tx: &Transaction<'_>) {
    let _: i64 = tx
        .query_row("SELECT count(*) FROM main.conversations", [], |row| {
            row.get(0)
        })
        .unwrap();
}

#[test]
fn chronology_is_updated_or_created_with_offsets_microseconds_and_binary_ties() {
    let fixture = Fixture::new();
    fixture
        .writer
        .execute_batch(
            "INSERT INTO conversations VALUES
            ('CX-4444444444444444','2026-11-10T07:00:00.000003Z',NULL,4),
            ('CX-2222222222222222','2026-11-11T00:00:00Z','2026-11-10T15:00:00.000002+08:00',2),
            ('CG-1111111111111111','2026-11-10T07:00:00.000002Z','1970-01-01T00:00:00Z',1),
            ('CX-3333333333333333',NULL,NULL,3),
            ('CX-0000000000000000','1969-12-31T23:59:59.750000Z',NULL,1);
         INSERT INTO messages VALUES ('first','CG-1111111111111111','not metadata'),
            ('second','CG-1111111111111111','never return message text');",
        )
        .unwrap();
    let mut db = fixture.reader();
    let tx = db.transaction().unwrap();
    pin(&tx);
    let page = chronological_first_page(&tx, 3).unwrap();
    let ids: Vec<_> = page.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "CX-4444444444444444",
            "CG-1111111111111111",
            "CX-2222222222222222"
        ]
    );
    assert!(page.has_more);
    assert_eq!(page.items[1].message_count, 2);
    assert_eq!(page.items[1].revision, 1);
    assert!(page.items[0].epoch_seconds > page.items[1].epoch_seconds);
    assert_eq!(page.items[1].epoch_seconds, page.items[2].epoch_seconds);
    let all = chronological_first_page(&tx, 5).unwrap();
    assert!(!all.has_more);
    assert_eq!(all.items[3].epoch_seconds, 0.0);
    assert_eq!(all.items[4].epoch_seconds, -0.25);
}

#[test]
fn rejects_unpinned_transactions_out_of_range_limits_and_naive_timestamps() {
    let fixture = Fixture::new();
    let mut db = fixture.reader();
    let tx = db.transaction().unwrap();
    assert_eq!(
        chronological_first_page(&tx, 10),
        Err("snapshot_not_pinned")
    );
    pin(&tx);
    assert_eq!(chronological_first_page(&tx, 0), Err("invalid_limit"));
    assert_eq!(chronological_first_page(&tx, 101), Err("invalid_limit"));
    assert_eq!(chronological_first_page(&tx, 10).unwrap().items.len(), 0);
    tx.commit().unwrap();
    fixture.writer.execute(
        "INSERT INTO conversations VALUES ('CX-ABCDEFABCDEFABCD', '2026-01-01T03:42:00', NULL, 1)",
        [],
    ).unwrap();
    let tx = db.transaction().unwrap();
    pin(&tx);
    assert_eq!(
        chronological_first_page(&tx, 1),
        Err("unsupported_timestamp")
    );
}

#[test]
fn concurrent_commits_do_not_shift_pinned_page() {
    let fixture = Fixture::new();
    fixture.writer.execute(
        "INSERT INTO conversations VALUES ('CX-ABCDEFABCDEFABCD', '2026-01-01T00:00:00Z', NULL, 1)",
        [],
    ).unwrap();
    let mut db = fixture.reader();
    let tx = db.transaction().unwrap();
    pin(&tx);
    let old = chronological_first_page(&tx, 1).unwrap();
    fixture.writer.execute(
        "INSERT INTO conversations VALUES ('CX-FFFEEEAAADDDCCCB', '2026-01-10T00:00:00Z', NULL, 1)",
        [],
    ).unwrap();
    assert_eq!(chronological_first_page(&tx, 1).unwrap(), old);
    tx.commit().unwrap();
    let tx = db.transaction().unwrap();
    pin(&tx);
    let fresh = chronological_first_page(&tx, 1).unwrap();
    assert!(fresh.has_more);
    assert_eq!(fresh.items[0].id, "CX-FFFEEEAAADDDCCCB");
}

#[test]
fn distant_dates_round_once_like_python_datetime_timestamp() {
    let fixture = Fixture::new();
    fixture
        .writer
        .execute(
            "INSERT INTO conversations VALUES
         ('CX-3333333333333333','9999-12-30T00:00:00.000016Z',NULL,1)",
            [],
        )
        .unwrap();
    let mut db = fixture.reader();
    let tx = db.transaction().unwrap();
    pin(&tx);
    let page = chronological_first_page(&tx, 1).unwrap();
    // CPython datetime(..., microsecond=16, tzinfo=timezone.utc).timestamp().
    assert_eq!(page.items[0].epoch_seconds, 253_402_128_000.000_03_f64);
}
