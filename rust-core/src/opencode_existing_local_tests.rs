//! Synthetic source and archive fixtures. Run from a private checkout whose
//! ancestors satisfy the existing writer's ownership/mode checks (not /tmp).
use super::super::{apply as private_apply, apply_ordinary_existing, sqlite_witness, witness};
use super::*;
use rusqlite::{Connection, types::Value as SqlValue};
use std::{
    cell::Cell,
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

const BASE: &str = include_str!("../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../src/ai_memory/archive-schema-revisions.sql");
const T0: i64 = 1_790_000_000_000;
const T1: i64 = T0 + 1_000;
const T2: i64 = T0 + 2_000;
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
    source: PathBuf,
    sqlite: bool,
    session: String,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn private_dir(path: &Path) {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}
fn put(path: &Path, value: Value) {
    private_dir(path.parent().unwrap());
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}
impl Fixture {
    fn new(sqlite: bool) -> (Self, Connection) {
        Self::new_named(sqlite, "ses_synthetic")
    }
    fn new_named(sqlite: bool, session: &str) -> (Self, Connection) {
        let cwd = crate::import_writer::isolated_owner::test_fixture_parent(
            &std::env::current_dir().unwrap(),
        );
        let root = loop {
            let root = cwd.join(format!(
                ".opencode-existing-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match DirBuilder::new().mode(0o700).create(&root) {
                Ok(()) => break root,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("private fixture directory: {e}"),
            }
        };
        let source = if sqlite {
            root.join("donor/opencode.db")
        } else {
            root.join(format!("donor/storage/session/proj/{session}.json"))
        };
        let f = Self {
            root,
            source,
            sqlite,
            session: session.to_owned(),
        };
        private_dir(f.source.parent().unwrap());
        if sqlite {
            let donor = Connection::open(&f.source).unwrap();
            donor.execute_batch("CREATE TABLE project(id TEXT,worktree TEXT);
              CREATE TABLE session(id TEXT,project_id TEXT,parent_id TEXT,slug TEXT,directory TEXT,
                title TEXT,version TEXT,summary_additions INTEGER,summary_deletions INTEGER,
                summary_files INTEGER,time_created INTEGER,time_updated INTEGER);
              CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
              CREATE TABLE part(id TEXT,message_id TEXT,session_id TEXT,time_updated INTEGER,data TEXT);").unwrap();
            donor
                .execute(
                    "INSERT INTO session(id,title,directory,time_created,time_updated)
                VALUES (?1,'synthetic','/synthetic',?2,?3)",
                    params![session, T0, T1],
                )
                .unwrap();
            drop(donor);
            fs::set_permissions(&f.source, fs::Permissions::from_mode(0o600)).unwrap();
        } else {
            let storage = f
                .source
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap();
            private_dir(&storage.join("message"));
            private_dir(&storage.join("part"));
        }
        f.add(1, "first exact text", T1);
        let db = f.archive();
        let owner = Connection::open(&db).unwrap();
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
        owner.execute_batch(BASE).unwrap();
        owner.execute_batch(REVISIONS).unwrap();
        owner
            .execute_batch("PRAGMA user_version=3; PRAGMA journal_mode=WAL;")
            .unwrap();
        configure(&owner);
        (f, owner)
    }
    fn archive(&self) -> PathBuf {
        self.root.join("archive.sqlite")
    }
    fn reopen(&self) -> Connection {
        let owner = Connection::open(self.archive()).unwrap();
        configure(&owner);
        owner
    }
    fn add(&self, n: i64, text: &str, time: i64) {
        let id = format!("msg_{n:03}");
        let part = format!("prt_{n:03}");
        let role = if n == 1 { "user" } else { "assistant" };
        if self.sqlite {
            let db = Connection::open(&self.source).unwrap();
            db.execute("UPDATE session SET time_updated=?1", [time])
                .unwrap();
            db.execute(
                "INSERT INTO message VALUES (?1,?2,?3,NULL,?4)",
                params![id, self.session, time, json!({"role":role}).to_string()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO part VALUES (?1,?2,?3,NULL,?4)",
                params![
                    part,
                    id,
                    self.session,
                    json!({"type":"text","text":text}).to_string()
                ],
            )
            .unwrap();
            drop(db);
        } else {
            put(
                &self.source,
                json!({"id":self.session,"title":"synthetic",
                "directory":"/synthetic","projectID":"proj","time":{"created":T0,"updated":time}}),
            );
            let storage = self
                .source
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap();
            put(
                &storage.join(format!("message/{}/{id}.json", self.session)),
                json!({"id":id,"sessionID":self.session,"role":role,
                       "time":{"created":time,"updated":time}}),
            );
            put(
                &storage.join(format!("part/{id}/{part}.json")),
                json!({"id":part,"messageID":id,"sessionID":self.session,"type":"text","text":text}),
            );
        }
    }
    fn mutate_first(&self) {
        self.mutate_first_to("changed prefix");
    }
    fn mutate_first_to(&self, text: &str) {
        if self.sqlite {
            let db = Connection::open(&self.source).unwrap();
            db.execute(
                "UPDATE part SET data=?1 WHERE id='prt_001'",
                [json!({"type":"text","text":text}).to_string()],
            )
            .unwrap();
        } else {
            let storage = self
                .source
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap();
            put(
                &storage.join("part/msg_001/prt_001.json"),
                json!({"id":"prt_001","messageID":"msg_001","type":"text","text":text}),
            );
        }
    }
    fn request(&self, previous: Option<String>) -> Request {
        let expected = if self.sqlite {
            sqlite_witness(&self.source)
        } else {
            witness(&self.source)
        }
        .unwrap();
        let mut request = Request {
            version: 1,
            archive: self.archive(),
            device: 0,
            inode: 0,
            source: self.source.clone(),
            directory_id: None,
            directory_batch: false,
            fingerprint: expected.0.clone(),
            content_sha256: expected.1.clone(),
            replay_only: previous.as_ref() == Some(&expected.0),
            previous,
            archive_id: None,
            configured_local: None,
            sqlite_donor: self.sqlite,
            normalized: Vec::new(),
        };
        request.normalized = decode_bound(&request, &expected).unwrap();
        request
    }
    fn seed(&self, db: &mut Connection) -> Request {
        let req = self.request(None);
        assert_eq!(
            run(db, &req).unwrap()["result"]["imported_conversations"],
            1
        );
        req
    }
}
fn configure(db: &Connection) {
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .unwrap();
}
fn apply(
    owner: &mut Connection,
    request: &Request,
    guard: impl Fn() -> Result<()>,
    after_sql: impl FnOnce(),
) -> Result<Value> {
    let existing: bool = owner
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.conversations)
             OR EXISTS(SELECT 1 FROM main.messages)
             OR EXISTS(SELECT 1 FROM main.checkpoints)",
            [],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if existing {
        apply_ordinary_existing(owner, request, guard, after_sql)
    } else {
        private_apply(owner, request, guard, after_sql)
    }
}
fn run(db: &mut Connection, request: &Request) -> Result<Value> {
    apply(db, request, || Ok(()), || {})
}
fn rows(db: &Connection, sql: &str) -> Vec<Vec<SqlValue>> {
    let mut s = db.prepare(sql).unwrap();
    let n = s.column_count();
    let result = s
        .query_map([], |r| {
            (0..n)
                .map(|i| r.get(i))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    result
}
fn state(db: &Connection) -> Vec<Vec<Vec<SqlValue>>> {
    [
        "SELECT * FROM conversations ORDER BY id",
        "SELECT * FROM messages ORDER BY conversation_id,sequence",
        "SELECT * FROM checkpoints ORDER BY key",
        "SELECT * FROM settings ORDER BY key",
        "SELECT * FROM segments ORDER BY id",
        "SELECT * FROM sync_jobs ORDER BY id",
    ]
    .iter()
    .map(|sql| rows(db, sql))
    .collect()
}
fn count(db: &Connection) -> (i64, i64) {
    db.query_row(
        "SELECT (SELECT count(*) FROM messages),revision FROM conversations",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}
fn check_two_steps(sqlite: bool) {
    let (f, mut db) = Fixture::new(sqlite);
    let first = f.seed(&mut db);
    let before = state(&db);
    let mut replay = f.request(Some(first.fingerprint.clone()));
    if sqlite {
        replay.normalized.clear();
    }
    assert_eq!(run(&mut db, &replay).unwrap()["result"]["unchanged"], true);
    let bound = state(&db);
    assert_eq!(bound[2].len(), before[2].len() + 1);
    for i in [0, 1, 3, 4, 5] {
        assert_eq!(bound[i], before[i]);
    }
    for row in &before[2] {
        assert!(bound[2].contains(row));
    }
    assert_eq!(run(&mut db, &replay).unwrap()["result"]["unchanged"], true);
    assert_eq!(state(&db), bound);
    f.add(2, "second exact text", T2);
    let append = f.request(Some(first.fingerprint));
    assert_eq!(
        run(&mut db, &append).unwrap()["result"]["imported_conversations"],
        1
    );
    assert_eq!(count(&db), (2, 2));
    let after = state(&db);
    assert_eq!(after[1][0], before[1][0]); // exact prior row, ID, hash and order
    let old_id = &before[1][0][0];
    let SqlValue::Text(id) = old_id else {
        panic!("message ID type");
    };
    let key = format!("message-version:{id}");
    let get_version = |db: &Connection| {
        db.query_row("SELECT value FROM checkpoints WHERE key=?1", [&key], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
    };
    let expected = if sqlite { T2 } else { T1 };
    assert_eq!(
        get_version(&db),
        opencode_json_decode::iso(expected as u64).unwrap()
    );
    assert_eq!(after[2].len(), 4); // source + membership + two versions, no extras
    drop(db); // simulate successful commit with lost ACK, reopen fresh owner
    let mut db = f.reopen();
    assert_eq!(run(&mut db, &append).unwrap()["result"]["unchanged"], true);
    assert_eq!(state(&db), after);
    assert_eq!(count(&db), (2, 2));
}
#[test]
fn json_repeat_suffix_and_lost_ack() {
    check_two_steps(false);
}
#[test]
fn closed_sqlite_repeat_suffix_and_lost_ack() {
    check_two_steps(true);
}
#[test]
fn forged_normalization_and_mutated_prefix_refused_before_writes() {
    for sqlite in [false, true] {
        let (f, mut db) = Fixture::new(sqlite);
        let first = f.seed(&mut db);
        let before = state(&db);
        f.add(2, "second", T2);
        let mut req = f.request(Some(first.fingerprint.clone()));
        req.normalized[0]["messages"][1]["text"] = json!("forged donor text");
        let called = Cell::new(false);
        assert_eq!(
            apply(&mut db, &req, || Ok(()), || called.set(true)),
            Err(NO)
        );
        assert!(!called.get());
        assert_eq!(state(&db), before);
        f.mutate_first();
        let req = f.request(Some(first.fingerprint));
        assert_eq!(run(&mut db, &req), Err(NO));
        assert_eq!(state(&db), before);
    }
}
#[test]
fn late_donor_mutation_rolls_back_rows_versions_and_receipt() {
    for sqlite in [false, true] {
        let (f, mut db) = Fixture::new(sqlite);
        let first = f.seed(&mut db);
        let before = state(&db);
        f.add(2, "second", T2);
        let req = f.request(Some(first.fingerprint));
        let called = Cell::new(false);
        assert_eq!(
            apply(
                &mut db,
                &req,
                || Ok(()),
                || {
                    called.set(true);
                    f.mutate_first();
                }
            ),
            Err(NO)
        );
        assert!(called.get());
        assert_eq!(state(&db), before);
        drop(db);
        let db = f.reopen();
        assert_eq!(state(&db), before);
        assert_eq!(count(&db), (1, 1));
    }
}
#[test]
fn repeat_refuses_missing_version_and_unknown_receipt() {
    for sqlite in [false, true] {
        let (f, mut db) = Fixture::new(sqlite);
        let first = f.seed(&mut db);
        let req = f.request(Some(first.fingerprint));
        let version_row: (String, String) = db
            .query_row(
                "SELECT key,value FROM checkpoints WHERE key GLOB 'message-version:*'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        db.execute(
            "DELETE FROM checkpoints WHERE key GLOB 'message-version:*'",
            [],
        )
        .unwrap();
        let before = state(&db);
        assert_eq!(run(&mut db, &req), Err(NO));
        assert_eq!(state(&db), before);
        db.execute(
            "INSERT INTO checkpoints VALUES (?1,?2)",
            params![version_row.0, version_row.1],
        )
        .unwrap();
        db.execute(
            "INSERT INTO checkpoints VALUES ('unrelated-receipt','x')",
            [],
        )
        .unwrap();
        let before = state(&db);
        assert_eq!(run(&mut db, &req), Err(NO));
        assert_eq!(state(&db), before);
    }
}
#[test]
fn regressed_clock_and_stale_source_checkpoint_refused() {
    for sqlite in [false, true] {
        let (f, mut db) = Fixture::new(sqlite);
        let first = f.seed(&mut db);
        let before = state(&db);
        f.add(2, "second", T2);
        let stale = f.request(Some("0".repeat(64)));
        assert_eq!(run(&mut db, &stale), Err(NO));
        assert_eq!(state(&db), before);
        if sqlite {
            let donor = Connection::open(&f.source).unwrap();
            donor
                .execute("UPDATE session SET time_updated=?1", [T0])
                .unwrap();
        } else {
            put(
                &f.source,
                json!({"id":"ses_synthetic","title":"synthetic","directory":"/synthetic",
                "projectID":"proj","time":{"created":T0,"updated":T0}}),
            );
        }
        let req = f.request(Some(first.fingerprint));
        assert_eq!(run(&mut db, &req), Err(NO));
        assert_eq!(state(&db), before);
    }
}

#[test]
fn different_donor_path_and_dangling_suffix_receipt_refused() {
    for sqlite in [false, true] {
        let (f, mut db) = Fixture::new(sqlite);
        let first = f.seed(&mut db);
        let before = state(&db);
        let (other, _other_db) = Fixture::new(sqlite);
        other.add(2, "second", T2);
        let mut req = other.request(Some(first.fingerprint.clone()));
        req.archive = f.archive();
        assert_eq!(run(&mut db, &req), Err(NO));
        assert_eq!(state(&db), before);
        f.add(2, "second", T2);
        let req = f.request(Some(first.fingerprint));
        let records = prepare_packet(&req.normalized).unwrap();
        let dangling = format!("message-version:{}", records[0].messages[1].id);
        db.execute("INSERT INTO checkpoints VALUES (?1,'dangling')", [dangling])
            .unwrap();
        let before = state(&db);
        assert_eq!(run(&mut db, &req), Err(NO));
        assert_eq!(state(&db), before);
    }
}

// Multi-donor fixtures share a destination only. Their source graphs remain
// independent even when their native message IDs happen to be identical.
fn source_key_for(f: &Fixture) -> String {
    format!("opencode:local:{}", f.source.display())
}
fn member_key_for(f: &Fixture) -> String {
    format!("opencode-source-conversation:{}", source_key_for(f))
}
fn record_id(request: &Request) -> String {
    prepare_packet(&request.normalized).unwrap()[0].id.clone()
}
fn donor_rows(db: &Connection, f: &Fixture, id: &str) -> Vec<Vec<Vec<SqlValue>>> {
    fn query(db: &Connection, sql: &str, args: &[&str]) -> Vec<Vec<SqlValue>> {
        let mut s = db.prepare(sql).unwrap();
        let n = s.column_count();
        let out = s
            .query_map(rusqlite::params_from_iter(args.iter().copied()), |r| {
                (0..n)
                    .map(|i| r.get(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        out
    }
    let source = source_key_for(f);
    let member = member_key_for(f);
    vec![
        query(db, "SELECT * FROM conversations WHERE id=?1", &[id]),
        query(
            db,
            "SELECT * FROM messages WHERE conversation_id=?1 ORDER BY sequence",
            &[id],
        ),
        query(
            db,
            "SELECT * FROM checkpoints WHERE key=?1 OR key=?2 OR key IN
             (SELECT 'message-version:'||id FROM messages WHERE conversation_id=?3) ORDER BY key",
            &[&source, &member, id],
        ),
    ]
}
fn bind_first(f: &Fixture, db: &mut Connection, first: &Request) {
    let req = f.request(Some(first.fingerprint.clone()));
    assert_eq!(run(db, &req).unwrap()["result"]["unchanged"], true);
}

#[test]
fn independent_json_and_sqlite_sources_preserve_each_others_rows_and_lost_ack() {
    for first_sqlite in [false, true] {
        let (a, mut db) = Fixture::new_named(first_sqlite, "ses_alpha");
        let first = a.seed(&mut db);
        let aid = record_id(&first);
        let (b, _other) = Fixture::new_named(!first_sqlite, "ses_beta");
        let mut new = b.request(None);
        new.archive = a.archive();
        let bid = record_id(&new);
        assert_ne!(aid, bid);
        let before = state(&db);
        // No inference for an unbound old archive when a different donor is selected.
        assert_eq!(run(&mut db, &new), Err(NO));
        assert_eq!(state(&db), before);
        bind_first(&a, &mut db, &first);
        let a_bound = donor_rows(&db, &a, &aid);
        assert_eq!(
            run(&mut db, &new).unwrap()["result"]["imported_conversations"],
            1
        );
        assert_eq!(donor_rows(&db, &a, &aid), a_bound);
        let committed = state(&db);
        assert_eq!(committed[0].len(), 2);
        assert_eq!(committed[1].len(), 2);
        assert_eq!(committed[2].len(), 6);
        drop(db);
        let mut db = a.reopen();
        assert_eq!(run(&mut db, &new).unwrap()["result"]["unchanged"], true);
        assert_eq!(state(&db), committed);
        let b_before = donor_rows(&db, &b, &bid);
        a.add(2, "alpha suffix", T2);
        let append = a.request(Some(first.fingerprint.clone()));
        assert_eq!(
            run(&mut db, &append).unwrap()["result"]["imported_conversations"],
            1
        );
        assert_eq!(donor_rows(&db, &b, &bid), b_before);
        let a_after = donor_rows(&db, &a, &aid);
        b.add(2, "beta suffix", T2);
        let mut b_append = b.request(Some(new.fingerprint.clone()));
        b_append.archive = a.archive();
        assert_eq!(
            run(&mut db, &b_append).unwrap()["result"]["imported_conversations"],
            1
        );
        assert_eq!(donor_rows(&db, &a, &aid), a_after);
        let done = state(&db);
        assert_eq!(done[0].len(), 2);
        assert_eq!(done[1].len(), 4);
        assert_eq!(done[2].len(), 8);
        drop(db);
        let mut db = a.reopen();
        assert_eq!(
            run(&mut db, &b_append).unwrap()["result"]["unchanged"],
            true
        );
        assert_eq!(state(&db), done);
    }
}

#[test]
fn cross_donor_identity_and_reassigned_existing_path_refused_before_writes() {
    let (a, mut db) = Fixture::new_named(true, "ses_alpha");
    let first = a.seed(&mut db);
    bind_first(&a, &mut db, &first);
    let (b, _other) = Fixture::new_named(false, "ses_beta");
    let mut new = b.request(None);
    new.archive = a.archive();
    run(&mut db, &new).unwrap();
    let (duplicate, _other) = Fixture::new_named(false, "ses_beta");
    let mut req = duplicate.request(None);
    req.archive = a.archive();
    let before = state(&db);
    let called = Cell::new(false);
    assert_eq!(
        apply(&mut db, &req, || Ok(()), || called.set(true)),
        Err(NO)
    );
    assert!(!called.get());
    assert_eq!(state(&db), before);
    // The selected path and expected old receipt are A's, but the new donor
    // content now claims B's conversation ID. Reject instead of adopting B.
    let donor = Connection::open(&a.source).unwrap();
    donor
        .execute_batch(
            "UPDATE session SET id='ses_beta'; UPDATE message SET session_id='ses_beta';
        UPDATE part SET session_id='ses_beta';",
        )
        .unwrap();
    drop(donor);
    let req = a.request(Some(first.fingerprint));
    assert_eq!(
        apply(&mut db, &req, || Ok(()), || called.set(true)),
        Err(NO)
    );
    assert!(!called.get());
    assert_eq!(state(&db), before);
}

#[test]
fn broken_membership_or_unrelated_checkpoint_is_not_repaired() {
    let (a, mut db) = Fixture::new_named(false, "ses_alpha");
    let first = a.seed(&mut db);
    bind_first(&a, &mut db, &first);
    let (b, _other) = Fixture::new_named(true, "ses_beta");
    let mut new = b.request(None);
    new.archive = a.archive();
    run(&mut db, &new).unwrap();
    let replay = a.request(Some(first.fingerprint.clone()));
    let key = member_key_for(&b);
    let bid = record_id(&new);
    let aid = record_id(&first);
    for value in [aid, "OC-dangling".to_owned()] {
        db.execute(
            "UPDATE checkpoints SET value=?1 WHERE key=?2",
            params![value, key],
        )
        .unwrap();
        let before = state(&db);
        assert_eq!(run(&mut db, &replay), Err(NO));
        assert_eq!(state(&db), before);
    }
    db.execute(
        "UPDATE checkpoints SET value=?1 WHERE key=?2",
        params![bid, key],
    )
    .unwrap();
    db.execute("DELETE FROM checkpoints WHERE key=?1", [&key])
        .unwrap();
    let before = state(&db);
    assert_eq!(run(&mut db, &replay), Err(NO));
    assert_eq!(state(&db), before);
    db.execute("INSERT INTO checkpoints VALUES (?1,?2)", params![key, bid])
        .unwrap();
    db.execute(
        "DELETE FROM checkpoints WHERE key GLOB 'opencode-source-conversation:*'",
        [],
    )
    .unwrap();
    let before = state(&db);
    assert_eq!(run(&mut db, &replay), Err(NO));
    assert_eq!(state(&db), before);
    db.execute(
        "INSERT INTO checkpoints VALUES (?1,?2)",
        params![member_key_for(&a), record_id(&first)],
    )
    .unwrap();
    db.execute("INSERT INTO checkpoints VALUES (?1,?2)", params![key, bid])
        .unwrap();
    db.execute(
        "INSERT INTO checkpoints VALUES ('codex-index:foreign','x')",
        [],
    )
    .unwrap();
    let before = state(&db);
    assert_eq!(run(&mut db, &replay), Err(NO));
    assert_eq!(state(&db), before);
}

#[test]
fn late_new_donor_or_suffix_mutation_rolls_back_every_membership_receipt() {
    let (a, mut db) = Fixture::new_named(false, "ses_alpha");
    let first = a.seed(&mut db);
    bind_first(&a, &mut db, &first);
    let (b, _other) = Fixture::new_named(true, "ses_beta");
    let mut new = b.request(None);
    new.archive = a.archive();
    let before = state(&db);
    let called = Cell::new(false);
    assert_eq!(
        apply(
            &mut db,
            &new,
            || Ok(()),
            || {
                called.set(true);
                b.mutate_first();
            }
        ),
        Err(NO)
    );
    assert!(called.get());
    assert_eq!(state(&db), before);
    drop(db);
    let mut db = a.reopen();
    assert_eq!(state(&db), before);
    new = b.request(None);
    new.archive = a.archive();
    run(&mut db, &new).unwrap();
    let before = state(&db);
    b.add(2, "suffix", T2);
    let mut append = b.request(Some(new.fingerprint));
    append.archive = a.archive();
    // The prior late mutation changed the donor even though the archive
    // transaction rolled back. Write a different value this time; SQLite
    // can elide an UPDATE that stores the same bytes.
    assert_eq!(
        apply(
            &mut db,
            &append,
            || Ok(()),
            || b.mutate_first_to("changed again")
        ),
        Err(NO)
    );
    assert_eq!(state(&db), before);
    drop(db);
    let db = a.reopen();
    assert_eq!(state(&db), before);
}

// Local cache tests exercise the same private worker transaction as the
// ordinary collector, not a detached cache writer or a new search index.
fn index_state(db: &Connection) -> Vec<Vec<Vec<SqlValue>>> {
    [
        "SELECT * FROM segments ORDER BY id",
        "SELECT * FROM segment_messages ORDER BY segment_id,position",
        "SELECT * FROM segment_metadata ORDER BY segment_id,conversation_id",
        "SELECT * FROM segment_parents ORDER BY segment_id,parent_id",
        "SELECT * FROM source_map ORDER BY segment_id",
    ]
    .iter()
    .map(|sql| rows(db, sql))
    .collect()
}
fn add_cached_segment(db: &Connection, segment: &str, state: &str, cid: &str) {
    let mid: String = db
        .query_row(
            "SELECT id FROM messages WHERE conversation_id=?1 ORDER BY sequence LIMIT 1",
            [cid],
            |r| r.get(0),
        )
        .unwrap();
    db.execute(
        "INSERT INTO segments(id,state,revision,created_at,content_hash,word_count)
        VALUES(?1,?2,7,'2026-01-01T00:00:00.000Z','retained-hash',3)",
        params![segment, state],
    )
    .unwrap();
    db.execute(
        "INSERT INTO segment_messages VALUES(?1,?2,0)",
        params![segment, mid],
    )
    .unwrap();
    db.execute(
        "INSERT INTO segment_metadata VALUES(?1,?2,'{}')",
        params![segment, cid],
    )
    .unwrap();
}
fn index_fixture(sqlite: bool, open_target: bool) -> (Fixture, Connection, Request) {
    let (a, mut db) = Fixture::new_named(sqlite, "ses_alpha");
    let first = a.seed(&mut db);
    bind_first(&a, &mut db, &first);
    let (b, _other) = Fixture::new_named(!sqlite, "ses_beta");
    let mut new = b.request(None);
    new.archive = a.archive();
    run(&mut db, &new).unwrap();
    let aid = record_id(&first);
    let bid = record_id(&new);
    add_cached_segment(&db, "SEG-001", "sealed", &aid);
    add_cached_segment(&db, "SEG-002", "retired", &aid);
    add_cached_segment(
        &db,
        "SEG-003",
        "open",
        if open_target { &aid } else { &bid },
    );
    db.execute(
        "INSERT INTO segment_parents VALUES('SEG-001','SEG-002')",
        [],
    )
    .unwrap();
    (a, db, first)
}

#[test]
fn indexed_suffix_dirties_only_the_legacy_open_cache_and_preserves_order() {
    for sqlite in [false, true] {
        for open_target in [false, true] {
            let (a, mut db, first) = index_fixture(sqlite, open_target);
            let id = record_id(&first);
            let before = index_state(&db);
            let transcript = donor_rows(&db, &a, &id);
            let replay = a.request(Some(first.fingerprint.clone()));
            assert_eq!(run(&mut db, &replay).unwrap()["result"]["unchanged"], true);
            assert_eq!(index_state(&db), before);
            a.add(2, "second indexed message", T2);
            let append = a.request(Some(first.fingerprint));
            assert_eq!(
                run(&mut db, &append).unwrap()["result"]["imported_conversations"],
                1
            );
            let mut expected = before;
            if open_target {
                expected[0][2][4] = SqlValue::Text(String::new());
            }
            assert_eq!(index_state(&db), expected);
            let after = donor_rows(&db, &a, &id);
            assert_eq!(after[1].len(), 2);
            assert_eq!(after[1][0], transcript[1][0]);
            // The suffix stays pending in legacy arrival order; no eager
            // segment assignment, no alternate search key, no source ID.
            let pending: String = db.query_row("SELECT m.text FROM messages m
                WHERE NOT EXISTS(SELECT 1 FROM segment_messages sm JOIN segments s ON s.id=sm.segment_id
                WHERE sm.message_id=m.id AND s.state!='retired') AND m.conversation_id=?1
                ORDER BY m.rowid DESC LIMIT 1",[&id],|r|r.get(0)).unwrap();
            assert_eq!(pending, "second indexed message");
            let done = state(&db);
            drop(db);
            let mut db = a.reopen();
            assert_eq!(run(&mut db, &append).unwrap()["result"]["unchanged"], true);
            assert_eq!(state(&db), done);
            assert_eq!(index_state(&db), expected);
        }
    }
}

#[test]
fn indexed_suffix_late_source_mutation_rolls_back_dirty_cache_and_receipts() {
    for sqlite in [false, true] {
        let (a, mut db, first) = index_fixture(sqlite, true);
        let before = state(&db);
        let index = index_state(&db);
        a.add(2, "suffix", T2);
        let append = a.request(Some(first.fingerprint));
        let called = Cell::new(false);
        assert_eq!(
            apply(
                &mut db,
                &append,
                || Ok(()),
                || {
                    called.set(true);
                    a.mutate_first();
                }
            ),
            Err(NO)
        );
        assert!(called.get());
        assert_eq!(state(&db), before);
        assert_eq!(index_state(&db), index);
        drop(db);
        let db = a.reopen();
        assert_eq!(state(&db), before);
        assert_eq!(index_state(&db), index);
    }
}

#[test]
fn indexed_suffix_refuses_provider_receipts_and_dangling_cache_before_sql() {
    let (a, mut db, first) = index_fixture(false, true);
    a.add(2, "suffix", T2);
    let append = a.request(Some(first.fingerprint));
    db.execute(
        "INSERT INTO source_map VALUES('SEG-003','synthetic-provider-id',7)",
        [],
    )
    .unwrap();
    let before = state(&db);
    let index = index_state(&db);
    let called = Cell::new(false);
    assert_eq!(
        apply(&mut db, &append, || Ok(()), || called.set(true)),
        Err(NO)
    );
    assert!(!called.get());
    assert_eq!(state(&db), before);
    assert_eq!(index_state(&db), index);
    db.execute("DELETE FROM source_map", []).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    db.execute(
        "INSERT INTO segment_messages VALUES('SEG-003','missing-message',1)",
        [],
    )
    .unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    let before = state(&db);
    let index = index_state(&db);
    assert_eq!(
        apply(&mut db, &append, || Ok(()), || called.set(true)),
        Err(NO)
    );
    assert!(!called.get());
    assert_eq!(state(&db), before);
    assert_eq!(index_state(&db), index);
}

// The directory receipt names the root, never the explicit SQLite file.
fn directory_request(f: &Fixture, previous: Option<String>) -> Request {
    use std::os::unix::fs::MetadataExt;
    let mut request = f.request(previous);
    let dir = fs::symlink_metadata(f.source.parent().unwrap()).unwrap();
    request.directory_id = Some((dir.dev(), dir.ino()));
    request.directory_batch = request.previous.is_none();
    request.normalized = decode_bound(
        &request,
        &(request.fingerprint.clone(), request.content_sha256.clone()),
    )
    .unwrap();
    if request.replay_only {
        request.normalized.clear();
    }
    request
}

#[test]
fn directory_append_refuses_wrong_receipt_and_prefix_before_sql() {
    let (f, mut db) = Fixture::new(true);
    let first = directory_request(&f, None);
    assert_eq!(
        private_apply(&mut db, &first, || Ok(()), || {}).unwrap()["result"]["imported_conversations"],
        1
    );
    f.add(2, "synthetic suffix", T2);
    let before = state(&db);
    let called = Cell::new(false);
    let stale = directory_request(&f, Some("0".repeat(64)));
    assert_eq!(
        apply_ordinary_existing(&mut db, &stale, || Ok(()), || called.set(true)),
        Err(NO)
    );
    assert!(!called.get());
    assert_eq!(state(&db), before);
    let current = directory_request(&f, Some(first.fingerprint.clone()));
    let mixed = f.source.parent().unwrap().join("storage");
    private_dir(&mixed);
    assert_eq!(
        apply_ordinary_existing(&mut db, &current, || Ok(()), || called.set(true)),
        Err(NO)
    );
    assert!(!called.get());
    assert_eq!(state(&db), before);
    fs::remove_dir(&mixed).unwrap();
    let extra = format!("opencode:local:{}", f.source.display());
    db.execute(
        "INSERT INTO checkpoints VALUES (?1,?2)",
        params![extra, first.fingerprint],
    )
    .unwrap();
    let ambiguous = state(&db);
    let current = directory_request(&f, Some(first.fingerprint.clone()));
    assert_eq!(
        apply_ordinary_existing(&mut db, &current, || Ok(()), || called.set(true)),
        Err(NO)
    );
    assert!(!called.get());
    assert_eq!(state(&db), ambiguous);
    db.execute("DELETE FROM checkpoints WHERE key=?1", [&extra])
        .unwrap();
    f.mutate_first();
    let changed = directory_request(&f, Some(first.fingerprint));
    assert_eq!(
        apply_ordinary_existing(&mut db, &changed, || Ok(()), || called.set(true)),
        Err(NO)
    );
    assert!(!called.get());
    assert_eq!(state(&db), before);
}

#[test]
#[ignore = "subprocess entry point for synthetic directory precommit crash"]
fn directory_crash_child() {
    let root = PathBuf::from(std::env::var_os("MEMORY_C02_FIXTURE_ROOT").unwrap());
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with(".opencode-existing-test-")
    );
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(
        root.parent().unwrap(),
        crate::import_writer::isolated_owner::test_fixture_parent(
            &std::env::current_dir().unwrap(),
        ),
    );
    let f = Fixture {
        source: root.join("donor/opencode.db"),
        root,
        sqlite: true,
        session: "ses_synthetic".to_owned(),
    };
    let previous = std::env::var("MEMORY_C02_PREVIOUS")
        .ok()
        .filter(|s| !s.is_empty());
    let request = directory_request(&f, previous);
    let mut db = f.reopen();
    // Abrupt exit after rows and cursor SQL, before commit; no Rust Drop.
    let crash = || std::process::exit(91);
    let result = if request.directory_batch {
        private_apply(&mut db, &request, || Ok(()), crash)
    } else {
        apply_ordinary_existing(&mut db, &request, || Ok(()), crash)
    };
    panic!("did not reach crash fence: {result:?}");
}

#[test]
fn directory_first_and_append_crash_recover_and_replay() {
    let (f, db) = Fixture::new(true);
    let first = directory_request(&f, None);
    let empty = state(&db);
    drop(db);
    let child = |previous: &str| {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                concat!(module_path!(), "::directory_crash_child")
                    .split_once("::")
                    .unwrap()
                    .1,
            ])
            .env("MEMORY_C02_FIXTURE_ROOT", &f.root)
            .env("MEMORY_C02_PREVIOUS", previous)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(91));
    };
    child("");
    let mut db = f.reopen();
    assert_eq!(state(&db), empty);
    assert_eq!(
        private_apply(&mut db, &first, || Ok(()), || {}).unwrap()["result"]["imported_conversations"],
        1
    );
    let seeded = state(&db);
    f.add(2, "synthetic suffix", T2);
    let append = directory_request(&f, Some(first.fingerprint.clone()));
    drop(db);
    child(&first.fingerprint);
    let mut db = f.reopen();
    assert_eq!(state(&db), seeded);
    assert_eq!(
        apply_ordinary_existing(&mut db, &append, || Ok(()), || {}).unwrap()["result"]["imported_conversations"],
        1
    );
    let committed = state(&db);
    assert_eq!(committed[1].len(), 2);
    assert_eq!(committed[1][0], seeded[1][0]);
    assert_eq!(committed[2].len(), 3); // one directory cursor, two versions
    let replay = directory_request(&f, Some(append.fingerprint));
    assert_eq!(
        private_apply(&mut db, &replay, || Ok(()), || {}).unwrap()["result"]["unchanged"],
        true
    );
    assert_eq!(state(&db), committed);
}
