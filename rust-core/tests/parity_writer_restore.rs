#![cfg(target_os = "linux")]
use memory_rust_catalog::restore_archive::detach_staged_restore;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};
const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "memory-parity-writer-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    fn archive(&self, name: &str, version: i64) -> PathBuf {
        let path = self.0.join(name);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(r#"INSERT INTO conversations(id,external_id,platform,account,models) VALUES ('c','e','chatgpt','synthetic','[]');
            INSERT INTO segments(id,state,created_at) VALUES ('SEG-1','open','synthetic');
            INSERT INTO checkpoints VALUES ('message-alias:synthetic','keep'),('remote-journal','drop');
            INSERT INTO settings VALUES ('archive_instance_id','"original"'),('notebook_id','"synthetic-notebook"'),('import_failures','2');"#).unwrap();
        if version == 2 {
            db.execute_batch(
                "ALTER TABLE conversations ADD COLUMN consent INTEGER NOT NULL DEFAULT 0;
                CREATE TABLE retained_segments(segment_id TEXT PRIMARY KEY);
                CREATE TABLE retained_sources(source_id TEXT PRIMARY KEY);
                INSERT INTO retained_segments VALUES ('SEG-1');
                INSERT INTO settings VALUES ('default_publication_v3','true');
                PRAGMA user_version=2;",
            )
            .unwrap();
        }
        db.close().unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn python_detach(path: &Path) -> Vec<(String, Vec<u8>)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let venv = root.join(".venv/bin/python");
    let python = std::env::var_os("MEMORY_PARITY_PYTHON").unwrap_or_else(|| {
        if venv.is_file() {
            venv.into_os_string()
        } else {
            "python3".into()
        }
    });
    let result = Command::new(python)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", path.parent().unwrap())
        .env("PYTHONPATH", root.join("src"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .args(["-c", "import sys,json; from ai_memory.store import Store; from ai_memory.archive_files import _detach_restored_archive,_snapshots;\nwith Store(sys.argv[1], existing=True) as store:\n print(json.dumps(list(_snapshots(store.connection))))\n _detach_restored_archive(store)"])
        .arg(path).output().unwrap();
    assert!(
        result.status.success(),
        "Python oracle: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice::<Vec<(String, String)>>(&result.stdout)
        .unwrap()
        .into_iter()
        .map(|(title, text)| (title, text.into_bytes()))
        .collect()
}

fn projection(path: &Path) -> Value {
    let db = Connection::open(path).unwrap();
    let version: i64 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let mut stmt = db
        .prepare("SELECT key,value FROM settings ORDER BY key")
        .unwrap();
    let settings = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap();
    let mut result = serde_json::Map::new();
    for setting in settings {
        let (key, value) = setting.unwrap();
        let value: Value = serde_json::from_str(&value).unwrap();
        let value = if key == "archive_instance_id" {
            let id = value.as_str().unwrap();
            assert_eq!(id.len(), 32);
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
            assert_eq!(&id[12..13], "4", "UUID version must match Python uuid4");
            assert!(
                matches!(id.as_bytes()[16], b'8' | b'9' | b'a' | b'b'),
                "UUID variant"
            );
            json!("fresh-v4")
        } else if key == "receipt_key" {
            let key = value.as_str().unwrap();
            assert_eq!(key.len(), 64);
            assert_ne!(key, "0123456789abcdef".repeat(4));
            assert!(
                key.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
            json!("fresh-receipt")
        } else {
            value
        };
        result.insert(key, value);
    }
    let old_columns: i64 = db
        .query_row(
            "SELECT count(*) FROM pragma_table_info('conversations') WHERE name='consent'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let old_tables: i64 = db.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('retained_segments','retained_sources')", [], |r| r.get(0)).unwrap();
    let segment: String = db
        .query_row("SELECT state FROM segments WHERE id='SEG-1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let checkpoint: String = db
        .query_row("SELECT key FROM checkpoints", [], |r| r.get(0))
        .unwrap();
    let conversations: i64 = db
        .query_row("SELECT count(*) FROM conversations", [], |r| r.get(0))
        .unwrap();
    json!({"version":version,"settings":result,"old_columns":old_columns,"old_tables":old_tables,"segment":segment,"checkpoint":checkpoint,"conversations":conversations})
}
#[test]
fn v2_private_restore_matches_python_upgrade_and_detach() {
    let fixture = Fixture::new();
    let py = fixture.archive("py.sqlite", 2);
    let rs = fixture.archive("rs.sqlite", 2);
    assert!(python_detach(&py).is_empty());
    detach_staged_restore(&rs).unwrap();
    assert_eq!(projection(&rs), projection(&py));
}
#[test]
fn v3_private_restore_matches_python_uuid_and_detach() {
    let fixture = Fixture::new();
    let py = fixture.archive("py.sqlite", 3);
    assert!(python_detach(&py).is_empty());
    let expected = projection(&py);
    for i in 0..8 {
        let rs = fixture.archive(&format!("rs-{i}.sqlite"), 3);
        detach_staged_restore(&rs).unwrap();
        assert_eq!(projection(&rs), expected);
    }
}
#[test]
fn v2_invalid_receipt_rolls_back_migration() {
    let fixture = Fixture::new();
    let rs = fixture.archive("invalid.sqlite", 2);
    let db = Connection::open(&rs).unwrap();
    db.execute(
        "UPDATE settings SET value='invalid' WHERE key='receipt_key'",
        [],
    )
    .unwrap();
    db.close().unwrap();
    assert!(detach_staged_restore(&rs).is_err());
    let db = Connection::open(&rs).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM pragma_table_info('conversations') WHERE name='consent'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        db.query_row(
            "SELECT value FROM settings WHERE key='receipt_key'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "invalid"
    );
}

#[test]
fn private_restore_refuses_hardlinked_or_sidecar_archive_without_writes() {
    let fixture = Fixture::new();
    let rs = fixture.archive("source.sqlite", 2);
    let alias = fixture.0.join("alias.sqlite");
    let before = fs::read(&rs).unwrap();
    fs::hard_link(&rs, &alias).unwrap();
    assert!(detach_staged_restore(&rs).is_err());
    assert_eq!(fs::read(&rs).unwrap(), before);
    fs::remove_file(alias).unwrap();
    let sidecar = fixture.0.join("source.sqlite-wal");
    fs::write(&sidecar, b"synthetic-sidecar").unwrap();
    assert!(detach_staged_restore(&rs).is_err());
    assert_eq!(fs::read(&rs).unwrap(), before);
    assert_eq!(fs::read(&sidecar).unwrap(), b"synthetic-sidecar");
}

#[test]
fn private_restore_does_not_take_over_a_competing_writer() {
    let fixture = Fixture::new();
    let rs = fixture.archive("locked.sqlite", 2);
    let mut db = Connection::open(&rs).unwrap();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    // No journal file is created until the first write, so this exercises
    // SQLite writer admission rather than just the sidecar preflight.
    assert!(!fixture.0.join("locked.sqlite-journal").exists());
    assert!(detach_staged_restore(&rs).is_err());
    tx.rollback().unwrap();
    db.close().unwrap();
    let db = Connection::open(&rs).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        db.query_row(
            "SELECT value FROM settings WHERE key='archive_instance_id'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "\"original\""
    );
}

#[test]
fn closed_v2_backup_copy_preserves_source_and_python_recovery() {
    use memory_rust_catalog::backup_archive::copy_closed_for_restore;
    use rusqlite::OpenFlags;
    use sha2::{Digest, Sha256};
    let fixture = Fixture::new();
    let source = fixture.archive("backup.sqlite", 2);
    let dest = fixture.0.join("copy.sqlite");
    let py = fixture.0.join("python.sqlite");
    let data = "Synthetic recovery text — no private material\n";
    let sha = format!("{:x}", Sha256::digest(data.as_bytes()));
    let title = format!("SEG-1-r1-{}.md", &sha[..16]);
    let db = Connection::open(&source).unwrap();
    db.execute(
        "INSERT INTO outbound_revisions VALUES ('SEG-1',1,1,?1,?2)",
        rusqlite::params![sha, data.as_bytes()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_jobs(segment_id,revision,title) VALUES ('SEG-1',1,?1)",
        [&title],
    )
    .unwrap();
    db.close().unwrap();
    let before = fs::read(&source).unwrap();
    fs::copy(&source, &py).unwrap();
    let python_recovery = python_detach(&py);
    let db = Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .unwrap();
    let tx = db.unchecked_transaction().unwrap();
    let (copied, recovery) = copy_closed_for_restore(&tx, &dest).unwrap();
    assert_eq!(copied, dest);
    assert_eq!(recovery, vec![(title, data.as_bytes().to_vec())]);
    assert_eq!(recovery, python_recovery);
    tx.rollback().unwrap();
    db.close().unwrap();
    assert_eq!(fs::read(&source).unwrap(), before);
    detach_staged_restore(&dest).unwrap();
    assert_eq!(projection(&dest), projection(&py));
    assert_eq!(fs::read(&source).unwrap(), before);
}

#[test]
fn closed_v2_backup_copy_rejects_invalid_marker_without_publication() {
    use memory_rust_catalog::backup_archive::copy_closed_for_restore;
    use rusqlite::OpenFlags;
    let fixture = Fixture::new();
    let source = fixture.archive("invalid-backup.sqlite", 2);
    let dest = fixture.0.join("copy.sqlite");
    let db = Connection::open(&source).unwrap();
    db.execute("DELETE FROM settings WHERE key='receipt_key'", [])
        .unwrap();
    db.close().unwrap();
    let db = Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .unwrap();
    let tx = db.unchecked_transaction().unwrap();
    assert!(copy_closed_for_restore(&tx, &dest).is_err());
    assert!(!dest.exists());
}

#[test]
fn closed_v2_backup_copy_rejects_trusted_schema_before_publication() {
    use memory_rust_catalog::backup_archive::copy_closed_for_restore;
    use rusqlite::OpenFlags;
    let fixture = Fixture::new();
    let source = fixture.archive("trusted.sqlite", 2);
    let dest = fixture.0.join("copy.sqlite");
    let db = Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=ON;")
        .unwrap();
    let tx = db.unchecked_transaction().unwrap();
    assert!(copy_closed_for_restore(&tx, &dest).is_err());
    assert!(!dest.exists());
}
