//! Shipping browser-writer startup proof on an explicitly disposable Linux runner.
#![cfg(target_os = "linux")]

use std::{env, process::Command};

#[test]
fn shipping_browser_writer_admission_with_real_distinct_uids() {
    let hosted = env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
        && env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted");
    let disposable = env::var("MEMORY_TEST_DISPOSABLE_DUAL_UID").as_deref() == Ok("1");
    if !hosted && !disposable {
        eprintln!("SKIP: real dual-UID startup requires a disposable Linux runner");
        return;
    }

    let mut command = if hosted {
        let mut sudo = Command::new("sudo");
        sudo.args(["-n", "--", "/usr/bin/python3"]);
        sudo
    } else {
        assert_eq!(rustix::process::geteuid().as_raw(), 0);
        Command::new("/usr/bin/python3")
    };
    let status = command
        .args([
            "-I",
            "-c",
            include_str!("fixtures/browser_service_startup.py"),
            env!("CARGO_BIN_EXE_memory-rust-browser-writer"),
            include_str!("fixtures/import_writer_v3.sql"),
        ])
        .status()
        .expect("launch disposable dual-UID browser-writer fixture");
    assert!(
        status.success(),
        "dual-UID startup fixture failed: {status}"
    );
}
