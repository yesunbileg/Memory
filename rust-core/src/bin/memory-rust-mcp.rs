#![forbid(unsafe_code)]

//! An opt-in MCP stdio server for local responses from a closed Memory snapshot.
//! Also provides a private bounded input gate for the Python MCP gateway.

use memory_rust_catalog::{
    CatalogCounts, SCHEMA_VERSION, catalog_counts, mcp_input, storage::inspect_detached_snapshot,
};
use serde_json::{Map, Value, json};
use std::{
    env,
    io::{self, BufRead, Read, Write},
    path::Path,
    process::ExitCode,
};

const PROTOCOL_VERSION: &str = "2025-06-18";
// The detached server supports its existing tool protocol on these historical
// versions. Do not promise newer revisions the native transport has not ported.
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", PROTOCOL_VERSION];
const TOOL: &str = "memory_snapshot_counts";
const SOURCE_TOOL: &str = "memory_snapshot_source_eligibility";

#[path = "../mcp_snapshot_denial.rs"]
mod snapshot_denial;
#[path = "../mcp_snapshot_status.rs"]
mod snapshot_status;
#[path = "../mcp_source_eligibility.rs"]
mod source_eligibility;

struct Snapshot {
    counts: CatalogCounts,
    // None disables the tool; Some(None) fails closed for unreadable source state.
    sources: Option<Option<Value>>,
    status: Option<Value>,
}

const MAX_FRAME: usize = 64 * 1024;
const MAX_TOKEN: usize = 128;
const MAX_GATE_REQUEST: usize = 8192;

#[derive(PartialEq, Eq)]
enum Phase {
    New,
    AwaitingInitialized,
    Ready,
}

enum Frame {
    Complete,
    End,
    Truncated,
    TooLarge,
}

fn frame(input: &mut impl BufRead, bytes: &mut Vec<u8>) -> io::Result<Frame> {
    bytes.clear();
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(if bytes.is_empty() {
                Frame::End
            } else {
                Frame::Truncated
            });
        }
        let newline = chunk.iter().position(|&b| b == b'\n');
        let n = newline.unwrap_or(chunk.len());
        if bytes.len() + n > MAX_FRAME {
            return Ok(Frame::TooLarge);
        }
        bytes.extend_from_slice(&chunk[..n]);
        input.consume(n + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Frame::Complete);
        }
    }
}

