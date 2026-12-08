#![cfg(target_os = "linux")]

use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "memory-backup-verify-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        Self(p.canonicalize().unwrap())
    }

    fn path(&self) -> PathBuf {
        self.0.join("backup.sqlite")
    }

    fn database(&self) -> Connection {
        let db = Connection::open(self.path()).unwrap();
        fs::set_permissions(self.path(), fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        db
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn add_job(db: &Connection, id: i64, body: &[u8], legacy: bool, stage: &str) {
    let segment = format!("SEG-{id:03}");
    let digest = if legacy {
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(std::str::from_utf8(body).unwrap()).unwrap())
        )
    } else {
        format!("{:x}", Sha256::digest(body))
    };
    let title = format!("{segment}-r1-{}.md", &digest[..16]);
    db.execute(
        "INSERT INTO segments(id,state,created_at) VALUES(?1,'sealed','fixture')",
        [&segment],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(?1,?2,1,?3,?4)",
        params![id, segment, title, stage],
    )
    .unwrap();
    if legacy {
        db.execute(
            "INSERT INTO legacy_job_snapshots VALUES(?1,?2,?3)",
            params![id, title, body],
        )
        .unwrap();
    } else {
        db.execute(
            "INSERT INTO outbound_revisions VALUES(?1,1,3,?2,?3)",
            params![segment, digest, body],
        )
        .unwrap();
    }
}

fn run(path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memory-rust-maintenance"))
        .arg("--verify-backup")
        .arg(path)
        .output()
        .unwrap()
}

