#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn legacy_relay_never_runs_supplied_interpreter() {
    let root = std::env::temp_dir().join(format!("zf-mcp-relay-{}", std::process::id()));
    fs::create_dir_all(&root).expect("fixture directory");
    let marker = root.join("spawned");
    let _ = fs::remove_file(&marker);
    for name in ["python", "python3"] {
        let executable = root.join(name);
        fs::write(
            &executable,
            "#!/bin/sh\nprintf invoked > \"$ZF_MCP_MARKER\"\nexit 99\n",
        )
        .expect("poison executable");
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).expect("permissions");
    }
    let output = Command::new(env!("CARGO_BIN_EXE_memory-rust-mcp"))
        .args(["--stdio-relay-v1"])
        .arg(root.join("python"))
        .arg(root.join("missing.sqlite"))
        .env("PATH", &root)
        .env("ZF_MCP_MARKER", &marker)
        .output()
        .expect("MCP process");
    assert!(!output.status.success(), "missing archive must be refused");
    assert!(
        !marker.exists(),
        "legacy relay launched the poisoned interpreter"
    );
    fs::remove_dir_all(root).expect("cleanup");
}

use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    process::{Child, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
    archive: PathBuf,
    marker: PathBuf,
    _owner: Connection,
}

impl Fixture {
    fn new(configured: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "zf-mcp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .expect("fixture");
        let marker = root.join("spawned");
        for name in ["python", "python3"] {
            let path = root.join(name);
            fs::write(
                &path,
                "#!/bin/sh\nprintf invoked > \"$ZF_MCP_MARKER\"\nexit 99\n",
            )
            .expect("poison");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("mode");
        }
        let archive = root.join("archive.sqlite");
        let owner = Connection::open(&archive).expect("archive");
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o600)).expect("archive mode");
        owner
            .execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
            .expect("schema");
        owner
            .execute_batch(include_str!(
                "../../src/ai_memory/archive-schema-revisions.sql"
            ))
            .expect("revisions");
        owner.execute_batch("PRAGMA user_version=3; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;").expect("WAL");
        for (key, value) in [
            ("archive_instance_id", json!("1".repeat(32))),
            ("receipt_key", json!("2".repeat(64))),
        ] {
            owner
                .execute(
                    "INSERT OR REPLACE INTO settings(key,value) VALUES (?1,?2)",
                    rusqlite::params![key, value.to_string()],
                )
                .expect("setting");
        }
        if configured {
            let storage = root.join("storage_state.json");
            fs::write(&storage, "{}").expect("synthetic storage");
            fs::set_permissions(&storage, fs::Permissions::from_mode(0o600)).expect("storage mode");
            for (key, value) in [
                ("notebook_id", json!("synthetic-notebook")),
                ("storage_path", json!(storage)),
            ] {
                owner
                    .execute(
                        "INSERT OR REPLACE INTO settings(key,value) VALUES (?1,?2)",
                        rusqlite::params![key, value.to_string()],
                    )
                    .expect("configured setting");
            }
        }
        Self {
            root,
            archive,
            marker,
            _owner: owner,
        }
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_memory-rust-mcp"));
        cmd.env_clear()
            .env("PATH", &self.root)
            .env("HOME", &self.root)
            .env("NOTEBOOKLM_HOME", &self.root)
            .env("ZF_MCP_MARKER", &self.marker);
        cmd
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn protocol(f: &Fixture, mut cmd: Command, configured: bool) {
    let mut child = ChildGuard(
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("native server"),
    );
    let mut input = child.0.stdin.take().expect("stdin");
    let output = child.0.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel::<Value>();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            let Ok(line) = line else {
                break;
            };
            let packet = serde_json::from_str(&line).expect("JSON-RPC");
            if tx.send(packet).is_err() {
                break;
            }
        }
    });
    let mut send = |packet: Value| {
        writeln!(input, "{packet}").expect("send");
        input.flush().expect("flush");
    };
    let receive = || {
        rx.recv_timeout(Duration::from_secs(10))
            .expect("native response")
    };
    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}),
    );
    let init = receive();
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let list = receive();
    assert_eq!(list["id"], 2);
    assert_eq!(list["result"]["tools"].as_array().expect("tools").len(), 3);
    send(
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_status","arguments":{}}}),
    );
    let status = receive();
    assert_eq!(status["id"], 3);
    let content = &status["result"]["structuredContent"];
    assert!(content.is_object(), "{status}");
    if configured {
        assert_eq!(content["notebook"]["connected"], false, "{status}");
        assert_eq!(
            content["notebook"]["error"]["code"], "native_provider_unavailable",
            "{status}"
        );
    }
    send(
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_ask","arguments":{"question":"synthetic"}}}),
    );
    let ask = receive();
    assert_eq!(ask["id"], 4);
    assert_eq!(ask["result"]["isError"], true, "{ask}");
    // The completed request ID may be reused after a cancellation notification.
    send(
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4,"reason":"synthetic"}}),
    );
    send(json!({"jsonrpc":"2.0","id":4,"method":"ping"}));
    assert_eq!(receive(), json!({"jsonrpc":"2.0","id":4,"result":{}}));
    drop(input);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.try_wait().expect("wait") {
            assert!(status.success(), "{status}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "server did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    reader.join().expect("reader");
    assert!(!f.marker.exists(), "poisoned interpreter executed");
}

#[test]
fn ordinary_legacy_relay_serves_native_protocol() {
    let fixture = Fixture::new(false);
    let mut cmd = fixture.command();
    cmd.arg("--stdio-relay-v1")
        .arg(fixture.root.join("python"))
        .arg(&fixture.archive);
    protocol(&fixture, cmd, false);
}
#[test]
fn configured_installed_serves_native_protocol_or_typed_provider_refusal() {
    let fixture = Fixture::new(true);
    let mut probe = fixture.command();
    let result = probe
        .arg("--stdio-configured-installed-probe-v1")
        .arg(&fixture.archive)
        .arg(fixture.root.join("python"))
        .output()
        .expect("probe");
    assert!(result.status.success(), "{result:?}");
    assert!(!fixture.marker.exists());
    let mut cmd = fixture.command();
    cmd.arg("--stdio-configured-installed-v1")
        .arg(&fixture.archive)
        .arg(fixture.root.join("python"));
    protocol(&fixture, cmd, true);
}
