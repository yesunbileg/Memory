//! Test-only borrower of a deliberate private synthetic WAL WRITE owner.
//! This path is not compiled in normal library or any product binary.

use super::{
    DetachedImportError as Error, DetachedImportSummary as Summary, Result, apply_detached_import,
    apply_prepared, prepare_packet, storage, write_settings,
};
use rusqlite::{
    Connection, DatabaseName, OpenFlags, Transaction, TransactionBehavior, TransactionState,
};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, DirBuilder, OpenOptions},
    io::ErrorKind,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const SCHEMA: &str = include_str!("../tests/fixtures/import_writer_v3.sql");
const ORACLE: &str = include_str!("../tests/fixtures/import_writer_oracle.json");
const DIRECTORY_PREFIX: &str = "memory-synthetic-normalized-wal-";
const DB_NAME: &str = "synthetic-wal-v3.sqlite";
const MARKER: &str = "synthetic-test-only-normalized-wal-owner";
const CHILD_ENV: &str = "MEMORY_TEST_NORMALIZED_WAL_DIR";
const ARMED: &str = "uncommitted-normalized-packet-armed";
const SOURCE_RECEIPT: &str = "synthetic-test-only-source-checkpoint";
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> (Self, Connection) {
        let dir = loop {
            let path = env::temp_dir().join(format!(
                "{DIRECTORY_PREFIX}{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => break path.canonicalize().unwrap(),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("synthetic fixture directory unavailable: {error}"),
            }
        };
        let fixture = Self(dir);
        let mut db = Connection::open(fixture.path()).unwrap();
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        configure(&db);
        db.execute("INSERT INTO settings VALUES (?1,'true')", [MARKER])
            .unwrap();
        apply_detached_import(&mut db, &input()[..1]).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        (fixture, db)
    }

    fn path(&self) -> PathBuf {
        self.0.join(DB_NAME)
    }

    fn signal(&self) -> PathBuf {
        self.0.join(ARMED)
    }

    fn wal_size(&self) -> u64 {
        let mut name = self.path().into_os_string();
        name.push("-wal");
        fs::metadata(name)
            .map(|metadata| metadata.len())
            .unwrap_or(0)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn input() -> Vec<Value> {
    serde_json::from_str::<Value>(ORACLE).unwrap()["input"]
        .as_array()
        .unwrap()
        .clone()
}

fn configure(db: &Connection) {
    db.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;
         PRAGMA synchronous=FULL; PRAGMA wal_autocheckpoint=0;",
    )
    .unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
}

fn open_existing(path: &Path) -> Connection {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    configure(&db);
    db
}

fn state(db: &Connection) -> (i64, i64, i64) {
    db.query_row(
        "SELECT (SELECT count(*) FROM main.conversations),
                (SELECT count(*) FROM main.messages),
                (SELECT count(*) FROM main.checkpoints)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn exact_rows(db: &Connection, sql: &str) -> Value {
    use rusqlite::types::ValueRef;

    let mut statement = db.prepare(sql).unwrap();
    let width = statement.column_count();
    let rows = statement
        .query_map([], |row| {
            (0..width)
                .map(|i| {
                    Ok(match row.get_ref(i)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Text(bytes) => json!(std::str::from_utf8(bytes).unwrap()),
                        ValueRef::Integer(value) => json!(value),
                        _ => panic!("unexpected synthetic oracle representation"),
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap();
    json!(rows.map(std::result::Result::unwrap).collect::<Vec<_>>())
}

fn normalized_rows(db: &Connection) -> Value {
    json!({
        "conversations": exact_rows(db, "SELECT * FROM main.conversations ORDER BY id"),
        "messages": exact_rows(db, "SELECT * FROM main.messages ORDER BY conversation_id,sequence"),
        "checkpoints": exact_rows(db, "SELECT * FROM main.checkpoints WHERE key GLOB 'message-version:*' ORDER BY key"),
    })
}

pub(super) fn assert_python_parity(db: &Connection) {
    let oracle: Value = serde_json::from_str(ORACLE).unwrap();
    assert_eq!(normalized_rows(db), oracle["expected"]);
}

fn checkpoint(db: &Connection, key: &str) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?1)",
        [key],
        |r| r.get(0),
    )
    .unwrap()
}

fn write_tx(db: &mut Connection) -> Transaction<'_> {
    db.transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap()
}

fn wal_packet(tx: &Transaction<'_>, normalized: &[Value]) -> Result<Summary> {
    // This is an executable test contract, not authorization for a product
    // caller. Real app ownership/coordination cannot be proved by BEGIN or a marker.
    if tx.is_autocommit()
        || tx.is_readonly(DatabaseName::Main).map_err(storage)?
        || tx
            .transaction_state(Some(DatabaseName::Main))
            .map_err(storage)?
            != TransactionState::Write
    {
        return Err(Error::OwnerRequired);
    }
    write_settings(tx, "wal")?;
    if !tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key=?1 AND value='true')",
            [MARKER],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage)?
    {
        return Err(Error::OwnerRequired);
    }
    let packet = prepare_packet(normalized)?;
    tx.execute_batch("SAVEPOINT memory_test_only_normalized_batch")
        .map_err(storage)?;
    match apply_prepared(tx, &packet) {
        Ok(summary) => {
            tx.execute_batch("RELEASE memory_test_only_normalized_batch")
                .map_err(storage)?;
            Ok(summary)
        }
        Err(error) => {
            // Do not hand back a handled failure unless the batch rolled back.
            tx.execute_batch(
                "ROLLBACK TO memory_test_only_normalized_batch;
                 RELEASE memory_test_only_normalized_batch",
            )
            .map_err(storage)?;
            Err(error)
        }
    }
}

#[test]
fn real_normalized_insert_and_exact_replay_commit_with_source_receipt() {
    let (fixture, mut owner) = Fixture::new();
    let reader = open_existing(&fixture.path());
    let baseline = state(&reader);
    let records = input();
    assert_eq!(
        apply_detached_import(&mut owner, &records[1..]),
        Err(Error::OwnerRequired)
    );
    let tx = write_tx(&mut owner);
    assert_eq!(
        wal_packet(&tx, &records[1..]),
        Ok(Summary {
            inserted: 1,
            exact_replays: 0,
            appended: 0,
        }),
    );
    assert_eq!(
        wal_packet(&tx, &records),
        Ok(Summary {
            inserted: 0,
            exact_replays: 2,
            appended: 0,
        }),
    );
    tx.execute(
        "INSERT INTO main.checkpoints VALUES (?1,'after normalized WAL packet')",
        [SOURCE_RECEIPT],
    )
    .unwrap();
    assert_eq!(state(&reader), baseline);
    assert!(!checkpoint(&reader, SOURCE_RECEIPT));
    tx.commit().unwrap();

    let (conversations, messages, checkpoints) = state(&reader);
    assert_eq!(
        (conversations, messages),
        (
            2,
            baseline.1 + records[1]["messages"].as_array().unwrap().len() as i64
        )
    );
    assert!(
        checkpoints > baseline.2 + 1,
        "the shared writer also saved message-version checkpoints"
    );
    assert!(checkpoint(&reader, SOURCE_RECEIPT));
    assert_python_parity(&reader);
}

#[test]
fn failed_second_record_rolls_back_the_whole_batch_inside_the_callers_transaction() {
    let (fixture, mut owner) = Fixture::new();
    let baseline = state(&owner);
    let records = input();
    let read_tx = owner.transaction().unwrap();
    assert_eq!(
        wal_packet(&read_tx, &records[1..]),
        Err(Error::OwnerRequired)
    );
    read_tx.rollback().unwrap();

    let mut changed = records[0].clone();
    changed["messages"][0]["text"] = json!("synthetic conflict that must not overwrite");
    let tx = write_tx(&mut owner);
    tx.execute(
        "INSERT INTO main.checkpoints VALUES ('synthetic-prior-owner-change','yes')",
        [],
    )
    .unwrap();
    let attempted_changes = tx.total_changes();
    assert_eq!(
        wal_packet(&tx, &[records[1].clone(), changed]),
        Err(Error::RequiresReconciliation)
    );
    assert!(
        tx.total_changes() > attempted_changes,
        "first record executed before the second failed"
    );
    assert_eq!(state(&tx), (baseline.0, baseline.1, baseline.2 + 1));
    assert!(!checkpoint(&tx, SOURCE_RECEIPT));
    assert!(checkpoint(&tx, "synthetic-prior-owner-change"));
    tx.commit().unwrap();
    let reader = open_existing(&fixture.path());
    assert_eq!(state(&reader), (baseline.0, baseline.1, baseline.2 + 1));
}

#[test]
fn wal_borrower_keeps_existing_offline_state_gate() {
    let (_fixture, mut owner) = Fixture::new();
    let baseline = state(&owner);
    let tx = write_tx(&mut owner);
    tx.execute("DELETE FROM main.settings WHERE key=?1", [MARKER])
        .unwrap();
    assert_eq!(wal_packet(&tx, &input()[1..]), Err(Error::OwnerRequired));
    tx.execute("INSERT INTO main.settings VALUES (?1,'true')", [MARKER])
        .unwrap();
    tx.execute(
        "INSERT INTO settings VALUES('notebook_id','synthetic-block-marker')",
        [],
    )
    .unwrap();
    assert_eq!(wal_packet(&tx, &input()[1..]), Err(Error::UnsupportedState));
    assert_eq!(state(&tx), baseline);
    tx.rollback().unwrap();
}

struct KillChild(Child);

impl Drop for KillChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn crash_after_real_inserts_spill_rolls_back_packet_and_source_receipt() {
    let (fixture, keeper) = Fixture::new();
    let baseline = state(&keeper);
    let baseline_rows = normalized_rows(&keeper);
    let committed_wal = fixture.wal_size();
    let mut child = KillChild(
        Command::new(env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "import_writer::synthetic_wal_tests::crash_child",
            ])
            .env(CHILD_ENV, &fixture.0)
            .env_remove(COMMIT_BEFORE_ACK_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let timeout = Instant::now() + Duration::from_secs(10);
    while !fixture.signal().is_file() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child failed before arming"
        );
        assert!(
            Instant::now() < timeout,
            "child did not reach actual normalized write"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        fixture.wal_size() > committed_wal,
        "WAL must already have uncommitted spilled frames"
    );
    let mut competitor = open_existing(&fixture.path());
    assert!(matches!(
        competitor.transaction_with_behavior(TransactionBehavior::Immediate),
        Err(error) if matches!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
    ));
    assert_eq!(state(&keeper), baseline);
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    drop(competitor);
    drop(keeper);

    let mut restored = open_existing(&fixture.path());
    assert_eq!(state(&restored), baseline);
    assert_eq!(normalized_rows(&restored), baseline_rows);
    assert!(!checkpoint(&restored, SOURCE_RECEIPT));
    assert_eq!(
        restored
            .query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert!(
        !restored
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );

    let tx = write_tx(&mut restored);
    assert_eq!(wal_packet(&tx, &input()[1..]).unwrap().inserted, 1);
    tx.execute(
        "INSERT INTO checkpoints VALUES (?1,'explicit recovery')",
        [SOURCE_RECEIPT],
    )
    .unwrap();
    tx.commit().unwrap();
    assert!(checkpoint(&restored, SOURCE_RECEIPT));
    assert_python_parity(&restored);
}

const COMMIT_BEFORE_ACK_ENV: &str = "MEMORY_TEST_WAL_COMMIT_BEFORE_ACK";
const COMMIT_BEFORE_ACK_MARKER: &str = "committed-normalized-packet-awaiting-ack";

#[test]
fn crash_after_commit_before_ack_keeps_rows_and_replay_is_idempotent() {
    let (fixture, keeper) = Fixture::new();
    let baseline = state(&keeper);
    let mut child = KillChild(
        Command::new(env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "import_writer::synthetic_wal_tests::crash_child",
            ])
            .env(CHILD_ENV, &fixture.0)
            .env(COMMIT_BEFORE_ACK_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let timeout = Instant::now() + Duration::from_secs(10);
    while !fixture.0.join(COMMIT_BEFORE_ACK_MARKER).is_file() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child exited before committing"
        );
        assert!(
            Instant::now() < timeout,
            "child did not reach post-commit gap"
        );
        thread::sleep(Duration::from_millis(10));
    }
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    drop(keeper);

    let mut restored = open_existing(&fixture.path());
    let committed = state(&restored);
    let committed_rows = normalized_rows(&restored);
    let receipt = |db: &Connection| {
        db.query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1",
            [SOURCE_RECEIPT],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(committed.0, baseline.0 + 1);
    assert!(committed.1 > baseline.1);
    assert_eq!(receipt(&restored), "committed source packet");
    assert_python_parity(&restored);

    // This proves duplicate-free replay in a controlled owner, not recovery
    // of the lost original caller response or production writer admission.
    let records = input();
    let tx = write_tx(&mut restored);
    assert_eq!(
        wal_packet(&tx, &records[1..]).unwrap(),
        Summary {
            inserted: 0,
            exact_replays: 1,
            appended: 0
        },
    );
    tx.commit().unwrap();
    assert_eq!(state(&restored), committed);
    assert_eq!(normalized_rows(&restored), committed_rows);
    assert_eq!(receipt(&restored), "committed source packet");
}

#[test]
#[ignore = "only launched by the synthetic WAL SIGKILL test"]
fn crash_child() {
    let dir = PathBuf::from(env::var_os(CHILD_ENV).expect("missing controlled fixture"));
    assert_eq!(dir, dir.canonicalize().unwrap());
    assert_eq!(
        dir.parent(),
        Some(env::temp_dir().canonicalize().unwrap().as_path())
    );
    assert!(
        dir.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with(DIRECTORY_PREFIX)
    );
    let path = dir.join(DB_NAME);
    let parent = fs::symlink_metadata(&dir).unwrap();
    let file = fs::symlink_metadata(&path).unwrap();
    assert!(parent.is_dir() && parent.mode() & 0o777 == 0o700);
    assert!(file.is_file() && file.mode() & 0o777 == 0o600 && file.nlink() == 1);
    assert_eq!(file.uid(), parent.uid());
    let mut db = open_existing(&path);
    if env::var_os(COMMIT_BEFORE_ACK_ENV).is_some() {
        let records = input();
        let tx = write_tx(&mut db);
        assert_eq!(wal_packet(&tx, &records[1..]).unwrap().inserted, 1);
        tx.execute(
            "INSERT INTO main.checkpoints VALUES (?1,'committed source packet')",
            [SOURCE_RECEIPT],
        )
        .unwrap();
        tx.commit().unwrap();
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(dir.join(COMMIT_BEFORE_ACK_MARKER))
            .unwrap();
        thread::sleep(Duration::from_secs(20));
        panic!("synthetic post-commit child was not stopped before acknowledgment");
    }
    db.execute_batch("PRAGMA cache_size=8; PRAGMA cache_spill=ON;")
        .unwrap();
    let mut record = input().remove(1);
    record["messages"][0]["text"] = json!("synthetic data only ".repeat(110_000));
    let tx = write_tx(&mut db);
    assert_eq!(wal_packet(&tx, &[record]).unwrap().inserted, 1);
    tx.execute(
        "INSERT INTO checkpoints VALUES (?1,'not committed')",
        [SOURCE_RECEIPT],
    )
    .unwrap();
    assert!(checkpoint(&tx, SOURCE_RECEIPT));
    let _signal = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dir.join(ARMED))
        .unwrap();
    thread::sleep(Duration::from_secs(20));
    tx.rollback().unwrap();
    panic!("synthetic crash child was not stopped");
}

#[path = "opencode_receipt_rehearsal.rs"]
mod opencode_receipt_rehearsal;

#[test]
fn ordinary_browser_post_commit_fence_loss_is_not_portable_and_exact_replay_is_unchanged() {
    use super::{OrdinaryBrowserError, apply_ordinary_local_browser_packet};
    use std::cell::Cell;

    let (_fixture, mut db) = Fixture::new();
    let instance = "a".repeat(32);
    db.execute(
        "INSERT OR REPLACE INTO settings VALUES ('archive_instance_id',?1)",
        [serde_json::to_string(&instance).unwrap()],
    )
    .unwrap();
    let source = json!({
        "source": "chatgpt-web", "adapter": "chatgpt-web", "archive_instance_id": instance,
        "conversations": [{
            "externalId": "independent-thread", "provider": "openai",
            "metadata": {"url": "https://chatgpt.com/c/independent-thread",
                         "accountId": "acct", "capturePrincipal": ["user", "acct"]},
            "messages": [{"role":"user", "content":"synthetic", "createdAt":1700000000000_i64,
                          "metadata":{"id":"stable"},
                          "parts":[{"id":"p-1","type":"text","text":"synthetic"}]}],
        }],
    });
    let wire = serde_json::to_vec(&source).unwrap();
    let records =
        crate::browser_capture_normalize::normalize_direct_chatgpt_capture(&wire).unwrap();
    let observed = Cell::new(0);
    let starting = state(&db);
    let result = apply_ordinary_local_browser_packet(&mut db, &instance, &records, || {
        observed.set(observed.get() + 1);
        // Gate 4 is the first check after SQLite's confirmed COMMIT.
        if observed.get() == 4 {
            Err(Error::OwnerRequired)
        } else {
            Ok(())
        }
    });
    assert_eq!(observed.get(), 4);
    assert_eq!(result, Err(OrdinaryBrowserError::Unconfirmed));
    let committed = state(&db);
    assert_eq!((committed.0, committed.1), (starting.0 + 1, starting.1 + 1));
    let replay = apply_ordinary_local_browser_packet(&mut db, &instance, &records, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (replay.created, replay.updated, replay.unchanged),
        (0, 0, 1)
    );
    assert_eq!(state(&db), committed);
}

#[test]
fn ordinary_browser_ui_summary_and_progress_commit_replay_and_append() {
    use super::apply_ordinary_local_browser_packet;
    use crate::browser_capture_normalize::normalize_direct_chatgpt_capture;

    let (_fixture, mut db) = Fixture::new();
    let instance = "a".repeat(32);
    db.execute(
        "INSERT OR REPLACE INTO settings VALUES ('archive_instance_id',?1)",
        [serde_json::to_string(&instance).unwrap()],
    )
    .unwrap();
    let mut source = json!({
        "source":"chatgpt-web-acct","adapter":"chatgpt-web","archive_instance_id":instance,
        "conversations":[{"externalId":"ui-summary-thread","provider":"openai",
            "metadata":{"url":"https://chatgpt.com/c/ui-summary-thread",
                        "accountId":"acct","capturePrincipal":["user","acct"]},
            "messages":[
                {"role":"assistant","content":"Working","createdAt":1700000000000_i64,
                 "metadata":{"id":"progress-1","kind":"progress"},
                 "parts":[{"id":"p-1","type":"text","text":"Working"}]},
                {"role":"assistant","content":"","createdAt":1700000001000_i64,
                 "metadata":{"id":"summary-1","kind":"progress"},
                 "parts":[{"id":"p-2","type":"thinking","text":"Visible summary","visibility":"ui"}]}
            ]}]
    });
    let normalize = |packet: &Value| {
        normalize_direct_chatgpt_capture(&serde_json::to_vec(packet).unwrap()).unwrap()
    };
    let records = normalize(&source);
    let start = state(&db);
    let first = apply_ordinary_local_browser_packet(&mut db, &instance, &records, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            first.conversations,
            first.created,
            first.updated,
            first.unchanged
        ),
        (1, 1, 0, 0)
    );
    let committed = state(&db);
    assert_eq!((committed.0, committed.1), (start.0 + 1, start.1 + 2));
    let replay = apply_ordinary_local_browser_packet(&mut db, &instance, &records, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            replay.conversations,
            replay.created,
            replay.updated,
            replay.unchanged
        ),
        (1, 0, 0, 1)
    );
    assert_eq!(state(&db), committed);
    source["conversations"][0]["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "role":"assistant","content":"Done","createdAt":1700000002000_i64,
            "metadata":{"id":"answer-1"},"parts":[{"id":"p-3","type":"text","text":"Done"}]
        }));
    let records = normalize(&source);
    let appended = apply_ordinary_local_browser_packet(&mut db, &instance, &records, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            appended.conversations,
            appended.created,
            appended.updated,
            appended.unchanged
        ),
        (1, 0, 1, 0)
    );
    let rows = exact_rows(
        &db,
        "SELECT m.native_id,m.sequence,m.kind,m.text FROM main.messages m
         JOIN main.conversations c ON c.id=m.conversation_id
         WHERE c.external_id='ui-summary-thread' ORDER BY m.sequence",
    );
    assert_eq!(
        rows,
        json!([
            ["progress-1", 1, "progress", "Working"],
            [
                "summary-1:thinking_summary:0",
                2,
                "thinking_summary",
                "Visible summary"
            ],
            ["answer-1", 3, "text", "Done"]
        ])
    );
    let before_edit = normalized_rows(&db);
    source["conversations"][0]["messages"][1]["parts"][0]["text"] = json!("Changed summary");
    let changed = normalize(&source);
    assert!(
        apply_ordinary_local_browser_packet(&mut db, &instance, &changed, || Ok(()))
            .unwrap()
            .is_none()
    );
    assert_eq!(normalized_rows(&db), before_edit);
}

