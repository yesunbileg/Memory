//! Private wire test; only synthetic fixtures from the checked-in Python oracle.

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
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
    db: PathBuf,
    expected: Value,
    id: String,
}

fn protect(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

impl Fixture {
    fn create() -> (Self, Connection) {
        let root = loop {
            let path = std::env::temp_dir().join(format!(
                "memory-private-show-wire-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => break path.canonicalize().unwrap(),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("synthetic fixture unavailable: {e}"),
            }
        };
        let parsed: Value = serde_json::from_str(ORACLE).unwrap();
        let id = parsed["first"].as_str().unwrap().to_owned();
        let fixture = Self {
            db: root.join("synthetic # show.sqlite"),
            expected: parsed["expected"][&id].clone(),
            root,
            id,
        };
        let writer = Connection::open(&fixture.db).unwrap();
        protect(&fixture.db, 0o600);
        writer.execute_batch(SCHEMA).unwrap();
        writer
            .execute_batch(
                "ALTER TABLE conversations ADD COLUMN synthetic_annotation TEXT;
             ALTER TABLE messages ADD COLUMN synthetic_rank INTEGER;
             PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;",
            )
            .unwrap();
        for table in ["conversations", "messages", "checkpoints"] {
            for row in parsed["tables"][table].as_array().unwrap() {
                let values = row.as_object().unwrap();
                let columns: Vec<_> = values.keys().map(String::as_str).collect();
                writer
                    .execute(
                        &format!(
                            "INSERT INTO {table} ({}) VALUES ({})",
                            columns.join(","),
                            vec!["?"; columns.len()].join(",")
                        ),
                        params_from_iter(columns.iter().map(|key| match &values[*key] {
                            Value::Null => SqlValue::Null,
                            Value::Number(n) => SqlValue::Integer(n.as_i64().unwrap()),
                            Value::String(s) => SqlValue::Text(s.clone()),
                            _ => panic!("fixture shape does not match SQLite"),
                        })),
                    )
                    .unwrap();
            }
        }
        (fixture, writer)
    }

    fn protect(&self) {
        protect(&self.db, 0o400);
        protect(&sidecar(&self.db, "-wal"), 0o400);
        protect(&sidecar(&self.db, "-shm"), 0o400);
        protect(&self.root, 0o500);
    }

    fn run(&self, id: &str, path: &Path) -> Output {
        Command::new(env!("CARGO_BIN_EXE_memory-rust-catalog"))
            .args(["--live-show", id, "--archive"])
            .arg(path)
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

fn reject(output: Output, code: &str) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(String::from_utf8(output.stderr).unwrap().trim(), code);
}

fn accept(output: Output) -> Value {
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn private_live_show_reads_exact_oracle_during_uncommitted_writer_and_refreshes_after_commit() {
    let (fixture, mut writer) = Fixture::create();
    let tx = writer.transaction().unwrap();
    tx.execute(
        "UPDATE messages SET text=?1 WHERE conversation_id=?2 AND sequence=1",
        params!["synthetic concurrently edited body", fixture.id],
    )
    .unwrap();
    let main_before = fs::read(&fixture.db).unwrap();
    let wal = sidecar(&fixture.db, "-wal");
    let wal_before = fs::read(&wal).unwrap();
    assert_eq!(
        accept(fixture.run(&fixture.id, &fixture.db)),
        fixture.expected
    );
    assert_eq!(fs::read(&fixture.db).unwrap(), main_before);
    assert_eq!(fs::read(&wal).unwrap(), wal_before);
    tx.commit().unwrap();
    let visible = accept(fixture.run(&fixture.id, &fixture.db));
    assert_eq!(
        visible["messages"][0]["text"],
        "synthetic concurrently edited body"
    );
    assert_eq!(
        visible["snapshot_conflicts"],
        fixture.expected["snapshot_conflicts"]
    );
}

#[test]
fn missing_path_missing_sidecar_symlink_and_unprotected_location_fail_closed() {
    let (fixture, _writer) = Fixture::create();
    protect(&fixture.root, 0o770);
    reject(
        fixture.run(&fixture.id, &fixture.db),
        "live_show_path_unprotected",
    );
    protect(&fixture.root, 0o700);
    let elsewhere = fixture.root.join("synthetic missing.sqlite");
    let missing = fixture.root.join("synthetic no-sidecars.sqlite");
    fs::File::create(&missing).unwrap();
    protect(&missing, 0o400);
    let alias = fixture.root.join("synthetic-alias.sqlite");
    std::os::unix::fs::symlink(&fixture.db, &alias).unwrap();
    fixture.protect();
    reject(fixture.run(&fixture.id, &elsewhere), "archive_unavailable");
    assert!(!elsewhere.exists());
    reject(
        fixture.run(&fixture.id, &missing),
        "live_show_sidecars_required",
    );
    assert!(!sidecar(&missing, "-wal").exists() && !sidecar(&missing, "-shm").exists());
    reject(
        fixture.run(&fixture.id, &alias),
        "live_show_path_unprotected",
    );
}

#[test]
fn missing_chat_unsupported_schema_and_limits_have_no_stdout() {
    let (fixture, writer) = Fixture::create();
    fixture.protect();
    reject(
        fixture.run("synthetic-missing-private-id", &fixture.db),
        "chat_missing",
    );
    writer.execute_batch("PRAGMA user_version=999;").unwrap();
    reject(fixture.run(&fixture.id, &fixture.db), "unsupported_schema");
    writer.execute_batch("PRAGMA user_version=3;").unwrap();
    writer
        .execute(
            "UPDATE messages SET text=?1 WHERE conversation_id=?2 AND sequence=1",
            params!["\0".repeat(3 * 1024 * 1024), fixture.id],
        )
        .unwrap();
    reject(fixture.run(&fixture.id, &fixture.db), "show_too_large");
}

#[test]
fn one_absent_existing_sidecar_is_not_created_by_the_private_reader() {
    let (fixture, _writer) = Fixture::create();
    let shm = sidecar(&fixture.db, "-shm");
    let temporarily_held = fixture.root.join("synthetic-owner-held-shm");
    fs::rename(&shm, &temporarily_held).unwrap();
    reject(
        fixture.run(&fixture.id, &fixture.db),
        "live_show_sidecars_required",
    );
    assert!(!shm.exists());
    assert!(sidecar(&fixture.db, "-wal").exists());
    fs::rename(temporarily_held, shm).unwrap();
}

#[test]
fn public_snapshot_flags_do_not_mix_with_private_wire_arguments() {
    let (fixture, _writer) = Fixture::create();
    let output = Command::new(env!("CARGO_BIN_EXE_memory-rust-catalog"))
        .args(["--live-show", &fixture.id, "--archive"])
        .arg(&fixture.db)
        .args(["--limit", "5"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    reject(output, "invalid_arguments");
}
