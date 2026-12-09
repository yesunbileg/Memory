#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    process::Command,
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn configured_sync_does_not_execute_an_interpreter() {
    let root = std::env::temp_dir().join(format!("zf-sync-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let f = Fixture(root);
    let marker = f.0.join("executed");
    let trap = "#!/bin/sh\nprintf 'invoked\\n' >> \"$ZF_MARKER\"\nexit 99\n";
    for name in ["python", "python3"] {
        let path = f.0.join(name);
        fs::write(&path, trap).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    // Model the installed compatibility sibling as well as PATH resolution.
    let shim = f.0.join("ai-memory-python");
    fs::write(&shim, "#!/bin/sh\nexec python \"$@\"\n").unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
    let cli = f.0.join("ai-memory");
    fs::copy(env!("CARGO_BIN_EXE_memory-rust-cli"), &cli).unwrap();
    fs::copy(
        env!("CARGO_BIN_EXE_memory-rust-mcp"),
        f.0.join("memory-rust-mcp"),
    )
    .unwrap();
    let archive = f.0.join("archive.sqlite");
    let db = Connection::open(&archive).unwrap();
    db.execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
        .unwrap();
    db.execute_batch(include_str!(
        "../../src/ai_memory/archive-schema-revisions.sql"
    ))
    .unwrap();
    db.execute_batch("PRAGMA user_version=3; PRAGMA journal_mode=WAL; INSERT INTO settings VALUES('notebook_id','\"synthetic-notebook\"');").unwrap();
    drop(db);
    fs::set_permissions(&archive, fs::Permissions::from_mode(0o600)).unwrap();
    let result = Command::new(&cli)
        .env_clear()
        .env("HOME", &f.0)
        .env("PATH", &f.0)
        .env("ZF_MARKER", &marker)
        .args(["--db"])
        .arg(&archive)
        .arg("sync")
        .output()
        .unwrap();
    assert!(!marker.exists(), "interpreter spawned: {:?}", result);
    assert_eq!(result.status.code(), Some(1), "{:?}", result);
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("native_sync_transport_unavailable"),
        "{:?}",
        result
    );
    // Every assigned source must also remove literal interpreter resolution.
    for (name, source) in [
        (
            "first dispatch",
            include_str!("../src/bin/memory-rust-cli/local_sync_first_dispatch.rs"),
        ),
        (
            "cleanup",
            include_str!("../src/bin/memory-rust-cli/local_sync_cleanup.rs"),
        ),
        (
            "replacement cleanup",
            include_str!("../src/bin/memory-rust-cli/local_sync_replacement_cleanup.rs"),
        ),
        (
            "publication entry",
            include_str!("../src/bin/memory-rust-sync-clock/first_publication_entry.rs"),
        ),
    ] {
        for forbidden in [
            "ai-memory-python",
            "mem-python",
            "python -m ai_memory",
            "python3",
            "Command::new(\"python",
        ] {
            assert!(!source.contains(forbidden), "{name}: {forbidden}");
        }
    }
}