fn verified(path: &Path) -> serde_json::Value {
    let before = fs::read(path).unwrap();
    let out = run(path);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    assert_eq!(fs::read(path).unwrap(), before);
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn refused(path: &Path) {
    let out = run(path);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
}

fn python_oracle(path: &Path) -> Output {
    // Run the exact production Python validation definitions, without
    // importing unrelated packages or touching a real archive.
    Command::new("python3")
        .args([
            "-I",
            "-c",
            r#"
import ast, hashlib, json, re, sqlite3, sys, types
from pathlib import Path
root = Path(sys.argv[1])
class PublicInputError(Exception): pass
def load(filename, names, namespace):
    tree = ast.parse((root / filename).read_text())
    tree.body = [n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name in names]
    exec(compile(tree, filename, 'exec'), namespace)
store = types.ModuleType('ai_memory.store')
store.__dict__.update(hashlib=hashlib, json=json)
load('store.py', {'digest'}, store.__dict__)
sys.modules['ai_memory'] = types.ModuleType('ai_memory')
sys.modules['ai_memory.store'] = store
ns = dict(re=re, hashlib=hashlib, PublicInputError=PublicInputError, __package__='ai_memory')
load('privacy.py', {'snapshot_sha256'}, ns)
load('archive_files.py', {'_valid_title','_snapshot_text','_snapshots'}, ns)
with sqlite3.connect(Path(sys.argv[2]).as_uri() + '?mode=ro', uri=True) as db:
    db.row_factory = sqlite3.Row
    rows = list(ns['_snapshots'](db))
    legacy = db.execute("""SELECT count(*) FROM sync_jobs j
        LEFT JOIN outbound_revisions o USING(segment_id, revision)
        WHERE o.snapshot IS NULL AND j.stage NOT IN ('done','superseded','cleanup','missing')""").fetchone()[0]
    print(json.dumps(dict(pending_snapshots=len(rows), legacy_snapshots=legacy,
        immutable_snapshots=len(rows)-legacy, recovery_bytes=sum(len(t.encode()) for _,t in rows))))
"#,
        ])
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../src/ai_memory"))
        .arg(path)
        .output()
        .unwrap()
}

#[test]
fn valid_current_and_legacy_match_python_without_mutation() {
    let fixture = Fixture::new();
    let db = fixture.database();
    add_job(&db, 1, "Монгол 🦀\r\n".as_bytes(), false, "pending");
    add_job(
        &db,
        2,
        "legacy \"quoted\" \u{0001}\n".as_bytes(),
        true,
        "uploading",
    );
    for (id, stage) in [
        (3, "done"),
        (4, "superseded"),
        (5, "cleanup"),
        (6, "missing"),
    ] {
        add_job(&db, id, b"ignored", false, stage);
    }
    db.execute(
        "DELETE FROM outbound_revisions WHERE segment_id='SEG-003'",
        [],
    )
    .unwrap();
    drop(db);
    let actual = verified(&fixture.path());
    let oracle = python_oracle(&fixture.path());
    assert!(oracle.status.success(), "{oracle:?}");
    let expected: serde_json::Value = serde_json::from_slice(&oracle.stdout).unwrap();
    for field in [
        "pending_snapshots",
        "immutable_snapshots",
        "legacy_snapshots",
        "recovery_bytes",
    ] {
        assert_eq!(actual[field], expected[field]);
    }
    assert_eq!(actual["schema_version"], 3);
    assert_eq!(actual["integrity_ok"], true);
    assert_eq!(actual["recovery_within_native_restore_limits"], true);
    assert_eq!(actual.as_object().unwrap().len(), 7);
    assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
}

#[test]
fn invalid_pending_snapshots_refused_by_both_implementations() {
    for sql in [
        "DELETE FROM outbound_revisions WHERE segment_id='SEG-001'",
        "UPDATE outbound_revisions SET sha256='bad'",
        "UPDATE sync_jobs SET title='../escape.md' WHERE id=1",
        "UPDATE legacy_job_snapshots SET title='wrong'",
        "UPDATE outbound_revisions SET snapshot=X'FF'",
    ] {
        let fixture = Fixture::new();
        let db = fixture.database();
        add_job(&db, 1, b"current", false, "pending");
        add_job(&db, 2, b"legacy", true, "pending");
        db.execute_batch(sql).unwrap();
        drop(db);
        let before = fs::read(fixture.path()).unwrap();
        refused(&fixture.path());
        assert!(!python_oracle(&fixture.path()).status.success());
        assert_eq!(fs::read(fixture.path()).unwrap(), before);
    }
}

#[test]
fn single_legacy_and_pair_are_supported_but_larger_mixed_is_not() {
    let fixture = Fixture::new();
    let db = fixture.database();
    add_job(&db, 1, "legacy Монгол 🦀\r\n".as_bytes(), true, "pending");
    drop(db);
    let report = verified(&fixture.path());
    assert_eq!(report["legacy_snapshots"], 1);
    assert_eq!(report["recovery_within_native_restore_limits"], true);
    let db = Connection::open(fixture.path()).unwrap();
    add_job(&db, 2, b"current", false, "pending");
    drop(db);
    assert_eq!(
        verified(&fixture.path())["recovery_within_native_restore_limits"],
        true
    );
    let db = Connection::open(fixture.path()).unwrap();
    add_job(&db, 3, b"another current", false, "pending");
    drop(db);
    assert_eq!(
        verified(&fixture.path())["recovery_within_native_restore_limits"],
        false
    );
}

#[test]
fn recovery_limits_are_advisory_and_match_existing_restore_bounds() {
    let fixture = Fixture::new();
    let db = fixture.database();
    for id in 1..=256 {
        add_job(&db, id, b"", false, "pending");
    }
    drop(db);
    assert_eq!(
        verified(&fixture.path())["recovery_within_native_restore_limits"],
        true
    );
    let db = Connection::open(fixture.path()).unwrap();
    add_job(&db, 257, b"", false, "pending");
    drop(db);
    let report = verified(&fixture.path());
    assert_eq!(report["pending_snapshots"], 257);
    assert_eq!(report["recovery_within_native_restore_limits"], false);
}

#[test]
fn unsafe_paths_sidecars_wal_and_foreign_keys_are_refused() {
    let fixture = Fixture::new();
    let db = fixture.database();
    drop(db);
    assert_eq!(verified(&fixture.path())["pending_snapshots"], 0);
    let alias = fixture.0.join("alias");
    symlink(fixture.path(), &alias).unwrap();
    refused(&alias);
    fs::remove_file(&alias).unwrap();
    fs::hard_link(fixture.path(), &alias).unwrap();
    refused(&fixture.path());
    fs::remove_file(&alias).unwrap();
    fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o644)).unwrap();
    refused(&fixture.path());
    fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o600)).unwrap();
    for suffix in ["-wal", "-shm", "-journal"] {
        let side = fixture.0.join(format!("backup.sqlite{suffix}"));
        symlink("missing", &side).unwrap();
        refused(&fixture.path());
        assert!(side.symlink_metadata().unwrap().file_type().is_symlink());
        fs::remove_file(side).unwrap();
    }
    let db = Connection::open(fixture.path()).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; INSERT INTO settings VALUES('fixture','true');")
        .unwrap();
    refused(&fixture.path());
    db.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=OFF;
        INSERT INTO outbound_revisions VALUES('missing',1,3,'bad',X'00');",
    )
    .unwrap();
    drop(db);
    refused(&fixture.path());
}

#[test]
fn malformed_header_and_schema_are_refused() {
    let fixture = Fixture::new();
    let db = fixture.database();
    db.execute_batch("PRAGMA user_version=2;").unwrap();
    drop(db);
    refused(&fixture.path());
    fs::write(fixture.path(), b"not sqlite").unwrap();
    refused(&fixture.path());
}
