use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const ORACLE: &str = include_str!("fixtures/import_writer_oracle.json");
const MAX_PACKET: usize = 16 * 1024 * 1024;
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Stage(PathBuf);
impl Stage {
    fn create() -> Self {
        let dir = loop {
            let dir = std::env::temp_dir().join(format!(
                ".memory-detached-import-wire-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("creating synthetic test stage failed: {error}"),
            }
        };
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let dir = dir.canonicalize().unwrap();
        let stage = Self(dir);
        let db = Connection::open(stage.path()).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        drop(db);
        fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o600)).unwrap();
        stage
    }
    fn path(&self) -> PathBuf {
        self.0.join("archive.sqlite")
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn fixture() -> Value {
    serde_json::from_str(ORACLE).unwrap()
}
fn packet() -> Value {
    json!({"protocol_version":1,"conversations":fixture()["input"]})
}
fn run(path: &Path, data: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_memory-rust-detached-import"))
        .arg("--staged-copy")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Rejected oversized packets may terminate while pipe has unread data.
    if let Err(error) = child.stdin.take().unwrap().write_all(data) {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    child.wait_with_output().unwrap()
}
fn rejects(path: &Path, input: &[u8], code: &str) {
    let result = run(path, input);
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert_eq!(
        String::from_utf8(result.stderr).unwrap(),
        format!("{code}\n")
    );
}
fn rows(c: &Connection, sql: &str) -> Value {
    let mut s = c.prepare(sql).unwrap();
    let width = s.column_count();
    let r = s
        .query_map([], |r| {
            (0..width)
                .map(|i| {
                    Ok(match r.get_ref(i)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Text(x) => json!(std::str::from_utf8(x).unwrap()),
                        ValueRef::Integer(x) => json!(x),
                        _ => panic!("unexpected type in Python parity fixture"),
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap();
    json!(r.map(Result::unwrap).collect::<Vec<_>>())
}
fn dump(path: &Path) -> Value {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    json!({
      "conversations":rows(&c,"SELECT * FROM conversations ORDER BY id"),
      "messages":rows(&c,"SELECT * FROM messages ORDER BY conversation_id, sequence"),
      "checkpoints":rows(&c,"SELECT * FROM checkpoints ORDER BY key"),
    })
}
fn success(result: Output, counts: (usize, usize)) {
    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap(),
        json!({"protocol_version":1,"inserted":counts.0,"exact_replays":counts.1})
    );
}

#[test]
fn imports_over_bounded_stdio_and_preserves_python_rows_without_exposing_data() {
    let stage = Stage::create();
    let path = stage.path();
    let ino = path.metadata().unwrap().ino();
    let request = serde_json::to_vec(&packet()).unwrap();
    success(run(&path, &request), (2, 0));
    assert_eq!(dump(&path), fixture()["expected"]);
    let bytes = fs::read(&path).unwrap();
    success(run(&path, &request), (0, 2));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(path.metadata().unwrap().ino(), ino);
    assert_eq!(fs::read_dir(&stage.0).unwrap().count(), 1);
}

#[test]
fn malformed_oversized_and_unsupported_packets_do_not_touch_stage() {
    let stage = Stage::create();
    let path = stage.path();
    let before = fs::read(&path).unwrap();
    for wire in [
        br#"{"protocol_version":1,"conversations":[],"destination":"private"}"#.as_slice(),
        br#"{"protocol_version":2,"conversations":[]}"#.as_slice(),
        br#"{"protocol_version":1,"conversations":[]}{ }"#.as_slice(),
        br#"{"protocol_version":1,"conversations":"private-string"}"#.as_slice(),
        br#"{"protocol_version":1,"conversations":[{"account":"private-input"}]}"#.as_slice(),
    ] {
        rejects(&path, wire, "invalid_input");
    }
    let mut unsupported = packet();
    unsupported["conversations"][0]["platform"] = json!("codex");
    rejects(
        &path,
        &serde_json::to_vec(&unsupported).unwrap(),
        "unsupported_input",
    );
    let mut all_empty =
        serde_json::to_vec(&json!({"protocol_version":1,"conversations":[]})).unwrap();
    all_empty.resize(MAX_PACKET, b' ');
    success(run(&path, &all_empty), (0, 0));
    all_empty.push(b' ');
    rejects(&path, &all_empty, "packet_too_large");
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(&stage.0).unwrap().count(), 1);
}

#[test]
fn rejects_unsafe_modes_sidecars_links_and_unstaged_name() {
    let stage = Stage::create();
    let path = stage.path();
    let wire = serde_json::to_vec(&packet()).unwrap();
    let before = fs::read(&path).unwrap();
    let parent_alias = stage.0.parent().unwrap().join(format!(
        ".memory-detached-import-alias-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    symlink(&stage.0, &parent_alias).unwrap();
    rejects(&parent_alias.join("archive.sqlite"), &wire, "unsafe_stage");
    fs::remove_file(&parent_alias).unwrap();
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = stage.0.join(format!("archive.sqlite{suffix}"));
        fs::write(&sidecar, b"untouched").unwrap();
        rejects(&path, &wire, "unsafe_stage");
        assert_eq!(fs::read(&sidecar).unwrap(), b"untouched");
        fs::remove_file(&sidecar).unwrap();
    }
    fs::set_permissions(&stage.0, fs::Permissions::from_mode(0o755)).unwrap();
    rejects(&path, &wire, "unsafe_stage");
    fs::set_permissions(&stage.0, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    rejects(&path, &wire, "unsafe_stage");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let link = stage.0.join("another.sqlite");
    fs::hard_link(&path, &link).unwrap();
    rejects(&path, &wire, "unsafe_stage");
    rejects(&link, &wire, "unsafe_stage");
    fs::remove_file(&link).unwrap();
    fs::rename(&path, &link).unwrap();
    symlink(&link, &path).unwrap();
    rejects(&path, &wire, "unsafe_stage");
    fs::remove_file(&path).unwrap();
    fs::rename(&link, &path).unwrap();
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn rolls_back_staged_packet_and_does_not_report_uncertain_commit_as_success() {
    let stage = Stage::create();
    let f = fixture();
    let path = stage.path();
    let initial = json!({"protocol_version":1,"conversations":[f["input"][0]]});
    success(run(&path, &serde_json::to_vec(&initial).unwrap()), (1, 0));
    let before = dump(&path);
    let mut conflicting = f["input"][0].clone();
    conflicting["messages"][0]["text"] = json!("private tied edit");
    let wire = serde_json::to_vec(
        &json!({"protocol_version":1,"conversations":[f["input"][1],conflicting]}),
    )
    .unwrap();
    rejects(&path, &wire, "requires_reconciliation");
    assert_eq!(dump(&path), before);
    let pin = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    pin.execute_batch("BEGIN; SELECT count(*) FROM main.conversations;")
        .unwrap();
    let added = json!({"protocol_version":1,"conversations":[f["input"][1]]});
    rejects(
        &path,
        &serde_json::to_vec(&added).unwrap(),
        "commit_unconfirmed",
    );
    pin.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(dump(&path), before);
    assert_eq!(fs::read_dir(&stage.0).unwrap().count(), 1);
}