#[test]
fn ordinary_browser_claude_ui_summary_commits_legacy_group_ids() {
    use super::apply_ordinary_local_browser_packet;
    use crate::browser_capture_normalize::normalize_direct_claude_capture;

    let (_fixture, mut db) = Fixture::new();
    let instance = "a".repeat(32);
    db.execute(
        "INSERT OR REPLACE INTO settings VALUES ('archive_instance_id',?1)",
        [serde_json::to_string(&instance).unwrap()],
    )
    .unwrap();
    let source = json!({
        "source":"claude-web-orgverif","adapter":"claude-web","archive_instance_id":instance,
        "conversations":[{"externalId":"claude-ui-thread","provider":"anthropic",
            "metadata":{"url":"https://claude.ai/chat/claude-ui-thread","orgId":"org-verified",
                        "capturePrincipal":["user","org-verified"]},
            "messages":[{"role":"assistant","content":"FirstLast","createdAt":1700000000000_i64,
                "metadata":{"id":"native-1"},"parts":[
                    {"id":"p-1","type":"text","text":"First"},
                    {"id":"p-2","type":"thinking","text":"Visible summary","visibility":"ui"},
                    {"id":"p-3","type":"text","text":"Last"}
                ]}]}]
    });
    let records = normalize_direct_claude_capture(&serde_json::to_vec(&source).unwrap()).unwrap();
    let first = apply_ordinary_local_browser_packet(&mut db, &instance, &records, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            first.conversations,
            first.created,
            first.updated,
            first.unchanged
        ),
        (1, 1, 0, 0)
    );
    let stored = normalized_rows(&db);
    let replay = apply_ordinary_local_browser_packet(&mut db, &instance, &records, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            replay.conversations,
            replay.created,
            replay.updated,
            replay.unchanged
        ),
        (1, 0, 0, 1)
    );
    assert_eq!(normalized_rows(&db), stored);
    let rows = exact_rows(
        &db,
        "SELECT m.native_id,m.sequence,m.kind,m.text FROM main.messages m
         JOIN main.conversations c ON c.id=m.conversation_id
         WHERE c.external_id='claude-ui-thread' ORDER BY m.sequence",
    );
    assert_eq!(
        rows,
        json!([
            ["native-1", 1, "text", "First"],
            [
                "native-1:thinking_summary:0",
                2,
                "thinking_summary",
                "Visible summary"
            ],
            ["native-1:text:1", 3, "text", "Last"]
        ])
    );
}

