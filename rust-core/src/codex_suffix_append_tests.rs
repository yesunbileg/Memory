//! Synthetic two-capture tests of the existing Codex append transaction only.
use super::*;
use std::{
    cell::Cell,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    sync::atomic::{AtomicUsize, Ordering},
};

const SCHEMA: &str = include_str!("../tests/fixtures/import_writer_v3.sql");
const OLD: &str = "2026-01-02T03:04:05.000Z";
const NEW: &str = "2026-01-02T03:04:06.000Z";
const BACKDATED: &str = "2026-01-02T03:04:04.000Z";
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> (Self, Connection, String) {
        let root = loop {
            let p = env::temp_dir().join(format!("memory-codex-suffix-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            match fs::DirBuilder::new().mode(0o700).create(&p) {
                Ok(()) => break p.canonicalize().unwrap(),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("fixture directory: {e}"),
            }
        };
        let f = Self(root);
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(f.donor()).unwrap();
        writeln!(file, "{}", json!({"timestamp":OLD,"type":"session_meta","payload":{"id":"synthetic-suffix","timestamp":OLD,"cwd":"/synthetic"}})).unwrap();
        writeln!(file, "{}", event("first", "user", "first visible message", OLD)).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut db = Connection::open(f.db()).unwrap();
        fs::set_permissions(f.db(), fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        configure(&db);
        // Seed first capture solely as a prerequisite to exercising append.
        let (mut source, packet) = f.capture(None);
        let fingerprint = packet.fingerprint.clone();
        collect_first(&mut db, &mut source, packet, |_| Ok(()), || {}).unwrap();
        assert_eq!(counts(&db), (1, 1, 1, 6));
        (f, db, fingerprint)
    }
    fn db(&self) -> PathBuf { self.0.join("archive.sqlite") }
    fn donor(&self) -> PathBuf { self.0.join("rollout-synthetic.jsonl") }
    fn append(&self, id: &str, clock: &str) {
        let mut f = fs::OpenOptions::new().append(true).open(self.donor()).unwrap();
        writeln!(f, "{}", event(id, "assistant", "new visible suffix", clock)).unwrap();
        f.sync_all().unwrap();
    }
    fn capture(&self, old: Option<&str>) -> (ClosedSource, Packet) {
        let mut source = ClosedSource::open(self.donor()).unwrap();
        let ((fingerprint, content_sha256), raw) = snapshot_rollout(&mut source).unwrap();
        let normalized = super::super::codex_rollout_decode::decode(&raw).unwrap();
        let packet = Packet { fingerprint, content_sha256, fresh_only: old.is_none(), replay_only: false,
            append_from: old.map(str::to_owned), configured_local: None, scoped_local: false,
            normalized: Some(normalized), wait_after_writes: false, wait_after_commit: false };
        (source, packet)
    }
    fn reopen(&self) -> Connection {
        let db = Connection::open_with_flags(self.db(), OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW).unwrap();
        configure(&db);
        db
    }
}
impl Drop for Fixture {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}
fn configure(db: &Connection) {
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;").unwrap();
}
fn event(id: &str, role: &str, body: &str, clock: &str) -> Value {
    json!({"timestamp":clock,"type":"response_item","payload":{"type":"message","id":id,"role":role,"content":[{"type":if role=="user" {"input_text"} else {"output_text"},"text":body}]}})
}
fn counts(db: &Connection) -> (i64, i64, i64, i64) {
    db.query_row("SELECT (SELECT count(*) FROM conversations), (SELECT count(*) FROM messages), (SELECT revision FROM conversations), (SELECT count(*) FROM checkpoints)", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap()
}
fn snapshot(db: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
    ["SELECT * FROM conversations ORDER BY id", "SELECT * FROM messages ORDER BY sequence", "SELECT * FROM checkpoints ORDER BY key", "SELECT * FROM settings ORDER BY key", "SELECT * FROM segments ORDER BY id"].into_iter().map(|sql| {
        let mut s = db.prepare(sql).unwrap();
        let n = s.column_count();
        let rows = s.query_map([], |r| (0..n).map(|i| r.get(i)).collect::<rusqlite::Result<Vec<rusqlite::types::Value>>>()).unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
    }).collect()
}
fn commit_append(f: &Fixture, db: &mut Connection, old: &str) -> Result<Value> {
    let (mut src, packet) = f.capture(Some(old));
    collect_first(db, &mut src, packet, |_| Ok(()), || {})
}

#[test]
fn monotonic_suffix_and_lost_ack_reopen() {
    let (f, mut db, old) = Fixture::new();
    let old_rows = snapshot(&db);
    f.append("second", NEW);
    let (mut src, packet) = f.capture(Some(&old));
    let new_fingerprint = packet.fingerprint.clone();
    // Commit but discard the reply: caller must never retry through another writer.
    drop(collect_first(&mut db, &mut src, packet, |_| Ok(()), || {}).unwrap());
    drop(db);
    let mut db = f.reopen();
    assert_eq!(counts(&db), (1, 2, 2, 8));
    let after = snapshot(&db);
    assert_eq!(after[1][0], old_rows[1][0]);
    let key = format!("codex:local:{}", f.donor().to_str().unwrap());
    let stored: String = db.query_row("SELECT value FROM checkpoints WHERE key=?1", [&key], |r| r.get(0)).unwrap();
    assert_eq!(stored, new_fingerprint);
    let versions: Vec<String> = {
        let mut q = db.prepare("SELECT value FROM checkpoints WHERE key GLOB 'message-version:*' ORDER BY key").unwrap();
        let rows = q.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
    };
    assert_eq!(versions, vec![NEW.to_owned(), NEW.to_owned()]);
    // Stale append receipt is refused, not replayed by this lane.
    assert_eq!(commit_append(&f, &mut db, &old), Err(NO));
    assert_eq!(snapshot(&db), after);
    assert_eq!(db.query_row("PRAGMA integrity_check", [], |r| r.get::<_,String>(0)).unwrap(), "ok");
}

#[test]
fn equal_clock_suffix_allowed_but_backdated_suffix_refused() {
    let (f, mut db, old) = Fixture::new();
    f.append("second", BACKDATED);
    let before = snapshot(&db);
    assert_eq!(commit_append(&f, &mut db, &old), Err(NO));
    assert_eq!(snapshot(&db), before);
    let (f, mut db, old) = Fixture::new();
    f.append("second", OLD);
    assert_eq!(commit_append(&f, &mut db, &old).unwrap()["unchanged"], false);
    assert_eq!(counts(&db), (1, 2, 2, 8));
}

#[test]
fn old_version_or_content_mutation_refuses_whole_append() {
    for sql in ["UPDATE checkpoints SET value='wrong' WHERE key GLOB 'message-version:*'", "UPDATE messages SET text='edited'", "UPDATE conversations SET revision=9223372036854775807"] {
        let (f, mut db, old) = Fixture::new();
        db.execute(sql, []).unwrap();
        f.append("second", NEW);
        let before = snapshot(&db);
        assert_eq!(commit_append(&f, &mut db, &old), Err(NO));
        assert_eq!(snapshot(&db), before);
    }
}

#[test]
fn late_source_mutation_after_writes_or_final_archive_guard_rolls_back() {
    for mutate_in_guard in [false, true] {
        let (f, mut db, old) = Fixture::new();
        f.append("second", NEW);
        let before = snapshot(&db);
        let (mut source, packet) = f.capture(Some(&old));
        let calls = Cell::new(0);
        let result = collect_first(&mut db, &mut source, packet, |_| {
            calls.set(calls.get()+1);
            if mutate_in_guard && calls.get()==2 { f.append("late", NEW); }
            Ok(())
        }, || { if !mutate_in_guard { f.append("late", NEW); } });
        assert_eq!(result, Err(NO));
        assert_eq!(calls.get(), if mutate_in_guard {2} else {1});
        drop(db);
        assert_eq!(snapshot(&f.reopen()), before);
    }
}

#[test]
fn scoped_suffix_does_not_overwrite_dangling_receipts() {
    // Test the existing inner append component under its IMMEDIATE SQL owner;
    // full scoped archive admission remains the outer worker's responsibility.
    for prefix in ["codex-message-rank:", "message-version:"] {
        let (f, mut db, old) = Fixture::new();
        f.append("second", NEW);
        let (_, packet) = f.capture(Some(&old));
        let records = packet.normalized.as_deref().unwrap();
        let c = reviewed(records).unwrap();
        let key = format!("{prefix}{}", c.messages[1].id);
        db.execute("INSERT INTO checkpoints VALUES (?1,'orphan')", [&key]).unwrap();
        let before = snapshot(&db);
        let file_key = format!("codex:local:{}", f.donor().to_str().unwrap());
        let metadata_key = format!("codex-source-conversations:{file_key}");
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert_eq!(append_exact(&tx, &file_key, &metadata_key, &old, &packet.fingerprint, records, true), Err(NO));
        tx.rollback().unwrap();
        assert_eq!(snapshot(&db), before);
    }
}
