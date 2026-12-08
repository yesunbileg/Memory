//! Standalone opt-in shape against a protected synthetic lease only.
#![cfg(target_os = "linux")]

use rusqlite::{Connection, params, params_from_iter, types::Value as SqlValue};
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const ORACLE: &str = include_str!("fixtures/live_show_python_oracle.json");
const PRETTY: &str = include_str!("fixtures/native_show_pretty_oracle.json");
static NEXT: AtomicUsize = AtomicUsize::new(0);

type CatalogResult<T> = Result<T, &'static str>;
#[path = "../src/catalog_views/live_show.rs"]
mod live_show;

struct Fixture {
    root: PathBuf,
    path: PathBuf,
    id: String,
}

fn mode(path: &Path, bits: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
}

fn file_sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

impl Fixture {
    fn open() -> (Self, Connection) {
        Self::open_under(&std::env::temp_dir())
    }

    fn open_under(parent: &Path) -> (Self, Connection) {
        let root = loop {
            let path = parent.join(format!(
                "memory-native-show-opt-in-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => break path.canonicalize().unwrap(),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("synthetic test fixture unavailable: {e}"),
            }
        };
        let oracle: Value = serde_json::from_str(ORACLE).unwrap();
        let result = Self {
            path: root.join("synthetic direct # show.sqlite"),
            root,
            id: oracle["first"].as_str().unwrap().to_owned(),
        };
        let native_alias = result.root.join("ai-memory");
        fs::copy(env!("CARGO_BIN_EXE_memory-rust-cli"), &native_alias).unwrap();
        mode(&native_alias, 0o500);
        let writer = Connection::open(&result.path).unwrap();
        mode(&result.path, 0o600);
        writer.execute_batch(SCHEMA).unwrap();
        writer
            .execute_batch(
                "ALTER TABLE conversations ADD COLUMN synthetic_annotation TEXT;
             ALTER TABLE messages ADD COLUMN synthetic_rank INTEGER;
             PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;",
            )
            .unwrap();
        for table in ["conversations", "messages", "checkpoints"] {
            for row in oracle["tables"][table].as_array().unwrap() {
                let values = row.as_object().unwrap();
                let keys: Vec<_> = values.keys().map(String::as_str).collect();
                let binds = vec!["?"; keys.len()].join(",");
                writer
                    .execute(
                        &format!("INSERT INTO {table} ({}) VALUES ({binds})", keys.join(",")),
                        params_from_iter(keys.iter().map(|key| match &values[*key] {
                            Value::Null => SqlValue::Null,
                            Value::String(s) => SqlValue::Text(s.clone()),
                            Value::Number(n) => SqlValue::Integer(n.as_i64().unwrap()),
                            _ => panic!("fixture shape does not match SQLite"),
                        })),
                    )
                    .unwrap();
            }
        }
        (result, writer)
    }

    fn protect(&self) {
        mode(&self.path, 0o400);
        for suffix in ["-wal", "-shm"] {
            mode(&file_sidecar(&self.path, suffix), 0o400);
        }
        mode(&self.root, 0o500);
    }

    fn run(&self, id: &str, archive: &Path) -> Output {
        Command::new(self.root.join("ai-memory"))
            .arg("--db")
            .arg(archive)
            .args(["show", id])
            .env("PATH", "/synthetic-no-interpreters")
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn shape_and_pretty_output_match_python_on_protected_existing_wal() {
    let (fixture, writer) = Fixture::open();
    fixture.protect();
    let output = fixture.run(&fixture.id, &fixture.path);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), PRETTY);
    writer
        .execute(
            "UPDATE messages SET text=?1 WHERE conversation_id=?2 AND sequence=1",
            params!["synthetic committed via existing owner", fixture.id],
        )
        .unwrap();
    let changed = fixture.run(&fixture.id, &fixture.path);
    assert!(changed.status.success(), "{:?}", changed.stderr);
    let result: Value = serde_json::from_slice(&changed.stdout).unwrap();
    assert_eq!(
        result["messages"][0]["text"],
        "synthetic committed via existing owner"
    );
}

#[test]
fn exact_missing_error_shapes_and_unprotected_normal_wal_refusal() {
    let (fixture, _writer) = Fixture::open();
    let refused = fixture.run(&fixture.id, &fixture.path);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        !String::from_utf8(refused.stdout)
            .unwrap()
            .contains("synthetic raw")
    );
    fixture.protect();
    let absent = fixture.run("synthetic private missing text", &fixture.path);
    assert_eq!(absent.status.code(), Some(1));
    assert!(absent.stderr.is_empty());
    assert_eq!(
        String::from_utf8(absent.stdout).unwrap(),
        "{\"error\": {\"code\": \"invalid_configuration\", \"message\": \"Invalid input or configuration; check the selected archive and command arguments.\"}}\n"
    );
    let path = fixture.root.join("absent.sqlite");
    let absent_db = fixture.run(&fixture.id, &path);
    assert!(!path.exists());
    assert_eq!(absent_db.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(absent_db.stdout).unwrap(),
        "{\n  \"error\": {\n    \"code\": \"archive_not_found\",\n    \"message\": \"Archive does not exist.\"\n  }\n}\n"
    );
    let wrong = Command::new(fixture.root.join("ai-memory"))
        .args([
            "--db",
            "synthetic absent filename",
            "show",
            "synthetic hidden ID",
            "--raw",
        ])
        .output()
        .unwrap();
    assert_eq!(wrong.status.code(), Some(2));
    assert!(wrong.stdout.is_empty());
    let diagnostic = String::from_utf8(wrong.stderr).unwrap();
    assert!(diagnostic.contains("invalid arguments"));
    assert!(!diagnostic.contains("synthetic hidden ID"));
}