#[test]
fn ordinary_gemini_late_fence_is_terminal_and_replay_never_duplicates() {
    use super::{OrdinaryBrowserError, apply_ordinary_local_gemini_packet};
    use std::cell::Cell;

    let (_fixture, mut db) = Fixture::new();
    let archive = "a".repeat(32);
    db.execute(
        "INSERT OR REPLACE INTO settings VALUES ('archive_instance_id',?1)",
        [serde_json::to_string(&archive).unwrap()],
    )
    .unwrap();
    let packet = json!({
        "source":"gemini-web","adapter":"gemini","archive_instance_id":archive,
        "conversations":[{"externalId":"test","provider":"google",
            "metadata":{"accountId":format!("gemini-session-{}", "b".repeat(64)),
                        "url":"https://gemini.google.com/app/test"},
            "messages":[{"role":"assistant","content":"synthetic",
                         "metadata":{"id":"stable:assistant"},
                         "parts":[{"id":"p-1","type":"text","text":"synthetic"}]}]}],
    });
    let capture = crate::browser_capture_normalize::normalize_direct_gemini_capture(
        &serde_json::to_vec(&packet).unwrap(),
    )
    .unwrap();
    assert_eq!(
        apply_ordinary_local_gemini_packet(&mut db, &"b".repeat(32), &capture, || {
            panic!("a mismatched packet must not reach the ownership fence")
        }),
        Err(OrdinaryBrowserError::ArchiveChanged),
    );
    let seen = Cell::new(0);
    let before = state(&db);
    assert_eq!(
        apply_ordinary_local_gemini_packet(&mut db, &archive, &capture, || {
            seen.set(seen.get() + 1);
            if seen.get() == 4 {
                Err(Error::OwnerRequired)
            } else {
                Ok(())
            }
        }),
        Err(OrdinaryBrowserError::Unconfirmed),
    );
    let committed = state(&db);
    assert_eq!((committed.0, committed.1), (before.0 + 1, before.1 + 1));
    let receipt = apply_ordinary_local_gemini_packet(&mut db, &archive, &capture, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (receipt.created, receipt.updated, receipt.unchanged),
        (0, 0, 1)
    );
    assert_eq!(state(&db), committed);
}

