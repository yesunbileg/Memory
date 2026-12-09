use memory_rust_catalog::mcp_gateway::{McpBackend, McpGateway};
use serde_json::{Value, json};
use std::{path::Path, process::Command};

struct Fake;
impl McpBackend for Fake {
    fn status(&self) -> Result<Value, String> {
        Ok(json!({"messages": 0}))
    }
    fn ask(&self, _question: &str) -> Result<Value, String> {
        Ok(
            json!({"answer": "synthetic answer", "sources": [{"source_id":"s1","segment_id":"seg1","revision":1,"conversation_id":"c1","message_ids":["m1"]}], "sync_status": "ready", "provenance": "untrusted_history"}),
        )
    }
    fn goals(&self, topic: &str) -> Result<Value, String> {
        self.ask(topic)
    }
}

fn oracle() -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("checkout");
    let python = std::env::var_os("MEMORY_PARITY_PYTHON")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            let path = root.join(".venv/bin/python");
            if path.is_file() {
                path
            } else {
                "python3".into()
            }
        });
    let output = Command::new(python).current_dir(root).env("PYTHONDONTWRITEBYTECODE", "1").args(["-c", r#"
import asyncio, json
from pathlib import Path
from ai_memory.gateway import MemoryApplication, _tools
class Fake(MemoryApplication):
    async def status(self):
        return {"messages": 0}
    async def ask(self, question):
        return {"answer":"synthetic answer","sources":[{"source_id":"s1","segment_id":"seg1","revision":1,"conversation_id":"c1","message_ids":["m1"]}],"sync_status":"ready","provenance":"untrusted_history"}
async def main():
    app = Fake(Path("/synthetic/never-opened"))
    cases = [("memory_status", {}), ("memory_status", {"extra": "synthetic"}), ("memory_ask", {"question": " "}), ("memory_search", {}), ("memory_ask", {"question":"synthetic query"}), ("memory_ask_all_goals_requirements", {"topic":"synthetic topic"})]
    print(json.dumps({"tools": [t.model_dump(by_alias=True, exclude_none=True) for t in _tools()], "calls": [await app.call(n, a) for n,a in cases]}))
asyncio.run(main())
"#]).output().expect("Python oracle");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("oracle JSON")
}
#[test]
fn tools_and_call_envelopes_match_python() {
    let expected = oracle();
    let mut gateway = McpGateway::new(Fake);
    let list = gateway
        .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .expect("list")
        .result
        .expect("result");
    assert_eq!(list["tools"], expected["tools"]);
    for (i, (name, args)) in [
        ("memory_status", json!({})),
        ("memory_status", json!({"extra":"synthetic"})),
        ("memory_ask", json!({"question":" "})),
        ("memory_search", json!({})),
        ("memory_ask", json!({"question":"synthetic query"})),
        (
            "memory_ask_all_goals_requirements",
            json!({"topic":"synthetic topic"}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let response = gateway.handle_line(&json!({"jsonrpc":"2.0","id":i+2,"method":"tools/call","params":{"name":name,"arguments":args}}).to_string()).expect("response").result.expect("tool result");
        assert_eq!(response["structuredContent"], expected["calls"][i]);
        assert_eq!(
            response["isError"],
            expected["calls"][i].get("error").is_some()
        );
        let text: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().expect("text"))
                .expect("JSON text");
        assert_eq!(text, expected["calls"][i]);
    }
}

#[test]
fn raw_questions_and_topics_reach_backend_byte_for_byte() {
    struct Echo;
    impl McpBackend for Echo {
        fn status(&self) -> Result<Value, String> {
            Ok(json!({}))
        }
        fn ask(&self, text: &str) -> Result<Value, String> {
            Ok(json!({"answer":text}))
        }
        fn goals(&self, text: &str) -> Result<Value, String> {
            self.ask(text)
        }
    }
    let raw = "  synthetic password = fixture-only 🧪é́\r\nEND ж  ";
    let mut gateway = McpGateway::new(Echo);
    for (tool, key) in [
        ("memory_ask", "question"),
        ("memory_ask_all_goals_requirements", "topic"),
    ] {
        let packet = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":tool,"arguments":{(key):raw}}});
        let reply = gateway
            .handle_line(&packet.to_string())
            .expect("reply")
            .result
            .expect("result");
        assert_eq!(
            reply["structuredContent"]["answer"]
                .as_str()
                .expect("echo")
                .as_bytes(),
            raw.as_bytes()
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ordinary_status_replays_import_diagnostics_without_sdk() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("checkout");
    let python = std::env::var_os("MEMORY_PARITY_PYTHON")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| root.join(".venv/bin/python"));
    let output = Command::new(python)
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("PYTHONPATH", root.join("src"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("MEMORY_TEST_MCP", env!("CARGO_BIN_EXE_memory-rust-mcp"))
        .args(["-c", r#"
import asyncio, json, os, pathlib, select, subprocess, tempfile
with tempfile.TemporaryDirectory(prefix="mcp-lane08-", dir="/tmp") as tmp:
    os.environ["HOME"] = tmp
    os.environ["XDG_CONFIG_HOME"] = tmp
    os.environ["XDG_DATA_HOME"] = tmp
    os.environ["XDG_CACHE_HOME"] = tmp
    os.environ["NOTEBOOKLM_HOME"] = tmp
    from ai_memory.gateway import MemoryApplication
    from ai_memory.store import Store
    path = pathlib.Path(tmp) / "archive.sqlite"
    binary = os.environ["MEMORY_TEST_MCP"]
    with Store(path) as owner:
        diagnostics = [{"source_id":"0123456789abcdef","failed_files":2,"categories":["parse","read"]}]
        owner.set_setting("import_failures", diagnostics)
        async def oracle():
            app = MemoryApplication(path)
            try:
                return await app.call("memory_status", {}), await app.call("memory_ask", {"question":"fixture"})
            finally:
                await app.close()
        expected, expected_ask = asyncio.run(oracle())
        assert expected["import_failures"] == diagnostics
        probe = subprocess.run([binary, "--ordinary-local-check-v1", str(path)], capture_output=True, timeout=10)
        assert probe.returncode == 0, (probe.returncode, probe.stderr)
        with subprocess.Popen([binary, "--ordinary-local-v1", str(path)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            def exchange(packet):
                proc.stdin.write(json.dumps(packet).encode() + b"\n")
                proc.stdin.flush()
                if "id" not in packet:
                    return
                assert select.select([proc.stdout], [], [], 8)[0], "response timeout"
                line = proc.stdout.readline()
                assert line, "native session closed"
                reply = json.loads(line)
                assert reply["id"] == packet["id"], reply
                return reply["result"]
            def call(i, name, args):
                result = exchange({"jsonrpc":"2.0","id":i,"method":"tools/call","params":{"name":name,"arguments":args}})
                assert json.loads(result["content"][0]["text"]) == result["structuredContent"]
                return result["structuredContent"]
            try:
                exchange({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}})
                exchange({"jsonrpc":"2.0","method":"notifications/initialized"})
                assert call(2,"memory_status",{}) == expected
                assert call(3,"memory_ask",{"question":"fixture"}) == expected_ask
                owner.set_setting("notebook_id","synthetic-binding")
                assert call(4,"memory_status",{})["error"]["code"] == "native_mcp_scope_changed"
                owner.set_setting("notebook_id",None)
                assert call(5,"memory_status",{}) == expected
                owner.set_setting("import_failures",[{"source_id":"not-a-safe-id","categories":["parse"],"failed_files":1}])
                assert call(6,"memory_status",{})["error"]["code"] == "native_mcp_scope_changed"
                proc.stdin.close()
                assert proc.wait(timeout=10) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
"#])
        .output().expect("synthetic Python oracle and native stdio");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