#[test]
fn owner_lease_keeps_reads_pinned_and_blocks_backup_publication_after_commit() {
    let (fixture, writer) = Fixture::open();
    let read = live_show::inspect_cli_owner(&fixture.path, false, |tx| {
        writer
            .execute(
                "INSERT INTO settings(key,value) VALUES('synthetic-change','true')",
                [],
            )
            .unwrap();
        let observed: i64 = tx
            .query_row(
                "SELECT count(*) FROM settings WHERE key='synthetic-change'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        Ok(observed)
    });
    assert_eq!(read, Some(Ok(0)));
    let backup = live_show::inspect_cli_owner(&fixture.path, true, |tx| {
        let witnessed: String = tx
            .query_row(
                "SELECT value FROM settings WHERE key='synthetic-change'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(witnessed, "true");
        writer
            .execute(
                "UPDATE settings SET value='false' WHERE key='synthetic-change'",
                [],
            )
            .unwrap();
        Ok(witnessed)
    });
    assert_eq!(backup, Some(Err("live_show_archive_changed")));
    assert_eq!(
        writer
            .query_row(
                "SELECT value FROM settings WHERE key='synthetic-change'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "false"
    );
}

#[test]
fn option_like_values_never_probe_an_archive() {
    let (fixture, _writer) = Fixture::open();
    let output = fixture.run("--help", &fixture.root.join("absent-before-parse.sqlite"));
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid arguments"));
}

#[test]
fn unsafe_nonsticky_ancestor_is_refused_without_output() {
    let ancestor = std::env::temp_dir().join(format!(
        "memory-native-show-untrusted-ancestor-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new().mode(0o700).create(&ancestor).unwrap();
    let (fixture, writer) = Fixture::open_under(&ancestor);
    fixture.protect();
    mode(&ancestor, 0o777);
    let result = fixture.run(&fixture.id, &fixture.path);
    mode(&ancestor, 0o700);
    drop(writer);
    drop(fixture);
    fs::remove_dir(ancestor).unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stdout).contains("native_show_unavailable"));
    assert!(!String::from_utf8_lossy(&result.stdout).contains("synthetic raw"));
}
