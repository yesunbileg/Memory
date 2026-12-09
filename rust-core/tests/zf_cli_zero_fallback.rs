#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "zf-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::copy(
            env!("CARGO_BIN_EXE_memory-rust-cli"),
            root.join("ai-memory"),
        )
        .unwrap();
        for name in [
            "python",
            "python3",
            "ai-memory-python",
            "mem-python",
            "ai-memory-mcp-sdk-bootstrap",
        ] {
            let path = root.join(name);
            fs::write(
                &path,
                "#!/bin/sh\nprintf '%s\\n' \"$0\" >> \"$ZF_MARKER\"\nexit 99\n",
            )
            .unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { root }
    }

    fn run(&self, args: &[&str]) -> Output {
        for attempt in 0..10 {
            match Command::new(self.root.join("ai-memory"))
                .current_dir(&self.root)
                .env_clear()
                .env("PATH", &self.root)
                .env("HOME", &self.root)
                .env("ZF_MARKER", self.root.join("marker"))
                .args(args)
                .stdin(Stdio::null())
                .output()
            {
                Ok(out) => return out,
                Err(e) if e.raw_os_error() == Some(26) && attempt < 9 => {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                Err(e) => panic!("run failed: {e}"),
            }
        }
        unreachable!()
    }

    fn clean(&self, out: &Output) {
        assert!(
            !self.root.join("marker").exists(),
            "interpreter or legacy bootstrap executed: {out:?}"
        );
        assert_ne!(out.status.code(), Some(99));
    }

    fn refused(&self, out: &Output) {
        self.clean(out);
        assert!(!out.status.success(), "{out:?}");
        assert!(
            !out.stderr.is_empty() || !out.stdout.is_empty(),
            "missing diagnostic"
        );
    }

    fn copy(&self, source: &Path, name: &str) {
        fs::copy(source, self.root.join(name)).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn unsupported_cli_does_not_execute_legacy_sibling() {
    let f = Fixture::new();
    f.refused(&f.run(&["unsupported-zf-verb"]));
}

#[test]
fn missing_mcp_helper_fails_closed_without_interpreter() {
    let f = Fixture::new();
    f.refused(&f.run(&["--db", "missing.sqlite", "mcp"]));
}

#[test]
fn native_mcp_rejects_missing_archive_without_interpreter() {
    let f = Fixture::new();
    f.copy(
        Path::new(env!("CARGO_BIN_EXE_memory-rust-mcp")),
        "memory-rust-mcp",
    );
    f.refused(&f.run(&["--db=missing.sqlite", "mcp"]));
}

#[test]
fn canonical_native_sibling_serves_a_local_archive() {
    use std::io::Write;
    let f = Fixture::new();
    f.copy(
        Path::new(env!("CARGO_BIN_EXE_memory-rust-mcp")),
        "memory-rust-mcp",
    );
    let init = f.run(&["--db", "local.sqlite", "init"]);
    f.clean(&init);
    assert!(init.status.success(), "{init:?}");
    let status = f.run(&["--db=local.sqlite", "status"]);
    f.clean(&status);
    assert!(status.status.success(), "{status:?}");
    let mut child = Command::new(f.root.join("ai-memory"))
        .current_dir(&f.root)
        .env_clear()
        .env("PATH", &f.root)
        .env("HOME", &f.root)
        .env("ZF_MARKER", f.root.join("marker"))
        .args(["--db", "~/local.sqlite", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{},\"clientInfo\":{\"name\":\"synthetic\",\"version\":\"1\"}}}\n"
    ).unwrap();
    let out = child.wait_with_output().unwrap();
    f.clean(&out);
    assert!(out.status.success(), "{out:?}");
    let response: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["serverInfo"]["name"], "AI Memory");
}

#[test]
fn executable_script_cannot_impersonate_native_mcp_sibling() {
    let f = Fixture::new();
    f.copy(&f.root.join("python"), "memory-rust-mcp");
    f.refused(&f.run(&["mcp"]));
}

#[test]
fn native_help_is_available_even_without_a_legacy_launcher() {
    let f = Fixture::new();
    fs::remove_file(f.root.join("ai-memory-python")).unwrap();
    for args in [
        ["--help"].as_slice(),
        ["-h"].as_slice(),
        ["--db", "missing.sqlite", "--help"].as_slice(),
        ["--db=missing.sqlite", "-h"].as_slice(),
    ] {
        let out = f.run(args);
        f.clean(&out);
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(out.stdout.starts_with(b"usage: ai-memory "));
        assert!(out.stderr.is_empty());
    }
    assert!(!f.root.join("missing.sqlite").exists());
    assert!(!f.root.join("data").exists());
    f.refused(&f.run(&["unsupported-zf-verb", "--help"]));
}
