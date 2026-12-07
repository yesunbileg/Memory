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
