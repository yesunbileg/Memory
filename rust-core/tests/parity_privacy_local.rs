#![forbid(unsafe_code)]
use memory_rust_catalog::privacy;
use serde_json::Value;
use std::{path::Path, process::Command};

fn oracle(input: &str) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let venv = root.join(".venv/bin/python");
    let python = std::env::var_os("MEMORY_PARITY_PYTHON").unwrap_or_else(|| {
        if venv.is_file() {
            venv.into_os_string()
        } else {
            "python3".into()
        }
    });
    let tmp = std::env::temp_dir();
    let output = Command::new(python)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &tmp)
        .env("TMPDIR", &tmp)
        .env("PYTHONPATH", root.join("src"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .args([
            "-c",
            r#"
import json, sys
from ai_memory import privacy
text = sys.argv[1]
masked = privacy.redact_sensitive(text)
print(json.dumps({
    "masked": masked, "findings": privacy.find_sensitive(text),
    "residual": privacy.find_sensitive(masked),
    "yaml_blocked": privacy.has_unmasked_yaml_default(masked),
    "raw_sha": privacy.snapshot_sha256(text),
}))
"#,
        ])
        .arg(input)
        .output()
        .unwrap();
    assert!(output.status.success(), "Python oracle failed");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn multiple_local_assignments_match_python_and_leave_no_residual() {
    let cases = [
        "password=syntheticAlpha\napi_key=syntheticBeta\n",
        "Start 🧪e\u{301}\r\nPASSWD = 'зохиомол-үг'\r\nsecret = \"another-value\"\nEND",
        "# template\npassword=test\naccess_token=your_api_key_here\nsecret=syntheticGamma",
        "password = \"\"\"alpha\r\nbeta\"\"\"\nsecret=syntheticDelta\n",
    ];
    for (index, input) in cases.iter().enumerate() {
        let expected = oracle(input);
        assert_eq!(expected["residual"], serde_json::json!([]));
        assert_eq!(expected["yaml_blocked"], false);
        let actual = privacy::redact_sensitive(input)
            .unwrap_or_else(|err| panic!("local case {index}: {err}"));
        assert_eq!(actual, expected["masked"].as_str().unwrap(), "case {index}");
        assert_eq!(
            serde_json::to_value(privacy::find_sensitive(input).unwrap()).unwrap(),
            expected["findings"],
            "case {index}"
        );
        assert!(!privacy::has_residual_sensitive(&actual).unwrap());
        assert_eq!(privacy::redact_sensitive(&actual).unwrap(), actual);
        let raw = privacy::prepare_raw_outbound(input);
        assert_eq!(raw.content.as_bytes(), input.as_bytes());
        assert_eq!(raw.content_sha256, expected["raw_sha"].as_str().unwrap());
    }
}

#[test]
fn unsupported_local_yaml_fails_closed_but_raw_policy4_is_exact() {
    let input = "BEGIN\n'api_key':\n  example: \"synthetic 'nested' literal\"\nEND";
    let expected = oracle(input);
    assert_eq!(expected["yaml_blocked"], true);
    assert!(privacy::redact_sensitive(input).is_err());
    assert!(privacy::verify_outbound_clean(input).is_err());
    let raw = privacy::prepare_raw_outbound(input);
    assert_eq!(raw.content.as_bytes(), input.as_bytes());
    assert_eq!(raw.content_sha256, expected["raw_sha"].as_str().unwrap());
}
