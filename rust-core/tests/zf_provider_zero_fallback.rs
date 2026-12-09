#![forbid(unsafe_code)]
use memory_rust_catalog::tracked_sdk_upload::{Outcome, ResidentUpload, Upload, upload_tracked};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
#[path = "../src/bin/memory-rust-sync-clock/first_publication_policy.rs"]
mod publication;
#[test]
fn poisoned_provider_routes() {
    if let Some(dir) = std::env::var_os("ZF06_POISON_DIR") {
        let dir = Path::new(&dir);
        let executable = dir.join("python");
        let marker = dir.join("called");
        let deadline = || Instant::now() + Duration::from_secs(3);
        let bytes = b"synthetic fixture";
        let sha = format!("{:x}", Sha256::digest(bytes));
        let title = format!("SEG-1-r1-{}.md", &sha[..16]);
        let outcome = upload_tracked(
            &executable,
            Upload {
                request_id: "0123456789abcdef0123456789abcdef",
                notebook_id: "notebook-1",
                storage_path: None,
                title: &title,
                snapshot: bytes,
                sha256: &sha,
            },
            deadline(),
            |_| panic!("unconfigured provider granted upload"),
        );
        assert!(!marker.exists(), "tracked upload spawned interpreter");
        assert_eq!(outcome, Outcome::NotStarted);
        assert!(ResidentUpload::open(&executable, "notebook-1", None, deadline()).is_none());
        assert!(!marker.exists(), "resident upload spawned interpreter");
        let _ = publication::verified(&executable, bytes, &sha, deadline());
        assert!(!marker.exists(), "publication verifier spawned interpreter");
        let _ = publication::ResidentPolicy3::open(&executable, deadline());
        assert!(!marker.exists(), "publication oracle spawned interpreter");
        return;
    }
    let dir = std::env::temp_dir().join(format!("zf06-poison-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let marker = dir.as_path().join("called");
    for name in ["python", "python3"] {
        let path = dir.as_path().join(name);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf invoked > '{}'\nexit 99\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "poisoned_provider_routes", "--nocapture"])
        .env("ZF06_POISON_DIR", dir.as_path())
        .env("PATH", dir.as_path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!marker.exists());
    fs::remove_dir_all(&dir).unwrap();
}
