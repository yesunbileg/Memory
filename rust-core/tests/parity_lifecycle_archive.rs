#![cfg(target_os = "linux")]
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};
static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "lane04-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    fn python(&self, script: &str, args: &[&Path]) -> std::process::Output {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        Command::new(root.join(".venv/bin/python"))
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .env("PYTHONPATH", root.join("src"))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .args(["-c", script])
            .args(args)
            .output()
            .unwrap()
    }
    fn native(&self, src: &Path, dest: &Path) -> std::process::Output {
        let cli = self.0.join("ai-memory");
        fs::copy(env!("CARGO_BIN_EXE_memory-rust-cli"), &cli).unwrap();
        Command::new(cli)
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .arg("--db")
            .arg(dest)
            .arg("restore")
            .arg(src)
            .output()
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn v2_restore_matches_python_with_interrupted_snapshot() {
    let f = Fixture::new();
    let source = f.0.join("backup.sqlite");
    let db = Connection::open(&source).unwrap();
    db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    db.execute_batch("PRAGMA user_version=2; ALTER TABLE conversations ADD COLUMN consent INTEGER; INSERT INTO settings VALUES ('archive_instance_id','\"synthetic-origin\"'); INSERT INTO segments(id,state,created_at) VALUES('SEG-1','sealed','synthetic');").unwrap();
    let bytes = "raw Монгол 🦀\r\n".as_bytes();
    let sha = format!("{:x}", Sha256::digest(bytes));
    let title = format!("SEG-1-r1-{}.md", &sha[..16]);
    db.execute(
        "INSERT INTO outbound_revisions VALUES('SEG-1',1,4,?1,?2)",
        params![sha, bytes],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(1,'SEG-1',1,?1)",
        [&title],
    )
    .unwrap();
    db.close().unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    let original = fs::read(&source).unwrap();
    let py = f.0.join("py.sqlite");
    let rs = f.0.join("rs.sqlite");
    let oracle = f.python("import sys; from ai_memory.archive_files import restore_archive; restore_archive(sys.argv[2],sys.argv[1])", &[&source,&py]);
    assert!(
        oracle.status.success(),
        "{}",
        String::from_utf8_lossy(&oracle.stderr)
    );
    let native = f.native(&source, &rs);
    assert!(
        native.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&native.stdout),
        String::from_utf8_lossy(&native.stderr)
    );
    for path in [&py, &rs] {
        let db = Connection::open(path).unwrap();
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
        assert_eq!(
            db.query_row("SELECT snapshot FROM outbound_revisions", [], |r| r
                .get::<_, Vec<u8>>(0))
                .unwrap(),
            bytes
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM sync_jobs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            fs::read(
                path.with_file_name(format!(
                    "{}.files",
                    path.file_name().unwrap().to_str().unwrap()
                ))
                .join("prior-sync")
                .join(&title)
            )
            .unwrap(),
            bytes
        );
    }
    assert_eq!(fs::read(&source).unwrap(), original);
    let before = fs::read(&rs).unwrap();
    assert!(!f.native(&source, &rs).status.success());
    assert_eq!(fs::read(&rs).unwrap(), before);
}

