#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

struct Scratch(std::path::PathBuf);
impl Scratch {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn native_stdio_refusals_never_execute_legacy_interpreter() {
    let path = std::env::temp_dir().join(format!("zf-native-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let root = Scratch(path);
    let marker = root.path().join("interpreter-spawned");
    for name in ["python", "python3"] {
        let executable = root.path().join(name);
        fs::write(
            &executable,
            "#!/bin/sh\nprintf spawned > \"$ZF_MARKER\"\nexit 99\n",
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let binary = root.path().join("native-host");
    fs::copy(env!("CARGO_BIN_EXE_memory-rust-native-discovery"), &binary).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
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
    let hash = format!("{:x}", Sha256::digest(fs::read(&binary).unwrap()));
    let archive = "a".repeat(32);
    let origin = format!("chrome-extension://{}/", "a".repeat(32));
    let db = root.path().join("archive.sqlite");
    fs::write(&db, b"unqualified").unwrap();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o644)).unwrap();
    for (mode, body, error) in [
        ("paired", b"{".to_vec(), "invalid_payload"),
        ("discover", b"{".to_vec(), "invalid_payload"),
        ("discover", br#"{"op":"discover"}"#.to_vec(), "archive_unavailable"),
        ("paired", serde_json::to_vec(&json!({"op":"check","archive_instance_id":archive})).unwrap(), "archive_unavailable"),
        ("paired", serde_json::to_vec(&json!({"adapter":"unsupported-fixture","source":"fixture","archive_instance_id":archive,"conversations":[]})).unwrap(), "invalid_payload"),
        ("paired", serde_json::to_vec(&json!({"adapter":"chatgpt-web","source":"chatgpt-web","archive_instance_id":archive,"conversations":[]})).unwrap(), "archive_unavailable"),
    ] {
    let mut child = Command::new(&binary)
        .args(["--ordinary-native-stdio", mode, &hash])
        .arg(root.path().join("python"))
        .arg(&db)
        .args([&archive, &origin, &origin])
        .env("PATH", root.path())
        .env("ZF_MARKER", &marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&(body.len() as u32).to_ne_bytes()).unwrap();
    stdin.write_all(&body).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(!marker.exists(), "legacy interpreter was spawned");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        u32::from_ne_bytes(output.stdout[..4].try_into().unwrap()) as usize,
        output.stdout.len() - 4
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout[4..]).unwrap(),
        json!({"error":error})
    );
}
    assert_eq!(fs::read(&db).unwrap(), b"unqualified");

    // Valid enrollment metadata, but deliberately no authenticated service.
    let config = root.path().join("binding.json");
    let binding = serde_json::to_vec(&json!({
        "version":1, "archive_instance_id":archive, "allowed_origin":origin,
        "socket":root.path().join("absent.sock"), "service_uid":12345
    }))
    .unwrap();
    fs::write(&config, &binding).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let config_hash = format!("{:x}", Sha256::digest(&binding));
    for (body, error) in [
        (b"{".to_vec(), "invalid_payload"),
        (serde_json::to_vec(&json!({"adapter":"unsupported-fixture","source":"fixture","archive_instance_id":archive,"conversations":[]})).unwrap(), "archive_unavailable"),
        (serde_json::to_vec(&json!({"adapter":"chatgpt-web","source":"chatgpt-web","archive_instance_id":archive,"conversations":[]})).unwrap(), "archive_unavailable"),
    ] {
        let mut child = Command::new(&binary)
            .args(["--isolated-native-stdio","paired"])
            .arg(&config).args([&config_hash, &hash])
            .arg(root.path().join("python3"))
            .args([&archive, &origin, &origin])
            .env_clear().env("PATH", root.path()).env("ZF_MARKER", &marker)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&(body.len() as u32).to_ne_bytes()).unwrap();
        stdin.write_all(&body).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(!marker.exists(), "legacy interpreter was spawned");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(u32::from_ne_bytes(out.stdout[..4].try_into().unwrap()) as usize, out.stdout.len()-4);
        assert_eq!(serde_json::from_slice::<Value>(&out.stdout[4..]).unwrap(),json!({"error":error}));
    }
}
