#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn result(out: Output) -> (Option<i32>, Vec<u8>, Vec<u8>) {
    (out.status.code(), out.stdout, out.stderr)
}

fn run(mut cmd: Command, home: &Path, cwd: &Path, input: &[u8]) -> Output {
    let path = format!("{}:/usr/bin:/bin", home.join("bin").display());
    let mut child = cmd
        .env_clear()
        .env("HOME", home)
        .env("PATH", path)
        .env("XDG_CONFIG_HOME", home.join("other config"))
        .env("PLUGIN_ROOT", cwd)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch fixture process");
    // Invalid configuration can exit before consuming stdin.
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

#[test]
fn installed_manifest_python_parity() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let plugin = root.join("plugins/ai-memory");
    let home = std::env::temp_dir().join(format!("codex-plugin-manifest-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let _fixture = Fixture(home.clone());
    fs::create_dir(home.join("bin")).unwrap();
    let binary = Path::new(env!("CARGO_BIN_EXE_memory-rust-native-discovery"));
    symlink(binary, home.join("bin/memory-rust-native-discovery")).unwrap();
    let db = home.join("archive fixture.sqlite");
    let cli = home.join("fake archive cli");
    fs::write(&db, b"synthetic archive").unwrap();
    fs::write(
        &cli,
        b"#!/bin/sh\nprintf '%s\\n' \"$@\"\ncat\nprintf 'fixture diagnostic\\n' >&2\nexit 23\n",
    )
    .unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let install = || {
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.arg(root.join("config/install_hooks.py"))
            .arg("--db")
            .arg(&db)
            .arg("--cli")
            .arg(&cli)
            .args(["--account", "synthetic account"]);
        run(cmd, &home, &home, b"")
    };
    assert!(install().status.success());
    let settings = home.join(".config/ai-memory/hooks.json");
    let original = fs::read(&settings).unwrap();
    let inode = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&settings).unwrap());
    assert!(install().status.success());
    assert_eq!(fs::read(&settings).unwrap(), original);
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(&fs::metadata(&settings).unwrap()),
        inode
    );

    let manifest: Value =
        serde_json::from_slice(&fs::read(plugin.join(".codex-plugin/plugin.json")).unwrap())
            .unwrap();
    let hooks: Value = serde_json::from_slice(
        &fs::read(plugin.join(manifest["hooks"].as_str().unwrap())).unwrap(),
    )
    .unwrap();
    let mcp: Value = serde_json::from_slice(
        &fs::read(plugin.join(manifest["mcpServers"].as_str().unwrap())).unwrap(),
    )
    .unwrap();
    let stop = &hooks["hooks"]["Stop"][0]["hooks"][0];
    let server = &mcp["mcpServers"]["ai_memory"];
    assert_eq!(stop["type"], "command");
    assert_eq!(stop["timeout"], 120);
    assert_eq!(server["startup_timeout_sec"], 30);
    assert_eq!(server["tool_timeout_sec"], 240);
    assert_eq!(server["cwd"], ".");
    let oracle = |mode: &str, input: &[u8]| {
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.arg("-I").arg(plugin.join("scripts/run.py")).arg(mode);
        result(run(cmd, &home, &home, input))
    };
    let installed = |mode: &str, input: &[u8]| {
        if mode == "codex" {
            let mut cmd = Command::new("/bin/sh");
            // A host may start a Stop hook from an unrelated working directory.
            cmd.arg("-c").arg(
                stop["command"]
                    .as_str()
                    .unwrap()
                    .replace("${PLUGIN_ROOT}", plugin.to_str().unwrap()),
            );
            result(run(cmd, &home, &home, input))
        } else {
            let mut cmd = Command::new(server["command"].as_str().unwrap());
            for arg in server["args"].as_array().unwrap() {
                cmd.arg(arg.as_str().unwrap());
            }
            result(run(cmd, &home, &plugin, input))
        }
    };
    for (mode, input) in [
        (
            "codex",
            b"{\"hook_event_name\":\"Stop\",\"session_id\":\"synthetic\"}\n".as_slice(),
        ),
        (
            "mcp",
            b"{\"jsonrpc\":\"2.0\",\"method\":\"initialize\",\"id\":1}\n".as_slice(),
        ),
    ] {
        let expected = oracle(mode, input);
        assert_eq!(expected.0, Some(23));
        assert_eq!(installed(mode, input), expected);
        assert_eq!(installed(mode, input), expected);
    }

    // Malformed settings, missing account (MCP intentionally ignores it),
    // missing executable and missing archive must match the old launcher.
    let mut config: Value = serde_json::from_slice(&original).unwrap();
    config.as_object_mut().unwrap().remove("account");
    fs::write(&settings, config.to_string()).unwrap();
    for mode in ["codex", "mcp"] {
        assert_eq!(installed(mode, b"{}"), oracle(mode, b"{}"));
    }
    config["cli"] = json!(home.join("missing executable"));
    fs::write(&settings, config.to_string()).unwrap();
    assert_eq!(installed("mcp", b"{}"), oracle("mcp", b"{}"));
    fs::write(&settings, b"{broken").unwrap();
    for mode in ["codex", "mcp"] {
        let expected = oracle(mode, b"{}");
        assert_eq!(expected.0, Some(1));
        assert!(expected.1.is_empty());
        assert_eq!(installed(mode, b"{}"), expected);
    }
    fs::write(&settings, &original).unwrap();
    fs::remove_file(&db).unwrap();
    for mode in ["codex", "mcp"] {
        assert_eq!(installed(mode, b"{}"), oracle(mode, b"{}"));
    }
    assert_eq!(fs::read(&settings).unwrap(), original);
    assert_eq!(server["command"], "memory-rust-native-discovery");
    assert_eq!(server["args"], json!(["--codex-plugin-dispatch", "mcp"]));
    assert_eq!(
        stop["command"],
        "memory-rust-native-discovery --codex-plugin-dispatch codex"
    );
}
