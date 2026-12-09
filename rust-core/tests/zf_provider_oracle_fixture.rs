// Test-only historical parity oracle, outside runtime sources.
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub fn expected_privacy(inputs: &[&str]) -> Vec<(Vec<[usize; 2]>, bool)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("checkout");
    let oracle = std::env::var_os("MEMORY_PARITY_PYTHON")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let venv = root.join(".venv/bin/python");
            if venv.is_file() {
                venv
            } else {
                "python3".into()
            }
        });
    let output = Command::new(oracle).current_dir(root)
        .env("PYTHONPATH", root.join("src")).env("PYTHONDONTWRITEBYTECODE", "1")
        .arg("-c").arg("import json,sys; from ai_memory import privacy; from ai_memory.rust_mcp_policy3_worker import _spans; print(json.dumps([[_spans(s,privacy.redact_sensitive(s)),bool(privacy.find_sensitive(s))] for s in sys.argv[1:]]))")
        .args(inputs).output().expect("historical parity oracle");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("oracle")
}