#[test]
fn gemini_positional_first_write_uncertain_commit_never_falls_back() {
    use super::{OrdinaryBrowserError, apply_ordinary_local_gemini_packet};
    use crate::browser_capture_normalize::{GeminiCaptureMode, normalize_direct_gemini_capture};
    use std::cell::Cell;

    let (_fixture, mut db) = Fixture::new();
    let archive = "a".repeat(32);
    db.execute(
        "INSERT OR REPLACE INTO settings VALUES ('archive_instance_id',?1)",
        [serde_json::to_string(&archive).unwrap()],
    )
    .unwrap();
    let packet = json!({
        "source":"gemini-web","adapter":"gemini","archive_instance_id":archive,
        "conversations":[{"externalId":"test","updatedAt":1730000000000_i64,"provider":"google",
            "metadata":{"accountId":format!("gemini-session-{}", "b".repeat(64)),
                        "url":"https://gemini.google.com/app/test"},
            "messages":[{"role":"user","content":"question",
                         "metadata":{"id":"record:1:user"},
                         "parts":[{"id":"p-1","type":"text","text":"question"}]},
                        {"role":"assistant","content":"answer",
                         "metadata":{"id":"record:1:assistant"},
                         "parts":[{"id":"p-2","type":"text","text":"answer"}]}]}],
    });
    let capture = normalize_direct_gemini_capture(&serde_json::to_vec(&packet).unwrap()).unwrap();
    assert_eq!(capture.admitted().3, GeminiCaptureMode::PositionalFirst);
    let before = state(&db);
    let seen = Cell::new(0);
    assert_eq!(
        apply_ordinary_local_gemini_packet(&mut db, &archive, &capture, || {
            seen.set(seen.get() + 1);
            if seen.get() == 4 {
                Err(Error::OwnerRequired)
            } else {
                Ok(())
            }
        }),
        Err(OrdinaryBrowserError::Unconfirmed),
    );
    let committed = state(&db);
    assert_eq!((committed.0, committed.1), (before.0 + 1, before.1 + 2));
    let receipt = apply_ordinary_local_gemini_packet(&mut db, &archive, &capture, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (receipt.created, receipt.updated, receipt.unchanged),
        (0, 0, 1)
    );
    assert_eq!(state(&db), committed);
}
