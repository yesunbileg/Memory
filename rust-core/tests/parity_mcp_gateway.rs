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
