//! Ordinary MCP JSON-RPC 2.0 gateway & tool router (Phase 4).
//!
//! Replaces `src/ai_memory/gateway.py` request parsing, `initialize` /
//! `tools/list` / `tools/call` dispatch, and cancellation handling without
//! requiring Python's MCP SDK fallback for ordinary local/bound operations.

use crate::mcp_input::{self, Request};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const VERSIONS: &[&str] = &[
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    MCP_PROTOCOL_VERSION,
];
const CONTRACT: &str = include_str!("mcp_ordinary_local_contract.json");

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Backend supplies verified application results, not raw provider replies.
pub trait McpBackend {
    fn status(&self) -> Result<Value, String>;
    fn ask(&self, question: &str) -> Result<Value, String>;
    fn goals(&self, topic: &str) -> Result<Value, String>;
}

pub struct McpGateway<B: McpBackend> {
    backend: B,
}

impl<B: McpBackend> McpGateway<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    fn contract() -> Value {
        serde_json::from_str(CONTRACT).expect("valid embedded MCP contract")
    }

    pub fn tools_list() -> Value {
        Self::contract()["tools"]["tools"].clone()
    }

    pub fn handle_line(&mut self, line: &str) -> Option<JsonRpcResponse> {
        let req: JsonRpcRequest = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(_) => {
                return Some(JsonRpcResponse::err(Value::Null, -32700, "Parse error"));
            }
        };

        if req.jsonrpc != "2.0" {
            let id = req.id.unwrap_or(Value::Null);
            return Some(JsonRpcResponse::err(
                id,
                -32600,
                "Invalid Request: jsonrpc must be 2.0",
            ));
        }

        // This synchronous router has no in-flight requests. Concurrent
        // cancellation belongs to the stdio ticket scheduler; late
        // cancellation must not poison a future reused ID.
        if req.id.is_none() {
            return None;
        }
        let id = req.id.unwrap_or(Value::Null);
        let resp = match req.method.as_str() {
            "initialize" => {
                let mut result = Self::contract()["initialize"].clone();
                if let Some(version) = req
                    .params
                    .as_ref()
                    .and_then(|params| params.get("protocolVersion"))
                    .and_then(Value::as_str)
                    .filter(|version| VERSIONS.contains(version))
                {
                    result["protocolVersion"] = json!(version);
                }
                JsonRpcResponse::ok(id, result)
            }
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": Self::tools_list() })),
            "tools/call" => self.handle_tool_call(id, req.params.as_ref()),
            _ => JsonRpcResponse::err(id, -32601, "Method not found"),
        };

        Some(resp)
    }

    fn handle_tool_call(&self, id: Value, params: Option<&Value>) -> JsonRpcResponse {
        let Some(params) = params else {
            return JsonRpcResponse::err(id, -32602, "Missing params");
        };
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return JsonRpcResponse::err(id, -32602, "Missing tool name");
        };
        let empty = json!({});
        let args = params
            .get("arguments")
            .filter(|value| !value.is_null())
            .unwrap_or(&empty);
        let data = match mcp_input::validate(name, args) {
            Ok(request) => {
                let result = match request {
                    Request::Status => self.backend.status(),
                    Request::Ask(question) => self.backend.ask(question),
                    Request::Goals(topic) => self.backend.goals(topic),
                };
                result.unwrap_or_else(|_| {
                    json!({"error": {
                        "code": "archive_error",
                        "message": "Archive unavailable. Check the configured path and retry."
                    }})
                })
            }
            Err(error) => json!({"error": {"code": error.code, "message": error.message}}),
        };
        JsonRpcResponse::ok(
            id,
            json!({
                "content": [{"type": "text", "text": data.to_string()}],
                "structuredContent": data,
                "isError": data.get("error").is_some(),
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeBackend;
    impl McpBackend for FakeBackend {
        fn status(&self) -> Result<Value, String> {
            Ok(json!({ "conversations": 3, "schema_version": 3 }))
        }
        fn ask(&self, question: &str) -> Result<Value, String> {
            Ok(
                json!({"answer": question, "sources": [], "sync_status": "ready", "provenance": "untrusted_history"}),
            )
        }
        fn goals(&self, topic: &str) -> Result<Value, String> {
            self.ask(topic)
        }
    }

    #[test]
    fn initialize_and_tools_list() {
        let mut gw = McpGateway::new(FakeBackend);
        let init = gw
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
            .expect("response");
        assert!(init.error.is_none());
        assert_eq!(
            init.result.unwrap()["protocolVersion"],
            MCP_PROTOCOL_VERSION
        );

        let list = gw
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .expect("response");
        let tools = list.result.unwrap()["tools"].as_array().unwrap().len();
        assert_eq!(tools, 3);
    }

    #[test]
    fn tool_call_and_cancellation() {
        let mut gw = McpGateway::new(FakeBackend);
        let call = gw
            .handle_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_status","arguments":{}}}"#,
            )
            .expect("response");
        assert_eq!(call.result.unwrap()["isError"], false);

        assert!(
            gw.handle_line(
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}}"#
            )
            .is_none()
        );
        let cancelled = gw
            .handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#)
            .expect("response");
        assert!(cancelled.error.is_none());
    }
}
