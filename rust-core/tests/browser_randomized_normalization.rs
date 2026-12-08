//! Independent seeded Python producer/oracle for Rust native capture framing.

use memory_rust_catalog::{
    browser_capture_normalize::{
        normalize_basic_capture, normalize_direct_chatgpt_capture, normalize_direct_claude_capture,
        normalize_direct_dot_capture,
    },
    native_discovery_envelope::{IsolatedOperation, isolated_requested},
};
use serde_json::Value;
use std::{path::Path, process::Command};

#[test]
fn seeded_provider_frames_match_the_independent_python_normalizer() {
    let Ok(python) = std::env::var("AI_MEMORY_PYTHON_ORACLE_BIN") else {
        return;
    };
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let result = Command::new(python)
        .arg(repo.join("scripts/browser-normalization-random-oracle.py"))
        .env("PYTHONPATH", repo.join("src"))
        .output()
        .unwrap();
    assert!(result.status.success(), "oracle failed");
    assert!(result.stderr.is_empty());
    let mut samples = result.stdout.as_slice();
    let mut counts = [0; 3];
    let mut direct_chatgpt = 0;
    let mut direct_claude = 0;
    let mut multipart_direct_claude = 0;
    let mut grouped_direct_claude = 0;
    const ORIGIN: &str = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/";
    while !samples.is_empty() {
        let request_size = u32::from_ne_bytes(samples[..4].try_into().unwrap()) as usize;
        let (frame, next) = samples.split_at(request_size + 4);
        let operation =
            isolated_requested(false, ORIGIN, ORIGIN, &"a".repeat(32), &mut &frame[..]).unwrap();
        let IsolatedOperation::Capture(exact) = operation else {
            panic!("oracle did not generate capture");
        };
        assert_eq!(&exact, &frame[4..]);
        let expected_size = u32::from_ne_bytes(next[..4].try_into().unwrap()) as usize;
        let (oracle, tail) = next.split_at(expected_size + 4);
        let packet: Value = serde_json::from_slice(&exact).unwrap();
        let expected: Value = serde_json::from_slice(&oracle[4..]).unwrap();
        let actual = normalize_basic_capture(&packet).unwrap();
        assert_eq!(Value::Array(actual), expected);
        if packet["adapter"] == "chatgpt-web"
            && packet["conversations"][0]["metadata"]["url"]
                .as_str()
                .unwrap()
                .starts_with("https://chatgpt.com/c/")
        {
            assert_eq!(
                Value::Array(normalize_direct_chatgpt_capture(&exact).unwrap()),
                expected
            );
            direct_chatgpt += 1;
        } else {
            assert!(normalize_direct_chatgpt_capture(&exact).is_none());
        }
        if packet["adapter"] == "claude-web"
            && packet["conversations"][0]["metadata"]["url"]
                .as_str()
                .unwrap()
                .starts_with("https://claude.ai/chat/")
        {
            assert_eq!(
                Value::Array(normalize_direct_claude_capture(&exact).unwrap()),
                expected
            );
            direct_claude += 1;
            if packet["source"]
                .as_str()
                .unwrap()
                .starts_with("claude-web-")
            {
                grouped_direct_claude += 1;
                let mut foreign = packet.clone();
                foreign["source"] = serde_json::json!("claude-web-foreign");
                assert!(
                    normalize_direct_claude_capture(&serde_json::to_vec(&foreign).unwrap())
                        .is_none()
                );
            }
            if packet["conversations"][0]["messages"][0]["parts"]
                .as_array()
                .unwrap()
                .len()
                > 1
            {
                multipart_direct_claude += 1;
            }
        } else {
            assert!(normalize_direct_claude_capture(&exact).is_none());
        }
        if packet["adapter"] == "dot-web" {
            assert_eq!(
                Value::Array(normalize_direct_dot_capture(&exact).unwrap()),
                expected
            );
        } else {
            assert!(normalize_direct_dot_capture(&exact).is_none());
        }
        counts[match packet["adapter"].as_str().unwrap() {
            "chatgpt-web" => 0,
            "claude-web" => 1,
            "dot-web" => 2,
            _ => unreachable!(),
        }] += 1;
        samples = tail;
    }
    assert_eq!(counts, [128, 256, 64]);
    assert_eq!(direct_claude, 192);
    assert_eq!(grouped_direct_claude, 64);
    assert_eq!(multipart_direct_claude, 128);
    assert_eq!(direct_chatgpt, 64);
}
