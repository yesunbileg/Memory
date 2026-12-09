#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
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
fn oracle(root: &Path, source: &Path) -> Value {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let output = Command::new(repo.join(".venv/bin/python"))
        .args(["-c", "import json,sys; from pathlib import Path; from ai_memory.collectors import collect; print(json.dumps(collect('codex', Path(sys.argv[1])), ensure_ascii=False))"])
        .arg(source).env("HOME", root).env("XDG_CONFIG_HOME", root).env("XDG_DATA_HOME", root).env("XDG_CACHE_HOME", root)
        .env("PYTHONPATH", repo.join("src")).env("PYTHONDONTWRITEBYTECODE", "1").output().unwrap();
    assert!(
        output.status.success(),
        "oracle: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn native(source: &Path) -> Value {
    let meta = fs::metadata(source).unwrap();
    let ns = |sec: i64, nanos: i64| sec * 1_000_000_000 + nanos;
    let stamp = json!([
        source.file_name().unwrap().to_str().unwrap(),
        [
            source.to_str().unwrap(),
            meta.ino(),
            meta.size(),
            ns(meta.mtime(), meta.mtime_nsec()),
            ns(meta.ctime(), meta.ctime_nsec())
        ]
    ]);
    let stamp = serde_json::to_string(&stamp).unwrap().replace(",", ", ");
    let digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let request = json!({"version":1,"source":source,"fingerprint":digest(stamp.as_bytes()),"content_sha256":digest(&fs::read(source).unwrap())});
    let mut fd =
        File::from(memfd_create("memory-codex-decode-packet", MemfdFlags::ALLOW_SEALING).unwrap());
    fd.write_all(&serde_json::to_vec(&request).unwrap())
        .unwrap();
    fcntl_add_seals(
        &fd,
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_memory-rust-codex-first"))
        .args(["--private-codex-decode", &fd.as_raw_fd().to_string()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "native: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    reply["normalized"].clone()
}
#[test]
fn mixed_rollout_visible_bytes_and_append_match_python() {
    let root = Fixture(
        PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(format!(".memory-lane12-parity-{}", std::process::id())),
    );
    fs::create_dir(&root.0).unwrap();
    fs::set_permissions(&root.0, fs::Permissions::from_mode(0o700)).unwrap();
    let source = root.0.join("rollout.jsonl");
    let event = |second: u8, kind: &str, payload: Value| json!({"timestamp":format!("2026-01-01T00:00:{second:02}Z"), "type":kind, "payload":payload});
    let records = vec![
        event(
            0,
            "session_meta",
            json!({"meta":{"id":"s1","timestamp":"2026-01-01T00:00:00Z","cwd":"/synthetic/work","source":"cli"},"git":{"branch":"test"}}),
        ),
        event(
            1,
            "turn_context",
            json!({"model":"fake-model","cwd":"/synthetic/work","approval_policy":"never"}),
        ),
        event(
            2,
            "response_item",
            json!({"type":"message","role":"user","id":"u1","content":[{"type":"input_text","text":"Монгол\r\n🌱"},{"type":"input_image","image_url":"synthetic"},{"type":"input_text","text":"ignored","synthetic":true},{"type":"text","text":" end"}]}),
        ),
        event(
            3,
            "response_item",
            json!({"type":"reasoning","id":"private","summary":[{"type":"summary_text","text":"private synthetic"}]}),
        ),
        event(
            4,
            "response_item",
            json!({"type":"function_call","call_id":"c1","name":"fake","arguments":"{}"}),
        ),
        event(
            5,
            "response_item",
            json!({"type":"function_call_output","call_id":"c1","output":"private synthetic tool result"}),
        ),
        event(6, "event_msg", json!({"type":"token_count","info":null})),
        event(
            7,
            "response_item",
            json!({"type":"message","role":"assistant","id":"hidden","channel":"analysis","content":[{"type":"output_text","text":"private synthetic analysis"}]}),
        ),
        event(
            8,
            "response_item",
            json!({"type":"reasoning","id":"summary","visibility":"ui","summary":[{"type":"summary_text","text":"visible summary"},{"type":"summary_text","text":"hidden summary","visibility":"hidden"}]}),
        ),
        event(
            9,
            "response_item",
            json!({"type":"message","role":"assistant","id":"a1","channel":"commentary","content":[{"type":"output_text","text":" exact progress  "}]}),
        ),
    ];
    let write = |records: &[Value]| {
        let body = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&source, body).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    };
    write(&records);
    let first = oracle(&root.0, &source);
    assert_eq!(first[0]["messages"].as_array().unwrap().len(), 3);
    assert_eq!(native(&source), first);
    assert_eq!(native(&source), first);
    let mut appended = records;
    appended.push(event(10, "response_item", json!({"type":"message","role":"assistant","id":"a2","channel":"final","content":[{"type":"output_text","text":"\nfinal 🌱"}]})));
    write(&appended);
    let second = oracle(&root.0, &source);
    assert_eq!(second[0]["messages"].as_array().unwrap().len(), 4);
    assert_eq!(native(&source), second);
    assert_eq!(native(&source), second);
}
