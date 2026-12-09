use memory_rust_catalog::{
    codex_plugin::{PluginMode, build_dispatch_plan},
    native_discovery_envelope::admit_discovery,
    native_messaging::{read_frame, validate_origin},
};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn oracle(script: &str, input: &Value) -> Value {
    let project = std::env::var_os("MEMORY_PARITY_PROJECT_ROOT");
    let root = project
        .as_deref()
        .map(Path::new)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap());
    let python = root.join(".venv/bin/python");
    let executable = std::env::var_os("MEMORY_PARITY_PYTHON").unwrap_or_else(|| {
        if python.is_file() {
            python.into_os_string()
        } else {
            "python3".into()
        }
    });
    let mut child = Command::new(executable)
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("PYTHONPATH", root.join("src"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(["-c", script])
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(input).unwrap())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "Python oracle failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn python_origin_and_partial_header_parity() {
    let id = "abcdefghijklmnopabcdefghijklmnop";
    let allowed = format!("chrome-extension://{id}/");
    let origins = [
        allowed.clone(),
        allowed.trim_end_matches('/').to_string(),
        format!("{allowed}/"),
        "https://example.test/".into(),
    ];
    let expected = oracle(
        r#"
import io, json, struct, sys
from types import SimpleNamespace
from ai_memory import native
native._rust_browser_operation = lambda args: {"status":"ok"}
cases = json.load(sys.stdin)
allowed = cases[0]
out = []
for origin in cases:
    args = SimpleNamespace(origin=origin, allowed_origin=allowed, discover=True)
    body = b'{"op":"discover"}'
    out.append(native._handle(args, io.BytesIO(struct.pack("<I",len(body))+body)).get("status") == "ok")
args.origin = allowed
try:
    native._handle(args, io.BytesIO(b'\x01\x00'))
except struct.error:
    out.append(False)
print(json.dumps(out))
"#,
        &json!(origins),
    );
    let got: Vec<_> = origins
        .iter()
        .map(|origin| validate_origin(origin, &[id]).is_ok())
        .chain([read_frame(&mut &b"\x01\x00"[..]).is_ok()])
        .collect();
    assert_eq!(json!(got), expected);
    assert!(admit_discovery(&allowed, &allowed, &mut &b"\x01\x00"[..]).is_err());
}

#[test]
fn python_codex_plan_parity() {
    let cases = json!([
        [{"schema":"ai-memory-hooks-v1","cli":"/synthetic//bin/./ai-memory","db":"/synthetic//db/./archive.sqlite"}, "mcp"],
        [{"schema":"ai-memory-hooks-v1","cli":"/fake/cli","db":"/fake/db","account":123}, "mcp"],
        [{"schema":"ai-memory-hooks-v1","cli":"/fake/cli","db":"/fake/db","account":""}, "codex"],
        [{"schema":"ai-memory-hooks-v1","cli":"/fake/cli","db":"/fake/db","account":123}, "codex"],
        [{"schema":"ai-memory-hooks-v1","cli":"relative","db":"/fake/db"}, "mcp"]
    ]);
    let expected = oracle(
        r#"
import json, runpy, sys
from unittest.mock import patch
from pathlib import Path
from types import SimpleNamespace
module = runpy.run_path("plugins/ai-memory/scripts/run.py")
out = []
for settings, mode in json.load(sys.stdin):
    args = []
    def execv(path, argv):
        if not all(isinstance(v,str) and "\0" not in v for v in argv):
            raise TypeError("invalid argv")
        args.extend(argv)
    module["dispatch"].__globals__["settings_path"] = lambda: SimpleNamespace(read_text=lambda **kw: json.dumps(settings))
    try:
        with patch.object(Path, "is_file", return_value=True), patch("os.execv", execv):
            module["dispatch"](mode)
        out.append(args)
    except (IndexError, KeyError, OSError, TypeError, ValueError):
        out.append(None)
print(json.dumps(out))
"#,
        &cases,
    );
    let got: Vec<_> = cases
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            let mode = PluginMode::parse(case[1].as_str().unwrap()).unwrap();
            match build_dispatch_plan(&case[0].to_string(), mode, |_| true) {
                Ok(plan) => json!(
                    std::iter::once(plan.cli.to_string_lossy().into_owned())
                        .chain(plan.args)
                        .collect::<Vec<_>>()
                ),
                Err(_) => Value::Null,
            }
        })
        .collect();
    assert_eq!(json!(got), expected);
}

