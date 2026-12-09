#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, File},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn call(name: &str, verb: &str, request: Value) -> Value {
    let mut fd = File::from(memfd_create(name, MemfdFlags::ALLOW_SEALING).unwrap());
    fd.write_all(&serde_json::to_vec(&request).unwrap())
        .unwrap();
    fcntl_add_seals(
        &fd,
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_memory-rust-codex-first"))
        .args([verb, &fd.as_raw_fd().to_string()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{verb}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn oracle(root: &Path, source: &Path) -> Value {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let python = std::env::var_os("MEMORY_COLLECTOR_ORACLE_PYTHON")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let local = repo.join(".venv/bin/python");
            if local.is_file() {
                local
            } else {
                PathBuf::from("python3")
            }
        });
    let output = Command::new(python)
        .args(["-c", "import json,sys; from pathlib import Path; from ai_memory.collectors import collect; from ai_memory.importer import _fingerprint; root,source=map(Path,sys.argv[1:]); print(json.dumps({'records':collect('opencode',source),'fingerprint':_fingerprint('opencode',root,source,str(source.relative_to(root)),True)},ensure_ascii=False))"])
        .args([root, source])
        .env_clear().env("PATH", std::env::var_os("PATH").unwrap()).env("HOME", root)
        .env("XDG_CONFIG_HOME", root).env("XDG_DATA_HOME", root).env("XDG_CACHE_HOME", root)
        .env("PYTHONPATH", repo.join("src")).env("PYTHONDONTWRITEBYTECODE", "1").output().unwrap();
    assert!(
        output.status.success(),
        "oracle: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn put(path: &Path, value: Value) {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().unwrap())
        .unwrap();
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}
fn scenario(legacy: bool) {
    let path = PathBuf::from(std::env::var_os("HOME").unwrap()).join(format!(
        ".memory-lane12-opencode-{}-{legacy}",
        std::process::id()
    ));
    DirBuilder::new().mode(0o700).create(&path).unwrap();
    let fixture = Fixture(path);
    let root = &fixture.0;
    let base = if legacy {
        root.join("project/global/storage/session")
    } else {
        root.join("storage")
    };
    let source = if legacy {
        base.join("info/ses_1.json")
    } else {
        base.join("session/global/ses_1.json")
    };
    let part_root = if legacy {
        base.join("part/ses_1")
    } else {
        base.join("part")
    };
    put(
        &source,
        json!({"id":"ses_1","title":"Fixture","directory":"/synthetic","projectID":"global","time":{"created":1700000000000u64,"updated":1700000004000u64}}),
    );
    let msg = base.join("message/ses_1/msg_1.json");
    put(
        &msg,
        json!({"id":"msg_1","sessionID":"ses_1","role":"assistant","modelID":"fake-model","time":{"created":1700000001000u64,"updated":1700000002000u64}}),
    );
    let parts = part_root.join("msg_1");
    let part = |id: &str, kind: &str, text: &str, fields: Value| {
        let mut value =
            json!({"id":id,"messageID":"msg_1","sessionID":"ses_1","type":kind,"text":text});
        value
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        put(&parts.join(format!("{id}.json")), value);
    };
    part(
        "prt_01",
        "text",
        "Монгол\r\n",
        json!({"updatedAt":1700000003000u64}),
    );
    part("prt_02", "reasoning", "private fixture", json!({}));
    part("prt_03", "text", "🌱", json!({"synthetic":true}));
    part("prt_04", "text", " end ", json!({}));
    part(
        "prt_05",
        "reasoning",
        "visible summary",
        json!({"visibility":"ui","time":{"updated":1700000003500u64}}),
    );
    part("prt_06", "text", "after", json!({}));
    part("prt_07", "tool", "private tool", json!({"tool":"fake"}));
    let check = || {
        let expected = oracle(root, &source);
        assert_eq!(
            expected["records"][0]["messages"].as_array().unwrap().len(),
            3
        );
        let packet = if legacy {
            json!({"version":31,"source":source,"fingerprint":expected["fingerprint"]})
        } else {
            let witness = call(
                "memory-opencode-witness-packet",
                "--private-opencode-witness",
                json!({"version":1,"source":source,"sqlite_donor":false}),
            );
            assert_eq!(witness["fingerprint"], expected["fingerprint"]);
            json!({"version":1,"source":source,"fingerprint":witness["fingerprint"],"content_sha256":witness["content_sha256"]})
        };
        let actual = call(
            "memory-opencode-decode-packet",
            "--private-opencode-decode",
            packet,
        );
        assert_eq!(actual["normalized"], expected["records"]);
    };
    check();
    check();
    part(
        "prt_06",
        "text",
        "after edit 🌱",
        json!({"updatedAt":1700000004000u64}),
    );
    check();
}

#[test]
fn modern_graph_visible_groups_match_python() {
    scenario(false);
}
#[test]
fn legacy_graph_visible_groups_match_python() {
    scenario(true);
}
