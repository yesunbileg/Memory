//! The explicit native client must fail closed without a reviewed peer.
#![cfg(target_os = "linux")]

use std::{fs, path::PathBuf, process::Command};

#[test]
fn explicit_metadata_command_refuses_unverified_endpoint_and_invalid_args() {
    let uid = rustix::process::geteuid().as_raw().to_string();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".local-test");
    let dir = root.join(format!("metadata-client-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir(&dir).unwrap();
    let socket = dir.join("not-a-socket");
    fs::write(&socket, b"synthetic sentinel").unwrap();
    let binary = env!("CARGO_BIN_EXE_memory-rust-browser-writer");
    let run = |id: &str, chat: &str, extra: bool| {
        let mut cmd = Command::new(binary);
        cmd.arg("--read-metadata")
            .arg(&socket)
            .args([uid.as_str(), id, chat]);
        if extra {
            cmd.arg("unexpected");
        }
        cmd.output().unwrap()
    };
    for (id, chat, extra) in [
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "synthetic", false),
        ("invalid", "synthetic", false),
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "", false),
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "synthetic", true),
    ] {
        let out = run(id, chat, extra);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(
            err,
            if extra {
                "usage: memory-rust-browser-writer --read-metadata SOCKET SERVICE_UID ARCHIVE_ID CHAT_ID\n"
            } else {
                "isolated_writer_unverified\n"
            }
        );
        assert_eq!(fs::read(&socket).unwrap(), b"synthetic sentinel");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_bound_read_service_refuses_same_uid_without_creating_socket_or_mutating_archive() {
    use rusqlite::Connection;
    use std::os::unix::fs::PermissionsExt;
    let uid = rustix::process::geteuid().as_raw().to_string();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".local-test");
    fs::create_dir_all(&root).unwrap();
    let dir = root.join(format!("bound-read-executable-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let archive = dir.join("archive");
    fs::create_dir(&archive).unwrap();
    fs::set_permissions(&archive, fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = dir.join("runtime");
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o711)).unwrap();
    let socket = runtime.join("writer.sock");
    let db_path = archive.join("archive.sqlite");
    let db = Connection::open(&db_path).unwrap();
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600)).unwrap();
    db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; INSERT INTO settings VALUES ('archive_instance_id','\"0123456789abcdef0123456789abcdef\"'), ('notebook_id','\"synthetic-bound\"'),('tui_auto_sync','false');").unwrap();
    let before = ["archive.sqlite", "archive.sqlite-wal", "archive.sqlite-shm"]
        .map(|name| fs::read(archive.join(name)).unwrap());
    let binary = env!("CARGO_BIN_EXE_memory-rust-browser-writer");
    for op in ["--preprovisioned", "--preprovisioned-bound-read"] {
        let mut cmd = Command::new(binary);
        cmd.arg(op).arg(&archive).arg(&socket).arg(&uid);
        if op == "--preprovisioned-bound-read" {
            cmd.arg("0123456789abcdef0123456789abcdef");
        }
        let result = cmd.output().unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
        assert_eq!(
            String::from_utf8(result.stderr).unwrap(),
            if op == "--preprovisioned" {
                "writer_start_refused\n"
            } else {
                "bound_read_start_refused\n"
            }
        );
        assert!(!socket.exists());
        assert_eq!(
            ["archive.sqlite", "archive.sqlite-wal", "archive.sqlite-shm"]
                .map(|name| fs::read(archive.join(name)).unwrap()),
            before
        );
    }
    drop(db);
    fs::remove_dir_all(dir).unwrap();
}