#[test]
fn v1_migration_preserves_identity_and_proven_legacy_bytes() {
    let f = Fixture::new();
    let py = f.0.join("legacy-py.sqlite");
    let rs = f.0.join("legacy-rs.sqlite");
    let db = Connection::open(&py).unwrap();
    db.execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
        .unwrap();
    db.execute_batch("ALTER TABLE conversations ADD COLUMN consent INTEGER; INSERT INTO settings VALUES('archive_instance_id','\"same-identity\"'),('default_publication_v3','true'); INSERT INTO segments(id,state,created_at) VALUES('SEG-001','sealed','synthetic');").unwrap();
    let raw = "  legacy Монгол 🦀\r\n ";
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(raw).unwrap()));
    let title = format!("SEG-001-r1-{}.md", &digest[..16]);
    db.execute("INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES('SEG-001',1,?1,'uploading'),('SEG-001',2,'SEG-001-r2-0000000000000000.md','pending')", [&title]).unwrap();
    db.close().unwrap();
    fs::copy(&py, &rs).unwrap();
    fs::set_permissions(&rs, fs::Permissions::from_mode(0o600)).unwrap();
    fs::create_dir(f.0.join("sync")).unwrap();
    fs::write(f.0.join("sync").join(&title), raw).unwrap();
    let oracle = f.python(
        "import sys; from ai_memory.store import Store; Store(sys.argv[1],existing=True).close()",
        &[&py],
    );
    assert!(
        oracle.status.success(),
        "{}",
        String::from_utf8_lossy(&oracle.stderr)
    );
    memory_rust_catalog::init_archive::migrate_private_archive(&rs).unwrap();
    for path in [&py, &rs] {
        let db = Connection::open(path).unwrap();
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
        assert_eq!(
            db.query_row(
                "SELECT value FROM settings WHERE key='archive_instance_id'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "\"same-identity\""
        );
        assert_eq!(
            db.query_row("SELECT snapshot FROM legacy_job_snapshots", [], |r| r
                .get::<_, Vec<u8>>(0))
                .unwrap(),
            raw.as_bytes()
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM legacy_job_snapshots", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM sync_jobs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }
    let prior = fs::read_dir(&f.0)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("legacy-rs.sqlite.pre-v2-")
        })
        .unwrap();
    let db = Connection::open(prior).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn frozen_v1_reconstructs_without_external_files() {
    let f = Fixture::new();
    let py = f.0.join("py.sqlite");
    let rs = f.0.join("rs.sqlite");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/archive-v1-recovery.json");
    let result = f.python(r#"
import sys, json, sqlite3
from ai_memory.store import SCHEMA
fixture = json.load(open(sys.argv[2]))
with sqlite3.connect(sys.argv[1]) as db:
    db.executescript(SCHEMA)
    db.execute("ALTER TABLE conversations ADD COLUMN consent INTEGER NOT NULL DEFAULT 1")
    for table in ("conversations","messages","segments","segment_messages","segment_metadata","sync_jobs","checkpoints"):
        for row in fixture["rows"][table]:
            db.execute(f"INSERT INTO {table} ({','.join(row)}) VALUES ({','.join('?' for _ in row)})", tuple(row.values()))
"#, &[&py,&fixture]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    fs::copy(&py, &rs).unwrap();
    fs::set_permissions(&rs, fs::Permissions::from_mode(0o600)).unwrap();
    let result = f.python(
        "import sys; from ai_memory.store import Store; Store(sys.argv[1],existing=True).close()",
        &[&py],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    memory_rust_catalog::init_archive::migrate_private_archive(&rs).unwrap();
    let read = |p: &Path| {
        let db = Connection::open(p).unwrap();
        db.query_row("SELECT snapshot FROM legacy_job_snapshots", [], |r| {
            r.get::<_, Vec<u8>>(0)
        })
        .unwrap()
    };
    let expected = read(&py);
    assert_eq!(read(&rs), expected);
    let frozen: serde_json::Value = serde_json::from_slice(&fs::read(fixture).unwrap()).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(expected)),
        frozen["snapshot_sha256"].as_str().unwrap()
    );
}

#[test]
fn partial_v2_migration_rolls_back_failed_ddl() {
    let f = Fixture::new();
    let py = f.0.join("py.sqlite");
    let rs = f.0.join("rs.sqlite");
    let db = Connection::open(&py).unwrap();
    db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    db.execute_batch("ALTER TABLE conversations ADD COLUMN consent INTEGER; CREATE INDEX consent_index ON conversations(consent); PRAGMA user_version=2;").unwrap();
    db.close().unwrap();
    fs::copy(&py, &rs).unwrap();
    fs::set_permissions(&rs, fs::Permissions::from_mode(0o600)).unwrap();
    let original = fs::read(&rs).unwrap();
    let result = f.python(
        "import sys; from ai_memory.store import Store; Store(sys.argv[1],existing=True).close()",
        &[&py],
    );
    assert!(!result.status.success());
    assert!(memory_rust_catalog::init_archive::migrate_private_archive(&rs).is_err());
    assert_eq!(fs::read(&rs).unwrap(), original);
    for p in [&py, &rs] {
        let db = Connection::open(p).unwrap();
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
    }
}

#[test]
fn partial_v2_restore_rejects_missing_pending_bytes_without_publication() {
    let f = Fixture::new();
    let source = f.0.join("source.sqlite");
    let db = Connection::open(&source).unwrap();
    db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    db.execute_batch("PRAGMA user_version=2; INSERT INTO segments(id,state,created_at) VALUES('SEG-1','sealed','synthetic'); INSERT INTO sync_jobs(segment_id,revision,title) VALUES('SEG-1',1,'SEG-1-r1-0000000000000000.md');").unwrap();
    db.close().unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    let original = fs::read(&source).unwrap();
    let py = f.0.join("py.sqlite");
    let rs = f.0.join("rs.sqlite");
    let oracle=f.python("import sys; from ai_memory.archive_files import restore_archive; restore_archive(sys.argv[2],sys.argv[1])",&[&source,&py]);
    assert!(!oracle.status.success());
    assert!(!f.native(&source, &rs).status.success());
    for p in [
        "py.sqlite",
        "rs.sqlite",
        "py.sqlite.files",
        "rs.sqlite.files",
    ] {
        assert!(!f.0.join(p).exists());
    }
    assert_eq!(fs::read(&source).unwrap(), original);
}