fn id_is_valid(id: &Value) -> bool {
    id.as_i64().is_some()
        || id.as_u64().is_some()
        || id.as_str().is_some_and(|v| {
            !v.is_empty()
                && v.len() <= MAX_TOKEN
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
}

fn error(id: &Value, code: i32, message: &'static str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn text_field(obj: &Map<String, Value>, field: &str) -> bool {
    obj.get(field)
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty() && text.len() <= MAX_TOKEN)
}

fn is_initialization(params: &Map<String, Value>) -> bool {
    text_field(params, "protocolVersion")
        && params.get("capabilities").is_some_and(Value::is_object)
        && params
            .get("clientInfo")
            .and_then(Value::as_object)
            .is_some_and(|info| text_field(info, "name") && text_field(info, "version"))
}

fn tool_schema() -> Value {
    let counts = json!({"type":"integer","minimum":0});
    json!({
        "name": TOOL,
        "description": "Count local archive records in this closed Memory backup. Does not retrieve chats, contact a provider, or report remote readiness.",
        "annotations": {"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
        "inputSchema": {"type":"object","properties":{},"additionalProperties":false},
        "outputSchema": {
            "type":"object",
            "properties":{
                "schema_version":{"type":"integer","const":SCHEMA_VERSION},
                "conversations":counts,
                "messages":counts,
                "active_segments":counts,
                "mapped_sources":counts,
                "pending_jobs":counts,
            },
            "required":["schema_version","conversations","messages","active_segments","mapped_sources","pending_jobs"],
            "additionalProperties":false
        },
    })
}

fn source_schema() -> Value {
    let count = json!({"type":"integer","minimum":0});
    json!({
        "name": SOURCE_TOOL,
        "description": "Count source eligibility recorded in this closed Memory backup. Current means its local revision matches; stale means it does not or lacks a current content hash. No provider is contacted and current remote readiness is not verified.",
        "annotations": {"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
        "inputSchema": {"type":"object","properties":{},"additionalProperties":false},
        "outputSchema": {
            "type":"object",
            "properties":{
                "schema_version":{"type":"integer","const":SCHEMA_VERSION},
                "eligible_sources":count,
                "current_sources":count,
                "stale_sources":count
            },
            "required":["schema_version","eligible_sources","current_sources","stale_sources"],
            "additionalProperties":false
        },
    })
}

fn names_call(params: &Map<String, Value>, tool: &str) -> bool {
    params
        .keys()
        .all(|key| matches!(key.as_str(), "name" | "arguments" | "_meta"))
        && params.get("name").and_then(Value::as_str) == Some(tool)
}

fn is_call(params: &Map<String, Value>, tool: &str) -> bool {
    names_call(params, tool)
        && params
            .get("arguments")
            .is_none_or(|v| v.as_object().is_some_and(Map::is_empty))
}

fn counts_result(data: CatalogCounts) -> Value {
    tool_result(json!({
        "schema_version":data.schema_version,
        "conversations":data.conversations,
        "messages":data.messages,
        "active_segments":data.active_segments,
        "mapped_sources":data.mapped_sources,
        "pending_jobs":data.pending_jobs,
    }))
}

fn tool_result(data: Value) -> Value {
    let is_error = data.get("error").is_some();
    json!({
        "content":[{"type":"text","text":data.to_string()}],
        "structuredContent":data,
        "isError":is_error,
    })
}

fn dispatch(phase: &mut Phase, message: Value, data: &Snapshot) -> Option<Value> {
    let Some(obj) = message.as_object() else {
        return Some(error(&Value::Null, -32600, "Invalid Request"));
    };
    let id = obj.get("id");
    let method = obj.get("method").and_then(Value::as_str);
    let valid_method = method.filter(|method| !method.is_empty() && method.len() <= MAX_TOKEN);
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || valid_method.is_none()
        || id.is_some_and(|id| !id_is_valid(id))
    {
        return Some(error(&Value::Null, -32600, "Invalid Request"));
    }
    let method = valid_method.expect("checked above");
    let empty = Map::new();
    let params = match obj.get("params") {
        None => Some(&empty),
        Some(value) => value.as_object(),
    };
    let Some(id) = id else {
        // JSON-RPC notifications never produce output, including unknown ones.
        if *phase == Phase::AwaitingInitialized
            && method == "notifications/initialized"
            && params.is_some_and(|params| params.keys().all(|key| key == "_meta"))
        {
            *phase = Phase::Ready;
        }
        return None;
    };

    if !matches!(method, "initialize" | "ping" | "tools/list" | "tools/call") {
        return Some(error(id, -32601, "Method not found"));
    }
    let Some(params) = params else {
        return Some(error(id, -32602, "Invalid params"));
    };
    let result = match method {
        "ping" => json!({}),
        "initialize" if *phase != Phase::New => {
            return Some(error(id, -32600, "Session already initialized"));
        }
        "initialize" if !is_initialization(params) => {
            return Some(error(id, -32602, "Invalid params"));
        }
        "initialize" => {
            *phase = Phase::AwaitingInitialized;
            let negotiated = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(version))
                .unwrap_or(PROTOCOL_VERSION);
            json!({
                "protocolVersion":negotiated,
                "capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"memory-rust-mcp","version":env!("CARGO_PKG_VERSION")},
            })
        }
        _ if *phase != Phase::Ready => {
            return Some(error(id, -32002, "Session not initialized"));
        }
        // The complete tool list fits in one page. MCP SDKs can represent
        // an omitted first-page cursor as explicit null; no cursor is issued.
        "tools/list"
            if params
                .iter()
                .all(|(key, value)| key == "_meta" || (key == "cursor" && value.is_null())) =>
        {
            let mut tools = vec![tool_schema()];
            if data.sources.is_some() {
                tools.push(source_schema());
            }
            if data.status.is_some() {
                tools.push(snapshot_status::schema());
                tools.extend(snapshot_denial::schemas());
            }
            json!({"tools":tools})
        }
        "tools/call" if is_call(params, TOOL) => counts_result(data.counts),
        "tools/call" if is_call(params, SOURCE_TOOL) && data.sources.is_some() => {
            let Some(Some(sources)) = &data.sources else {
                return Some(error(id, -32603, "Snapshot source eligibility unavailable"));
            };
            tool_result(sources.clone())
        }
        "tools/call" if names_call(params, snapshot_status::TOOL) && data.status.is_some() => {
            let no_args = json!({});
            let arguments = params.get("arguments").unwrap_or(&no_args);
            if !arguments.is_object() {
                return Some(error(id, -32602, "Invalid params"));
            }
            let status = match mcp_input::validate(snapshot_status::TOOL, arguments) {
                Ok(_) => data.status.clone().expect("checked above"),
                Err(error) => json!({"error":{"code":error.code,"message":error.message}}),
            };
            tool_result(status)
        }
        "tools/call" if data.status.is_some() => {
            let Some(tool) = snapshot_denial::TOOLS
                .into_iter()
                .find(|tool| names_call(params, tool))
            else {
                return Some(error(id, -32602, "Invalid params"));
            };
            let no_args = json!({});
            let arguments = params.get("arguments").unwrap_or(&no_args);
            if !arguments.is_object() {
                return Some(error(id, -32602, "Invalid params"));
            }
            let status = data.status.as_ref().expect("checked above");
            tool_result(snapshot_denial::deny(
                tool,
                arguments,
                &status["sync_status"],
            ))
        }
        _ => return Some(error(id, -32602, "Invalid params")),
    };
    Some(response(id, result))
}

fn send(output: &mut impl Write, message: Value) -> io::Result<()> {
    writeln!(output, "{message}")?;
    output.flush()
}

fn serve(mut input: impl BufRead, mut output: impl Write, data: Snapshot) -> io::Result<ExitCode> {
    let mut bytes = Vec::new();
    let mut phase = Phase::New;
    loop {
        match frame(&mut input, &mut bytes)? {
            Frame::End => return Ok(ExitCode::SUCCESS),
            Frame::Truncated | Frame::TooLarge => {
                send(&mut output, error(&Value::Null, -32700, "Invalid frame"))?;
                return Ok(ExitCode::FAILURE);
            }
            Frame::Complete => match serde_json::from_slice::<Value>(&bytes) {
                Ok(request) => {
                    if let Some(message) = dispatch(&mut phase, request, &data) {
                        send(&mut output, message)?;
                    }
                }
                Err(_) => send(&mut output, error(&Value::Null, -32700, "Parse error"))?,
            },
        }
    }
}

// The Python gateway sends only the input shape and code-point/whitespace
// pattern. This is not an MCP tool or a receipt that authorizes retrieval.
fn validate_request(mut input: impl Read) -> Option<Value> {
    let mut request = Vec::new();
    (&mut input)
        .take((MAX_GATE_REQUEST + 1) as u64)
        .read_to_end(&mut request)
        .ok()?;
    if request.len() > MAX_GATE_REQUEST {
        return None;
    }
    let payload = serde_json::from_slice::<Value>(&request).ok()?;
    let obj = payload.as_object()?;
    if obj.len() != 3 || obj.get("version")?.as_u64()? != 1 {
        return None;
    }
    let tool = obj.get("tool")?.as_str()?;
    if !matches!(
        tool,
        "memory_status" | "memory_ask" | "memory_ask_all_goals_requirements"
    ) {
        return None;
    }
    let args = obj.get("arguments")?;
    let entries = args.as_object()?;
    if entries.len() > 1
        || entries.iter().any(|(key, val)| {
            !matches!(key.as_str(), "question" | "topic" | "invalid")
                || !(val.is_null()
                    || val.as_str().is_some_and(|text| {
                        text.len() <= 4001 && text.bytes().all(|byte| matches!(byte, b' ' | b'x'))
                    }))
        })
    {
        return None;
    }
    let decision = match mcp_input::validate(tool, args) {
        Ok(_) => "accept",
        Err(e) if e.message == "Topic is too long for the retrieval question." => "topic_too_long",
        Err(e) => e.code,
    };
    Some(json!({"version":1,"decision":decision}))
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let mode = args.next();
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--validate-input-v1")
        && args.next().is_none()
    {
        if let Some(response) = validate_request(io::stdin().lock()) {
            return match send(&mut io::stdout().lock(), response) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }
        eprintln!("invalid_request");
        return ExitCode::from(2);
    }
    let Some(path) = mode
        .filter(|arg| arg == "--snapshot")
        .and_then(|_| args.next())
        .filter(|arg| !arg.is_empty())
    else {
        eprintln!("invalid_arguments");
        return ExitCode::from(2);
    };
    let sources = match (args.next().as_deref(), args.next()) {
        (None, None) => false,
        (Some(flag), None) if flag == "--source-eligibility" => true,
        _ => {
            eprintln!("invalid_arguments");
            return ExitCode::from(2);
        }
    };
    let snapshot = match inspect_detached_snapshot(Path::new(&path), |tx| {
        let counts = catalog_counts(tx)?;
        let sources = sources.then(|| source_eligibility::counts(tx, SCHEMA_VERSION));
        let status = if matches!(sources, Some(Some(_))) {
            snapshot_status::snapshot(tx, counts)
        } else {
            None
        };
        Ok(Snapshot {
            counts,
            sources,
            status,
        })
    }) {
        Ok(data) => data,
        Err(code) => {
            eprintln!("{code}");
            return ExitCode::FAILURE;
        }
    };
    match serve(io::stdin().lock(), io::stdout().lock(), snapshot) {
        Ok(code) => code,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("transport_failed");
            ExitCode::FAILURE
        }
    }
}
