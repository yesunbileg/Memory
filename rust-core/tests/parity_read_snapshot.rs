//! Python Store read-only differential oracle and native admission negatives.
use memory_rust_catalog::{
    isolated_service_read::{Kind, request},
    show::live_show_pretty,
    storage::{chronological_first_page, detached_chronological_first_page},
};
use rusqlite::{Connection, OpenFlags, Transaction, params};
use std::{
    fs,
    os::unix::net::UnixListener,
    path::PathBuf,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const ID: &str = "CX-0000000000000001";
const ORACLE: &str = r#"
import json, sqlite3, sys
from pathlib import Path
repo, path, cid = sys.argv[1:]
sys.path.insert(0, str(Path(repo) / 'src'))
from ai_memory.store import Store
# Run actual Store methods without the RW/migration constructor.
store = Store.__new__(Store)
store.connection = sqlite3.connect(Path(path).as_uri() + '?mode=ro', uri=True)
store.connection.row_factory = sqlite3.Row
store.connection.execute('PRAGMA trusted_schema=OFF')
store.connection.execute('PRAGMA query_only=ON')
print(json.dumps(store.get_conversation(cid), ensure_ascii=False, indent=2))
store.close()
"#;

struct Fixture {
    dir: PathBuf,
    writer: Connection,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "memory-read-snapshot-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let writer = Connection::open(dir.join("archive.sqlite")).unwrap();
        writer.execute_batch(SCHEMA).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        writer.execute("INSERT INTO conversations(id,external_id,platform,account,models,title) VALUES(?1,'synthetic','codex','synthetic',?2,?3)", params![ID, r#"["α","β"]"#, "Монгол 🐍\r\n\t"]).unwrap();
        Self { dir, writer }
    }
    fn path(&self) -> PathBuf {
        self.dir.join("archive.sqlite")
    }
    fn reader(&self) -> Connection {
        let reader =
            Connection::open_with_flags(self.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader
            .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
            .unwrap();
        reader
    }
    fn oracle(&self) -> Vec<u8> {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_owned();
        let python = std::env::var_os("MEMORY_PARITY_PYTHON")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let venv = repo.join(".venv/bin/python");
                if venv.is_file() {
                    venv
                } else {
                    PathBuf::from("python3")
                }
            });
        let output = Command::new(python)
            .args(["-I", "-c", ORACLE])
            .arg(&repo)
            .arg(self.path())
            .arg(ID)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Store oracle: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn pin(tx: &Transaction<'_>) {
    tx.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
        .unwrap();
}

#[test]
fn store_exact_bytes_and_snapshot_consistency() {
    let f = Fixture::new();
    for (seq, body) in [
        (3, "third"),
        (1, "first\0\r\n\\\"🐍"),
        (2, "second\tМонгол"),
    ] {
        f.writer
            .execute(
                "INSERT INTO messages VALUES(?1,?2,?1,?3,'user','text',?4,NULL,NULL,'synthetic')",
                params![format!("{seq:064x}"), ID, seq, body],
            )
            .unwrap();
    }
    for key in ["z", "a"] {
        let raw = format!(
            r#"{{"title":"{key}","project":null,"created_at":null,"updated_at":null,"source_url":null,"models":[],"messages":[]}}"#
        );
        f.writer
            .execute(
                "INSERT INTO checkpoints VALUES(?1,?2)",
                params![format!("capture-conflict:{ID}:{key}"), raw],
            )
            .unwrap();
    }
    let wal = f.dir.join("archive.sqlite-wal");
    let before = (fs::read(f.path()).unwrap(), fs::read(&wal).unwrap());
    let expected = f.oracle();
    let mut reader = f.reader();
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(live_show_pretty(&tx, ID).unwrap(), expected);
    assert_eq!(
        (fs::read(f.path()).unwrap(), fs::read(&wal).unwrap()),
        before
    );
    f.writer
        .execute_batch(
            "BEGIN; UPDATE conversations SET title='new',revision=revision+1;
        UPDATE messages SET text='updated' WHERE sequence=1; DELETE FROM checkpoints; COMMIT;",
        )
        .unwrap();
    assert_eq!(live_show_pretty(&tx, ID).unwrap(), expected);
    tx.commit().unwrap();
    let after = f.oracle();
    assert_ne!(expected, after);
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(live_show_pretty(&tx, ID).unwrap(), after);
}

#[test]
fn rejects_unpinned_writable_non_wal_and_unverified_archive() {
    let mut f = Fixture::new();
    assert_eq!(
        detached_chronological_first_page(&f.path(), 1),
        Err("snapshot_required")
    );
    let mut reader = f.reader();
    let tx = reader.transaction().unwrap();
    assert_eq!(chronological_first_page(&tx, 1), Err("snapshot_not_pinned"));
    tx.rollback().unwrap();
    let tx = f.writer.transaction().unwrap();
    pin(&tx);
    assert_eq!(
        chronological_first_page(&tx, 1),
        Err("readonly_owner_required")
    );
    tx.rollback().unwrap();
    reader.execute_batch("PRAGMA trusted_schema=ON").unwrap();
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(
        chronological_first_page(&tx, 1),
        Err("unsafe_owner_settings")
    );
    tx.rollback().unwrap();
    reader.execute_batch("PRAGMA trusted_schema=OFF").unwrap();
    f.writer
        .execute("DELETE FROM settings WHERE key='receipt_key'", [])
        .unwrap();
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(chronological_first_page(&tx, 1), Err("not_memory_archive"));
    tx.rollback().unwrap();
    let other = f.dir.join("rollback.sqlite");
    let rollback = Connection::open(&other).unwrap();
    rollback.execute_batch(SCHEMA).unwrap();
    let mut ro = Connection::open_with_flags(other, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    ro.execute_batch("PRAGMA trusted_schema=OFF").unwrap();
    let tx = ro.transaction().unwrap();
    pin(&tx);
    assert_eq!(chronological_first_page(&tx, 1), Err("wal_owner_required"));
}

#[test]
fn isolated_reader_rejects_same_uid_root_wrong_uid_and_malformed_identity() {
    let f = Fixture::new();
    let path = f.dir.join("owner.sock");
    let socket = UnixListener::bind(&path).unwrap();
    socket.set_nonblocking(true).unwrap();
    let current = rustix::process::geteuid().as_raw();
    let wrong = if current == 1 { 2 } else { 1 };
    for (uid, instance) in [
        (current, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        (0, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        (wrong, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        (wrong, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
    ] {
        assert_eq!(
            request(
                &path,
                uid,
                instance,
                Kind::Status,
                Duration::from_millis(50)
            ),
            Err("isolated_writer_unverified")
        );
    }
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
