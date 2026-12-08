//! End-to-end stdio parity for explicitly detached, synthetic Memory fixtures.

use rusqlite::Connection;
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const ALLOWED: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";
const DISCOVER: &[u8] = br#"{"op":"discover"}"#;
const INSTANCE_CHANGED: &str = r#"{"error":"archive_changed"}"#;
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = loop {
            let dir = std::env::temp_dir().join(format!(
                "memory-native-discovery-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("{error}"),
            }
        };
        let db = dir.join("archive # % ?.sqlite");
        let connection = Connection::open(&db).unwrap();
        connection.execute_batch(SCHEMA).unwrap();
        let fixture = Self { dir, db };
        drop(connection);
        fixture.set_id(Some(r#""allowed""#));
        fixture
    }

    fn set_id(&self, data: Option<&str>) {
        let connection = Connection::open(&self.db).unwrap();
        connection
            .execute("DELETE FROM settings WHERE key='archive_instance_id'", [])
            .unwrap();
        if let Some(data) = data {
            connection
                .execute(
                    "INSERT INTO settings(key,value) VALUES('archive_instance_id',?1)",
                    [data],
                )
                .unwrap();
        }
    }

    fn names(&self) -> Vec<std::ffi::OsString> {
        let mut names = fs::read_dir(&self.dir)
            .unwrap()
            .map(|result| result.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn frame(body: &[u8]) -> Vec<u8> {
    [&u32::try_from(body.len()).unwrap().to_ne_bytes()[..], body].concat()
}

fn run(path: &Path, expected: &str, origin: &str, input: &[u8]) -> String {
    run_mode("--detached-snapshot", path, expected, origin, input)
}

fn run_mode(mode: &str, path: &Path, expected: &str, origin: &str, input: &[u8]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_memory-rust-native-discovery"))
        .arg(mode)
        .arg(path)
        .args([expected, ALLOWED, origin])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(error) = child.stdin.take().unwrap().write_all(input) {
        // A denied origin must not read the pipe and may exit before the
        // synthetic sender writes. The framed denial is still required.
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert_ne!(origin, ALLOWED);
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stderr, b"");
    let (len, content) = output.stdout.split_at(4);
    assert_eq!(
        u32::from_ne_bytes(len.try_into().unwrap()) as usize,
        content.len()
    );
    String::from_utf8(content.to_vec()).unwrap()
}

#[test]
fn exact_python_reply_with_unicode_and_no_archive_changes() {
    let fixture = Fixture::new();
    let id = "archive™😀\u{7f}";
    fixture.set_id(Some(&serde_json::to_string(id).unwrap()));
    let before = fs::read(&fixture.db).unwrap();
    let expected_names = vec![fixture.db.file_name().unwrap().to_owned()];
    assert_eq!(fixture.names(), expected_names);

    assert_eq!(
        run(&fixture.db, id, ALLOWED, &frame(DISCOVER)),
        r#"{"status":"ok","service":"ai-memory","schema":2,"archive_instance_id":"archive\u2122\ud83d\ude00\u007f"}"#
    );

    assert_eq!(fs::read(&fixture.db).unwrap(), before);
    assert_eq!(fixture.names(), expected_names);
}

#[test]
fn identity_and_wire_errors_fail_closed_without_sidecars() {
    let fixture = Fixture::new();
    assert_eq!(
        run(&fixture.db, "replaced", ALLOWED, &frame(DISCOVER)),
        INSTANCE_CHANGED
    );
    assert_eq!(
        run(&fixture.db, "allowed", "wrong", &[0, 0]),
        r#"{"error":"unauthorized"}"#
    );
    assert_eq!(
        run(
            &fixture.db,
            "allowed",
            ALLOWED,
            &frame(br#"{"op":"check"}"#)
        ),
        r#"{"error":"invalid_payload"}"#
    );
    assert_eq!(
        run(&fixture.db, "allowed", ALLOWED, &[0, 0]),
        r#"{"error":"invalid_payload"}"#
    );
    for invalid in [None, Some("145"), Some("bad-json"), Some("null")] {
        fixture.set_id(invalid);
        assert_eq!(
            run(&fixture.db, "allowed", ALLOWED, &frame(DISCOVER)),
            INSTANCE_CHANGED
        );
    }
    assert_eq!(fixture.names(), vec![fixture.db.file_name().unwrap()]);
}

#[test]
fn refuses_active_wal_symlink_and_nonexistent_database_without_creating_files() {
    let fixture = Fixture::new();
    #[cfg(unix)]
    {
        let alias = fixture.dir.join("alias.sqlite");
        std::os::unix::fs::symlink(&fixture.db, &alias).unwrap();
        assert_eq!(
            run(&alias, "allowed", ALLOWED, &frame(DISCOVER)),
            INSTANCE_CHANGED
        );
        fs::remove_file(alias).unwrap();
    }
    let missing = fixture.dir.join("absent.sqlite");
    assert_eq!(
        run(&missing, "allowed", ALLOWED, &frame(DISCOVER)),
        INSTANCE_CHANGED
    );
    let writer = Connection::open(&fixture.db).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; UPDATE settings SET value='\"new\"' WHERE key='archive_instance_id';")
        .unwrap();
    let names = fixture.names();
    let before: Vec<_> = names
        .iter()
        .map(|name| fs::read(fixture.dir.join(name)).unwrap())
        .collect();
    // Even the correct latest identity is refused for a live WAL archive.
    assert_eq!(
        run(&fixture.db, "new", ALLOWED, &frame(DISCOVER)),
        INSTANCE_CHANGED
    );
    assert_eq!(fixture.names(), names);
    for (name, bytes) in names.iter().zip(before) {
        assert_eq!(fs::read(fixture.dir.join(name)).unwrap(), bytes);
    }
}

#[test]
fn paired_check_uses_the_current_wire_and_never_enters_ingest() {
    let fixture = Fixture::new();
    let before = fs::read(&fixture.db).unwrap();
    let run_check = |expected, origin, body| {
        run_mode(
            "--detached-check",
            &fixture.db,
            expected,
            origin,
            &frame(body),
        )
    };
    let success =
        r#"{"status":"ok","service":"ai-memory","schema":2,"archive_instance_id":"allowed"}"#;
    let packet = br#"{"op":"check","archive_instance_id":"allowed"}"#;
    assert_eq!(run_check("allowed", ALLOWED, packet), success);
    assert_eq!(
        run_check(
            "allowed",
            ALLOWED,
            br#"{"op":"check","archive_instance_id":"allowed","metadata":{}}"#
        ),
        success
    );
    assert_eq!(run_check("replaced", ALLOWED, packet), INSTANCE_CHANGED);
    assert_eq!(run_check("allowed", ALLOWED, b"null"), INSTANCE_CHANGED);
    assert_eq!(run_check("allowed", ALLOWED, b"{}"), INSTANCE_CHANGED);
    assert_eq!(
        run_check(
            "allowed",
            ALLOWED,
            br#"{"op":"check","archive_instance_id":123}"#
        ),
        INSTANCE_CHANGED
    );
    for denied in [
        br#"{"op":"discover","archive_instance_id":"allowed"}"#.as_slice(),
        br#"{"op":"ingest","archive_instance_id":"allowed","conversations":[]}"#,
        br#"{"archive_instance_id":"allowed","conversations":[]}"#,
    ] {
        assert_eq!(
            run_check("allowed", ALLOWED, denied),
            r#"{"error":"invalid_payload"}"#
        );
    }
    assert_eq!(
        run_check("allowed", "wrong", b"{"),
        r#"{"error":"unauthorized"}"#
    );
    assert_eq!(
        run_check("allowed", ALLOWED, b"{"),
        r#"{"error":"invalid_payload"}"#
    );
    assert_eq!(fs::read(&fixture.db).unwrap(), before);
    assert_eq!(fixture.names(), vec![fixture.db.file_name().unwrap()]);
    fixture.set_id(Some(r#""replaced""#));
    assert_eq!(run_check("allowed", ALLOWED, packet), INSTANCE_CHANGED);
    assert_eq!(
        run_check(
            "allowed",
            ALLOWED,
            br#"{"op":"discover","archive_instance_id":"allowed"}"#
        ),
        INSTANCE_CHANGED,
        "the paired Python host checks stored identity before rejecting discover"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn browser_read_sees_committed_wal_identity_retaining_lease() {
    use std::os::unix::fs::PermissionsExt as _;

    // The production guard intentionally excludes privileged owners.
    let uid = fs::read_to_string("/proc/self/status").unwrap();
    if uid
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|text| text.split_whitespace().nth(1))
        == Some("0")
    {
        return;
    }
    let fixture = Fixture::new();
    fs::set_permissions(&fixture.dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&fixture.db, fs::Permissions::from_mode(0o600)).unwrap();
    let writer = Connection::open(&fixture.db).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer
        .execute_batch("UPDATE settings SET value='\"new\"' WHERE key='archive_instance_id';")
        .unwrap();

    let wal = PathBuf::from(format!("{}-wal", fixture.db.display()));
    let read = |mode, expected, origin, bytes: &[u8]| {
        run_mode(mode, &fixture.db, expected, origin, &frame(bytes))
    };
    let discover = "--browser-lease-discover";
    let check = "--browser-lease-check";
    let expected =
        r#"{"status":"ok","service":"ai-memory","schema":2,"archive_instance_id":"new"}"#;
    let check_packet = br#"{"op":"check","archive_instance_id":"new"}"#;
    assert!(fs::metadata(&wal).unwrap().len() > 32);
    let before_wal = fs::read(&wal).unwrap();
    let before_db = fs::read(&fixture.db).unwrap();
    assert_eq!(
        read(discover, "allowed", ALLOWED, DISCOVER),
        INSTANCE_CHANGED
    );
    assert_eq!(read(discover, "new", ALLOWED, DISCOVER), expected);
    assert_eq!(read(check, "new", ALLOWED, check_packet), expected);
    assert_eq!(
        read(check, "new", "another-origin", b"{"),
        r#"{"error":"unauthorized"}"#
    );
    let capture = "--browser-lease-capture";
    let capture_packet = br#"{ "archive_instance_id":"new","adapter":"gemini","source":"gemini-web","conversations":[] } "#;
    let invalid_capture_packet = br#"{"archive_instance_id":"new","adapter":"unsupported"}"#;
    let malformed_for_previous = br#"{"archive_instance_id":"allowed","adapter":"unsupported"}"#;
    use sha2::{Digest as _, Sha256};
    assert_eq!(
        read(capture, "new", ALLOWED, capture_packet),
        format!(
            r#"{{"capture":"admitted","sha256":"{:x}"}}"#,
            Sha256::digest(capture_packet)
        )
    );
    assert_eq!(
        read(capture, "new", ALLOWED, invalid_capture_packet),
        r#"{"error":"invalid_payload"}"#
    );
    assert_eq!(
        read(capture, "allowed", ALLOWED, malformed_for_previous),
        INSTANCE_CHANGED
    );
    assert_eq!(
        read(capture, "new", "another-origin", capture_packet),
        r#"{"error":"unauthorized"}"#
    );
    assert_eq!(fs::read(&wal).unwrap(), before_wal);
    assert_eq!(fs::read(&fixture.db).unwrap(), before_db);

    writer
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    assert_eq!(fs::metadata(&wal).unwrap().len(), 0);
    assert_eq!(read(check, "new", ALLOWED, check_packet), expected);
    assert_eq!(fs::metadata(&wal).unwrap().len(), 0);
}