#[cfg(target_os = "linux")]
struct TempBinaryDir(std::path::PathBuf);
#[cfg(target_os = "linux")]
impl Drop for TempBinaryDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "linux")]
fn native_binary() -> (std::path::PathBuf, String, TempBinaryDir) {
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        sync::atomic::{AtomicUsize, Ordering},
    };
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = loop {
        let root = std::env::temp_dir().join(format!(
            "memory-native-parity-bin-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => break root,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("binary fixture: {e}"),
        }
    };
    let guard = TempBinaryDir(root.clone());
    let binary = root.join("native-host");
    fs::copy(env!("CARGO_BIN_EXE_memory-rust-native-discovery"), &binary).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    // The production self-hash guard rejects binaries larger than 32 MiB.
    // Strip debug symbols from this disposable copy, not the shared build.
    if fs::metadata(&binary).unwrap().len() > 32 * 1024 * 1024 {
        assert!(
            Command::new("strip")
                .arg("--strip-all")
                .arg(&binary)
                .status()
                .unwrap()
                .success()
        );
    }
    let binary = fs::canonicalize(binary).unwrap();
    let digest = format!("{:x}", Sha256::digest(fs::read(&binary).unwrap()));
    (binary, digest, guard)
}

#[test]
#[cfg(target_os = "linux")]
fn python_registered_manifest_bytes_match_native_renderer() {
    let ext = "abcdefghijklmnopabcdefghijklmnop";
    let expected = oracle(
        r#"
import json, sys, tempfile
from pathlib import Path
from ai_memory import native
native._native_launcher_for = lambda *a, **k: None
extension = json.load(sys.stdin)
with tempfile.TemporaryDirectory(prefix="memory-native-manifest-") as root:
    path = Path(root)
    db = path / "archive.sqlite"
    profile = path / "profile"
    result = native.register(db, extension, "chromium", profile)
    descriptor = Path(result["connection_file"])
    identity = json.loads(descriptor.read_text())
    manifest_dir = profile / "NativeMessagingHosts"
    host = manifest_dir / (identity["native_host"]+".json")
    discover = manifest_dir / ("org.ai_memory.connect_"+extension+".json")
    print(json.dumps(dict(db=str(db),directory=str(descriptor.parent),archive=identity["archive_instance_id"],
        descriptor=descriptor.read_text(),host_manifest=host.read_text(),discovery_manifest=discover.read_text())))
"#,
        &json!(ext),
    );
    let (bin, digest, _binary_guard) = native_binary();
    let result = Command::new(&bin)
        .args([
            "--ordinary-registration-plan",
            bin.to_str().unwrap(),
            &digest,
            "/synthetic/python",
            expected["db"].as_str().unwrap(),
            expected["directory"].as_str().unwrap(),
            ext,
            expected["archive"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{:?}", result);
    let plan: Value = serde_json::from_slice(&result.stdout).unwrap();
    for field in ["descriptor", "host_manifest", "discovery_manifest"] {
        assert_eq!(plan[field], expected[field], "{field}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn python_native_capture_replay_matches_rust_host_without_python_fallback() {
    use rusqlite::Connection;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };
    let origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";
    let room = format!("{}~{}", "b".repeat(64), "c".repeat(32));
    let mut packet = json!({
        "adapter":"dot-web", "source":"dot-web",
        "conversations":[{
            "externalId":format!("dot:{room}"), "title":"Synthetic room", "provider":"openai",
            "metadata":{"url":format!("https://chatgpt.com/dots/{room}"),
                "accountId":"synthetic-account","capturePrincipal":["synthetic-user","synthetic-account"]},
            "messages":[{"role":"user","content":"Synthetic Монгол 🐾\r\n","createdAt":1,
                "metadata":{"id":"message-a"}}]
        }]
    });
    let expected = oracle(
        r#"
import io, json, struct, sys, tempfile
from pathlib import Path
from types import SimpleNamespace
from ai_memory import native, normalization
from ai_memory.store import Store
native._rust_browser_operation = lambda *a, **kw: None
normalization._native_part_plans = lambda messages: None
packet = json.load(sys.stdin)
origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/"
with tempfile.TemporaryDirectory(prefix="memory-native-replay-") as root:
    db = Path(root) / "archive.sqlite"
    with Store(db) as store:
        archive = store.archive_instance_id()
    packet["archive_instance_id"] = archive
    args = SimpleNamespace(origin=origin,allowed_origin=origin,discover=False,db=db,archive_id=archive)
    def send(payload, actual_origin=origin):
        args.origin = actual_origin
        body = json.dumps(payload).encode()
        return native._handle(args, io.BytesIO(struct.pack("<I",len(body))+body))
    receipts = [send(packet,origin+"/"),send(dict(packet,archive_instance_id="0"*32)),send(packet),send(packet)]
    with Store(db) as store:
        messages = store.connection.execute("select text from messages order by sequence").fetchall()
    print(json.dumps(dict(archive=archive,receipts=receipts,messages=[row[0] for row in messages])))
"#,
        &packet,
    );
    let archive = expected["archive"].as_str().unwrap();
    packet["archive_instance_id"] = json!(archive);
    // Native admission requires secure ancestors. Cargo TMPDIR may be on
    // a shared, world-writable mount; use the Linux sticky tmpfs for this
    // private synthetic archive, without changing the production fence.
    let root = Path::new("/tmp").join(format!(
        "memory-native-phase4-replay-{}-{archive}",
        std::process::id()
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _temp = Temp(root.clone());
    let path = root.join("archive.sqlite");
    let db = Connection::open(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    db.execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
        .unwrap();
    db.execute_batch(include_str!(
        "../../src/ai_memory/archive-schema-revisions.sql"
    ))
    .unwrap();
    db.execute_batch("PRAGMA user_version=3; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;").unwrap();
    db.execute("INSERT INTO settings(key,value) VALUES ('archive_instance_id',?1),('tui_auto_sync','false')",[json!(archive).to_string()]).unwrap();

    let (bin, digest, _binary_guard) = native_binary();
    let send = |payload: &Value, actual_origin: &str| -> Value {
        let body = serde_json::to_vec(payload).unwrap();
        let mut child = Command::new(&bin)
            .args([
                "--ordinary-native-stdio",
                "paired",
                &digest,
                "/bin/false",
                path.to_str().unwrap(),
                archive,
                origin,
                actual_origin,
            ])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&(body.len() as u32).to_le_bytes()).unwrap();
        stdin.write_all(&body).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        let len = u32::from_le_bytes(out.stdout[..4].try_into().unwrap()) as usize;
        assert_eq!(len, out.stdout.len() - 4);
        serde_json::from_slice(&out.stdout[4..]).unwrap()
    };
    let mut wrong = packet.clone();
    wrong["archive_instance_id"] = json!("0".repeat(32));
    let got = json!([
        send(&packet, &format!("{origin}/")),
        send(&wrong, origin),
        send(&packet, origin),
        send(&packet, origin)
    ]);
    assert_eq!(got, expected["receipts"]);
    let mut query = db
        .prepare("SELECT text FROM messages ORDER BY sequence")
        .unwrap();
    let messages = query
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(json!(messages), expected["messages"]);
}

#[test]
#[cfg(target_os = "linux")]
fn python_codex_settings_loader_and_exec_failure_parity() {
    use memory_rust_catalog::codex_plugin::{exec_dispatch_plan, load_dispatch_plan};
    use std::{fs, os::unix::fs::DirBuilderExt};
    let home =
        std::env::temp_dir().join(format!("memory-native-codex-home-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
    let _guard = TempBinaryDir(home.clone());
    let settings = home.join(".config/ai-memory");
    fs::create_dir_all(&settings).unwrap();
    let db = home.join("archive.sqlite");
    fs::write(&db, b"synthetic file").unwrap();
    let cli = home.join("nonexistent-cli");
    fs::write(
        settings.join("hooks.json"),
        json!({"schema":"ai-memory-hooks-v1","cli":cli,"db":db,"account":"synthetic"}).to_string(),
    )
    .unwrap();
    let expected = oracle(
        r#"
import json,os,runpy,sys
from unittest.mock import patch
os.environ["HOME"] = json.load(sys.stdin)
os.environ["XDG_CONFIG_HOME"] = os.environ["HOME"] + "/wrong-config"
module = runpy.run_path("plugins/ai-memory/scripts/run.py")
with patch("os.execv", side_effect=lambda path, argv: print(json.dumps(argv))):
    module["dispatch"]("codex")
"#,
        &json!(home),
    );
    let plan = load_dispatch_plan(&home, PluginMode::Codex).unwrap();
    let got = std::iter::once(plan.cli.to_string_lossy().into_owned())
        .chain(plan.args.clone())
        .collect::<Vec<_>>();
    assert_eq!(json!(got), expected);
    assert!(exec_dispatch_plan(&plan).is_err());
    fs::remove_file(&db).unwrap();
    fs::create_dir(&db).unwrap();
    assert!(load_dispatch_plan(&home, PluginMode::Mcp).is_err());
}

#[test]
fn python_browser_input_limit_parity() {
    let expected = oracle(
        r#"
import io, json, struct, sys
from types import SimpleNamespace
from ai_memory import native
native._rust_browser_operation = lambda *a, **kw: {"status":"ok"}
size = json.load(sys.stdin)
origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/"
args = SimpleNamespace(origin=origin, allowed_origin=origin, discover=False, archive_id="synthetic")
body = json.dumps({"op":"check","archive_instance_id":"synthetic","padding":"x"*size}).encode()
print(json.dumps(native._handle(args, io.BytesIO(struct.pack("<I",len(body))+body)) == {"status":"ok"}))
"#,
        &json!(2 * 1024 * 1024),
    );
    let body = serde_json::to_vec(&json!({
        "op":"check","archive_instance_id":"synthetic","padding":"x".repeat(2 * 1024 * 1024)
    }))
    .unwrap();
    let mut frame = (body.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(&body);
    assert_eq!(json!(read_frame(&mut frame.as_slice()).is_ok()), expected);
}

#[test]
#[cfg(target_os = "linux")]
fn python_codex_dispatch_process_parity() {
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };
    let home = std::env::temp_dir().join(format!("memory-native-dispatch-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
    let _guard = TempBinaryDir(home.clone());
    let config = home.join(".config/ai-memory");
    fs::create_dir_all(&config).unwrap();
    let db = home.join("archive.sqlite");
    fs::write(&db, b"synthetic fixture").unwrap();
    let cli = home.join("fake-cli");
    fs::write(
        &cli,
        b"#!/bin/sh\nprintf '%s\\n' \"$@\"\ncat\nprintf 'fake stderr\\n' >&2\nexit 23\n",
    )
    .unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let settings = config.join("hooks.json");
    fs::write(
        &settings,
        json!({"schema":"ai-memory-hooks-v1","cli":cli,"db":db,"account":"synthetic account"})
            .to_string(),
    )
    .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let run = |program: &Path, args: &[&str]| {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(root)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_CONFIG_HOME", home.join("ignored"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"synthetic stdin\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (out.status.code(), out.stdout, out.stderr)
    };
    let python = Path::new("/usr/bin/python3");
    let native = Path::new(env!("CARGO_BIN_EXE_memory-rust-native-discovery"));
    for mode in ["codex", "mcp", "unknown"] {
        let expected = run(python, &["-I", "plugins/ai-memory/scripts/run.py", mode]);
        assert_eq!(
            run(native, &["--codex-plugin-dispatch", mode]),
            expected,
            "{mode}"
        );
    }
    fs::remove_file(&db).unwrap();
    assert_eq!(
        run(native, &["--codex-plugin-dispatch", "mcp"]),
        run(python, &["-I", "plugins/ai-memory/scripts/run.py", "mcp"])
    );
}

#[test]
#[cfg(target_os = "linux")]
fn python_extended_dot_capture_native_idempotency() {
    use memory_rust_catalog::browser_capture_normalize::normalize_direct_dot_capture;
    use rusqlite::Connection;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };
    let origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";
    let room = format!("{}~{}", "d".repeat(64), "e".repeat(32));
    let mut packet = json!({
        "adapter":"dot-web","source":"dot-web","extraFixtureField":true,
        "conversations":[{
            "externalId":format!("dot:{room}"),"title":"Synthetic compatibility room",
            "provider":"openai","metadata":{
                "url":format!("https://chatgpt.com/dots/{room}"),
                "accountId":"synthetic-account",
                "capturePrincipal":["synthetic-user","synthetic-account"]
            },
            "messages":[{"role":"user","content":"Synthetic compatibility message",
                "createdAt":1,"metadata":{"id":"synthetic-message"}}]
        }]
    });
    let expected = oracle(
        r#"
import contextlib, io, json, struct, sys, tempfile
from pathlib import Path
from types import SimpleNamespace
from ai_memory import native, normalization
from ai_memory.store import Store
native._rust_browser_operation = lambda *a, **kw: None
normalization._native_part_plans = lambda messages: None
packet = json.load(sys.stdin)
origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/"
with tempfile.TemporaryDirectory(prefix="memory-unsupported-oracle-") as root:
    db = Path(root) / "archive.sqlite"
    with Store(db) as store:
        archive = store.archive_instance_id()
    packet["archive_instance_id"] = archive
    args = SimpleNamespace(origin=origin,allowed_origin=origin,discover=False,db=db,archive_id=archive)
    def send(payload):
        body = json.dumps(payload).encode()
        output = io.BytesIO()
        with contextlib.redirect_stdout(SimpleNamespace(buffer=output)):
            native._native_response(lambda: native._handle(args,io.BytesIO(struct.pack("<I",len(body))+body)))
        raw = output.getvalue()
        assert struct.unpack("<I",raw[:4])[0] == len(raw)-4
        return json.loads(raw[4:])
    receipts = [send(dict(packet,adapter="unsupported-fixture")),send(packet),send(packet)]
    with Store(db) as store:
        messages = [row[0] for row in store.connection.execute("select text from messages order by sequence")]
    print(json.dumps(dict(archive=archive,receipts=receipts,messages=messages)))
"#,
        &packet,
    );
    let archive = expected["archive"].as_str().unwrap();
    packet["archive_instance_id"] = json!(archive);
    assert!(normalize_direct_dot_capture(&serde_json::to_vec(&packet).unwrap()).is_some());
    // Native admission requires secure ancestors. Cargo TMPDIR may be on
    // a shared, world-writable mount; use the Linux sticky tmpfs for this
    // private synthetic archive, without changing the production fence.
    let root = Path::new("/tmp").join(format!(
        "memory-native-unsupported-{}-{archive}",
        std::process::id()
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let _guard = TempBinaryDir(root.clone());
    let db_path = root.join("archive.sqlite");
    let db = Connection::open(&db_path).unwrap();
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600)).unwrap();
    db.execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
        .unwrap();
    db.execute_batch(include_str!(
        "../../src/ai_memory/archive-schema-revisions.sql"
    ))
    .unwrap();
    db.execute_batch("PRAGMA user_version=3; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;").unwrap();
    db.execute("INSERT INTO settings(key,value) VALUES ('archive_instance_id',?1),('tui_auto_sync','false')",[json!(archive).to_string()]).unwrap();
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let python = std::env::var_os("MEMORY_PARITY_PYTHON")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| project.join(".venv/bin/python"));
    let python = if python.is_file() {
        python
    } else {
        "/usr/bin/python3".into()
    };
    let wrapper = root.join("fake-provider-free-python");
    let marker = root.join("fallback-observed");
    fs::write(
        &wrapper,
        format!(
            r#"#!{}
import os,sys
from ai_memory import native,normalization
assert sys.argv[1:3] == ["-m","ai_memory.native"]
with open(os.environ["MEMORY_PARITY_MARKER"],"a",encoding="utf-8") as f:
    f.write("compatibility\n")
native._rust_browser_operation = lambda *a, **kw: None
normalization._native_part_plans = lambda messages: None
sys.argv = ["ai_memory.native",*sys.argv[3:]]
native.main()
"#,
            python.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let (bin, digest, _binary_guard) = native_binary();
    let send = |payload: &Value| {
        let body = serde_json::to_vec(payload).unwrap();
        let mut child = Command::new(&bin)
            .args([
                "--ordinary-native-stdio",
                "paired",
                &digest,
                wrapper.to_str().unwrap(),
                db_path.to_str().unwrap(),
                archive,
                origin,
                origin,
            ])
            .env_clear()
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("PYTHONPATH", project.join("src"))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("MEMORY_PARITY_MARKER", &marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(&(body.len() as u32).to_le_bytes()).unwrap();
        input.write_all(&body).unwrap();
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "unsupported packet receipt: {output:?}"
        );
        assert!(output.stderr.is_empty(), "{output:?}");
        let size = u32::from_le_bytes(output.stdout[..4].try_into().unwrap()) as usize;
        assert_eq!(size, output.stdout.len() - 4);
        serde_json::from_slice::<Value>(&output.stdout[4..]).unwrap()
    };
    let mut invalid = packet.clone();
    invalid["adapter"] = json!("unsupported-fixture");
    let refused = send(&invalid);
    assert_eq!(refused, json!({"error":"invalid_payload"}));
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    let receipts = json!([refused, send(&packet), send(&packet)]);
    assert_eq!(receipts, expected["receipts"]);
    assert!(!marker.exists(), "native host invoked Python compatibility");
    let mut query = db
        .prepare("SELECT text FROM messages ORDER BY sequence")
        .unwrap();
    let messages = query
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(json!(messages), expected["messages"]);
}

#[test]
fn python_content_only_and_extended_envelope_parity() {
    use memory_rust_catalog::browser_capture_normalize::{
        normalize_direct_chatgpt_capture, normalize_direct_claude_capture,
    };
    let archive = "a".repeat(32);
    let cases = json!([
        {"adapter":"chatgpt-web","source":"chatgpt-web","archive_instance_id":archive,"extra":true,
         "conversations":[{"externalId":"content-chat","provider":"openai","metadata":{"url":"https://chatgpt.com/c/content-chat","accountId":"acct","capturePrincipal":["user","acct"]},"messages":[{"role":"user","content":"Synthetic Монгол","createdAt":1,"metadata":{"id":"m1"}}]}]},
        {"adapter":"claude-web","source":"claude-web","archive_instance_id":archive,"extra":true,
         "conversations":[{"externalId":"content-claude","provider":"anthropic","metadata":{"url":"https://claude.ai/chat/content-claude","orgId":"org","capturePrincipal":["user","org"]},"messages":[{"role":"assistant","content":"Synthetic answer","createdAt":2,"metadata":{"id":"m2"},"parts":[]}]}]}
    ]);
    let expected = oracle(
        r#"
import json,sys
from ai_memory import ingest,normalization
normalization._native_part_plans=lambda messages:None
print(json.dumps([ingest._normalize_packet(p) for p in json.load(sys.stdin)]))
"#,
        &cases,
    );
    for (i, packet) in cases.as_array().unwrap().iter().enumerate() {
        let body = serde_json::to_vec(packet).unwrap();
        let result = if i == 0 {
            normalize_direct_chatgpt_capture(&body)
        } else {
            normalize_direct_claude_capture(&body)
        };
        assert_eq!(json!(result), expected[i], "provider case {i}");
    }
}

#[test]
fn python_isolated_gemini_alias_and_empty_parity() {
    use memory_rust_catalog::browser_capture_normalize::normalize_isolated_capture;
    let archive = "a".repeat(32);
    let cases = json!([
        {"adapter":"gemini-web","source":"gemini-web","archive_instance_id":archive,
         "conversations":[{"externalId":"sample","metadata":{"accountId":"gemini-synthetic"},"messages":[{"role":"user","id":"turn-1:user","content":"Synthetic input","createdAt":1},{"role":"assistant","id":"turn-1:assistant","parts":[{"type":"text","text":"Synthetic output"},{"type":"thinking","text":"excluded"}]}]}]},
        {"adapter":"gemini","source":"gemini-web","archive_instance_id":archive,"conversations":[]},
        {"adapter":"dot-web","source":"dot-web","archive_instance_id":archive,"conversations":[]},
        {"adapter":"chatgpt-web","source":"chatgpt-web-acct","archive_instance_id":archive,"conversations":[],"extra":true},
        {"adapter":"claude-web","source":"claude-web-org","archive_instance_id":archive,"conversations":[]}
    ]);
    let expected = oracle(
        r#"
import io,json,struct,sys
from ai_memory import native,normalization
normalization._native_part_plans=lambda messages:None
out=[]
for packet in json.load(sys.stdin):
    body=json.dumps(packet).encode()
    out.append(json.loads(native._isolated_normalize(['raw'],io.BytesIO(struct.pack('<I',len(body))+body))))
print(json.dumps(out))
"#,
        &cases,
    );
    for (i, packet) in cases.as_array().unwrap().iter().enumerate() {
        let rows = normalize_isolated_capture(packet).expect("supported native shape");
        let envelope = json!({"version":1,"archive_instance_id":archive,"conversations":rows});
        assert_eq!(envelope, expected[i], "isolated case {i}");
    }
    let mut unsupported = cases[0].clone();
    unsupported["conversations"][0]["messages"][0]["createdAt"] = json!(1.25);
    let expected = oracle(
        r#"
import json,sys
from ai_memory import ingest,normalization
normalization._native_part_plans=lambda messages:None
print(json.dumps(ingest._normalize_packet(json.load(sys.stdin))))
"#,
        &unsupported,
    );
    // Fractional timestamps are deliberately outside the integral-clock native scope.
    assert!(expected.is_array());
    assert!(normalize_isolated_capture(&unsupported).is_none());
}

#[test]
#[cfg(target_os = "linux")]
fn python_ordinary_empty_and_content_only_capture_replay() {
    use rusqlite::Connection;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };
    let archive = "b".repeat(32);
    let origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";
    let mut packets = vec![
        json!({"adapter":"chatgpt-web","source":"chatgpt-web","archive_instance_id":archive,"extra":true,
         "conversations":[{"externalId":"content-chat","provider":"openai","metadata":{"url":"https://chatgpt.com/c/content-chat","accountId":"acct","capturePrincipal":["user","acct"]},"messages":[{"role":"user","content":"Synthetic Монгол","createdAt":1,"metadata":{"id":"m1"}}]}]}),
        json!({"adapter":"claude-web","source":"claude-web","archive_instance_id":archive,"extra":true,
         "conversations":[{"externalId":"content-claude","provider":"anthropic","metadata":{"url":"https://claude.ai/chat/content-claude","orgId":"org","capturePrincipal":["user","org"]},"messages":[{"role":"assistant","content":"Synthetic answer","createdAt":2,"metadata":{"id":"m2"},"parts":[]}]}]}),
    ];
    let mut null_parts = packets[0].clone();
    null_parts["conversations"][0]["externalId"] = json!("null-parts-chat");
    null_parts["conversations"][0]["metadata"]["url"] =
        json!("https://chatgpt.com/c/null-parts-chat");
    null_parts["conversations"][0]["messages"][0]["parts"] = Value::Null;
    packets.push(null_parts);
    let gemini_account = format!("gemini-account-{}", "d".repeat(64));
    let gemini = json!({"adapter":"gemini-web","source":"gemini-web","archive_instance_id":archive,"extra":true,
        "conversations":[{"externalId":"gemini-alias","provider":"google","metadata":{"url":"https://gemini.google.com/app/gemini-alias","accountId":gemini_account},"messages":[{"role":"user","content":"Synthetic Gemini input","metadata":{"id":"turn-1:user"},"parts":[{"id":"p-1","type":"text","text":"Synthetic Gemini input"}]}]}]});
    packets.push(gemini.clone());
    let mut content_gemini = gemini;
    content_gemini["conversations"][0]["externalId"] = json!("gemini-content");
    content_gemini["conversations"][0]["metadata"]["url"] =
        json!("https://gemini.google.com/app/gemini-content");
    content_gemini["conversations"][0]["messages"][0]
        .as_object_mut()
        .unwrap()
        .remove("parts");
    packets.push(content_gemini);
    for (adapter, source) in [
        ("dot-web", "dot-web"),
        ("gemini", "gemini-web"),
        ("gemini-web", "gemini-web"),
        ("chatgpt-web", "chatgpt-web-acct"),
        ("claude-web", "claude-web-org"),
    ] {
        packets.push(json!({"adapter":adapter,"source":source,"archive_instance_id":archive,"conversations":[],"extra":true}));
    }
    let expected = oracle(
        r#"
import json,sys,tempfile
from pathlib import Path
from ai_memory import ingest,normalization
from ai_memory.store import Store
normalization._native_part_plans=lambda messages:None
packets=json.load(sys.stdin)
with tempfile.TemporaryDirectory(prefix='memory-native-ordinary-oracle-') as root:
    with Store(Path(root)/'archive.sqlite') as store:
        store.set_setting('archive_instance_id',packets[0]['archive_instance_id'])
        print(json.dumps([ingest.save_packet(store,p) for p in packets+packets]))
"#,
        &json!(packets),
    );
    let root = Path::new("/tmp").join(format!(
        "memory-native-ordinary-extended-{}",
        std::process::id()
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let _guard = TempBinaryDir(root.clone());
    let db_path = root.join("archive.sqlite");
    let db = Connection::open(&db_path).unwrap();
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600)).unwrap();
    db.execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
        .unwrap();
    db.execute_batch(include_str!(
        "../../src/ai_memory/archive-schema-revisions.sql"
    ))
    .unwrap();
    db.execute_batch("PRAGMA user_version=3; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;").unwrap();
    db.execute("INSERT INTO settings(key,value) VALUES ('archive_instance_id',?1),('tui_auto_sync','false')",[json!(archive).to_string()]).unwrap();
    let (bin, digest, _bin_guard) = native_binary();
    let mut receipts = Vec::new();
    for packet in packets.iter().chain(&packets) {
        let mut child = Command::new(&bin)
            .args([
                "--ordinary-native-stdio",
                "paired",
                &digest,
                "/bin/false",
                db_path.to_str().unwrap(),
                &archive,
                origin,
                origin,
            ])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        memory_rust_catalog::native_messaging::write_frame(
            &mut child.stdin.take().unwrap(),
            packet,
        )
        .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "native-only capture failed: {out:?}");
        receipts.push(read_frame(&mut out.stdout.as_slice()).unwrap().unwrap());
    }
    assert_eq!(json!(receipts), expected);
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        5
    );
}

#[test]
#[cfg(unix)]
fn python_fake_isolated_writer_envelope_and_ack_loss() {
    use memory_rust_catalog::{
        browser_capture_normalize::normalize_isolated_capture,
        native_discovery_envelope::{exchange_isolated_capture, isolated_capture_wire},
    };
    use std::{
        io::Read,
        os::unix::net::UnixStream,
        thread,
        time::{Duration, Instant},
    };
    let archive = "c".repeat(32);
    let packet = json!({"adapter":"gemini-web","source":"gemini-web","archive_instance_id":archive,"conversations":[{"externalId":"isolated-chat","metadata":{"accountId":"synthetic"},"messages":[{"role":"user","id":"synthetic-id","content":"Synthetic isolated Монгол"}]}]});
    let expected = oracle(
        r#"
import io,json,struct,sys
from ai_memory import native,normalization
normalization._native_part_plans=lambda messages:None
body=json.dumps(json.load(sys.stdin)).encode()
print(native._isolated_normalize(['raw'],io.BytesIO(struct.pack('<I',len(body))+body)).decode())
"#,
        &packet,
    );
    let records = normalize_isolated_capture(&packet).unwrap();
    let wire = isolated_capture_wire(&archive, &records).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&wire).unwrap(), expected);
    for replay in [false, true] {
        let (peer, mut writer) = UnixStream::pair().unwrap();
        let expected = expected.clone();
        let archive = archive.clone();
        let server = thread::spawn(move || {
            let mut size = [0; 4];
            writer.read_exact(&mut size).unwrap();
            let mut body = vec![0; u32::from_be_bytes(size) as usize];
            writer.read_exact(&mut body).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
            assert_eq!(writer.read(&mut [0; 1]).unwrap(), 0);
            let receipt = json!({"version":1,"archive_instance_id":archive,"receipt":{"conversations":1,"created":u8::from(!replay),"updated":0,"unchanged":u8::from(replay)}});
            let response = serde_json::to_vec(&receipt).unwrap();
            writer
                .write_all(&(response.len() as u32).to_be_bytes())
                .unwrap();
            writer.write_all(&response).unwrap();
            receipt
        });
        let response =
            exchange_isolated_capture(peer, &wire, Instant::now() + Duration::from_secs(5))
                .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&response).unwrap(),
            server.join().unwrap()
        );
    }
    let (peer, mut writer) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        let mut data = Vec::new();
        writer.read_to_end(&mut data).unwrap();
        data
    });
    assert_eq!(
        exchange_isolated_capture(peer, &wire, Instant::now() + Duration::from_secs(5)),
        Err("capture_has_no_browser_ack")
    );
    let data = server.join().unwrap();
    assert_eq!(
        u32::from_be_bytes(data[..4].try_into().unwrap()) as usize,
        wire.len()
    );
    assert_eq!(&data[4..], wire.as_slice());
}
