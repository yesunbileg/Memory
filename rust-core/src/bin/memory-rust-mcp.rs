#![forbid(unsafe_code)]

//! MCP stdio for ordinary local and configured sessions, plus snapshot inspection.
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

#[cfg(target_os = "linux")]
use memory_rust_catalog::{isolated_service_read, live_counts};
#[cfg(target_os = "linux")]
use std::{path::PathBuf, time::Duration};
#[cfg(target_os = "linux")]
type CatalogResult<T> = Result<T, &'static str>;
#[cfg(target_os = "linux")]
#[path = "../catalog_views/live_show.rs"]
mod live_show;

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

#[allow(dead_code)] // Only the digest-only exact-heading projection runs in production.
#[path = "../mcp_citation_candidate.rs"]
mod citation_candidate;

#[path = "../mcp_citation_worker.rs"]
mod citation_worker;

#[path = "../mcp_stdio_relay.rs"]
mod stdio_relay;

#[cfg(target_os = "linux")]
#[path = "../mcp_local_scheduler.rs"]
mod mcp_local_scheduler;

#[cfg(target_os = "linux")]
#[path = "../mcp_ordinary_local.rs"]
mod ordinary_local;
#[cfg(target_os = "linux")]
#[path = "../mcp_typed_transport.rs"]
mod typed_transport;

#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../mcp_configured_provider.rs"]
mod configured_provider;

#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../mcp_configured_archive_owner.rs"]
mod configured_archive_owner;

#[cfg(all(target_os = "linux", test))]
#[allow(dead_code)]
#[path = "../mcp_configured_policy3_services.rs"]
mod configured_policy3_services;

#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../mcp_configured_services.rs"]
mod configured_services;

#[cfg(target_os = "linux")]
#[path = "../mcp_configured_once.rs"]
mod configured_once;

struct Snapshot {
    counts: CatalogCounts,
    // None disables the tool; Some(None) fails closed for unreadable source state.
    sources: Option<Option<Value>>,
    status: Option<Value>,
}

enum Server {
    Snapshot(Snapshot),
    #[cfg(target_os = "linux")]
    ProtectedLive(live_show::ProtectedArchive),
    #[cfg(target_os = "linux")]
    ReviewedService(ReviewedService),
}

#[cfg(target_os = "linux")]
struct ReviewedService {
    endpoint: PathBuf,
    uid: u32,
    archive_identity: String,
}

#[cfg(target_os = "linux")]
impl ReviewedService {
    fn status(&self) -> CatalogResult<Value> {
        let raw = isolated_service_read::request(
            &self.endpoint,
            self.uid,
            &self.archive_identity,
            isolated_service_read::Kind::McpLocalStatus,
            Duration::from_secs(2),
        )?;
        let status = serde_json::from_str(&raw).map_err(|_| "isolated_writer_reply_invalid")?;
        snapshot_status::local_status(status).ok_or("isolated_writer_reply_invalid")
    }
}

#[cfg(target_os = "linux")]
const LIVE_STATUS_UNAVAILABLE: &str = "local_status_unavailable";

#[cfg(target_os = "linux")]
fn protected_status(tx: &rusqlite::Transaction<'_>) -> CatalogResult<Value> {
    let counts = live_counts(tx)?;
    snapshot_status::snapshot(tx, counts).ok_or(LIVE_STATUS_UNAVAILABLE)
}

#[cfg(target_os = "linux")]
fn ordinary_status(tx: &rusqlite::Transaction<'_>) -> CatalogResult<Value> {
    let counts = live_counts(tx)?;
    snapshot_status::ordinary_snapshot(tx, counts).ok_or(LIVE_STATUS_UNAVAILABLE)
}

#[cfg(target_os = "linux")]
fn leased_status_batch(packet: Value) -> Option<Value> {
    let object = packet.as_object()?;
    if object.len() != 5 || object.get("version")?.as_u64()? != 1 {
        return None;
    }
    let operation = object.get("operation")?.as_str()?;
    if !matches!(operation, "status" | "deny" | "archive-status") {
        return None;
    }
    let path = object.get("path")?.as_str()?;
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return None;
    }
    let device = object.get("device")?.as_u64()?;
    let inode = object.get("inode")?.as_u64()?;
    if operation == "archive-status" {
        let result = live_show::inspect_leased_identity(Path::new(path), (device, inode), |tx| {
            let raw = memory_rust_catalog::archive_status::cli_pretty(tx, true)?;
            serde_json::from_slice::<Value>(&raw).map_err(|_| LIVE_STATUS_UNAVAILABLE)
        })
        .ok()?;
        return Some(json!({"version":1,"result":result}));
    }
    let status =
        live_show::inspect_leased_identity(Path::new(path), (device, inode), ordinary_status)
            .ok()?;
    let result = if operation == "deny" {
        snapshot_denial::not_configured(&status["sync_status"])
    } else {
        status
    };
    Some(json!({"version":1,"result":result}))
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

fn dispatch(phase: &mut Phase, message: Value, data: &Server) -> Option<Value> {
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
            let tools = match data {
                Server::Snapshot(data) => {
                    let mut tools = vec![tool_schema()];
                    if data.sources.is_some() {
                        tools.push(source_schema());
                    }
                    if data.status.is_some() {
                        tools.push(snapshot_status::schema());
                        tools.extend(snapshot_denial::schemas());
                    }
                    tools
                }
                #[cfg(target_os = "linux")]
                Server::ProtectedLive(_) => native_local_schemas(
                    "Inspect ordinary Memory status in a protected, unbound local WAL archive. No provider is contacted.",
                    "Returns the ordinary retrieval denial for this protected, unbound local WAL archive. No question is sent and no answer or citation is retrieved.",
                ),
                #[cfg(target_os = "linux")]
                Server::ReviewedService(_) => native_local_schemas(
                    "Inspect unbound local archive status through the reviewed isolated service. No provider is contacted.",
                    "Reports local retrieval availability only. No question is sent to the reviewed isolated service or any provider, and no answer or citation is retrieved.",
                ),
            };
            json!({"tools":tools})
        }
        "tools/call" => match data {
            Server::Snapshot(data) => match snapshot_call(params, data) {
                Ok(result) => result,
                Err((code, message)) => return Some(error(id, code, message)),
            },
            #[cfg(target_os = "linux")]
            Server::ProtectedLive(archive) => match local_call(
                params,
                || archive.inspect(protected_status),
                LIVE_STATUS_UNAVAILABLE,
                "Protected local status is unavailable.",
                false,
            ) {
                Ok(result) => result,
                Err((code, message)) => return Some(error(id, code, message)),
            },
            #[cfg(target_os = "linux")]
            Server::ReviewedService(service) => match local_call(
                params,
                || service.status(),
                "isolated_local_scope_unavailable",
                "The reviewed archive is unavailable or outside this local-only service scope.",
                true,
            ) {
                Ok(result) => result,
                Err((code, message)) => return Some(error(id, code, message)),
            },
        },
        _ => return Some(error(id, -32602, "Invalid params")),
    };
    Some(response(id, result))
}

type CallResult = Result<Value, (i32, &'static str)>;
const INVALID_PARAMS: (i32, &str) = (-32602, "Invalid params");

#[cfg(target_os = "linux")]
fn native_local_schemas(status: &str, refusal: &str) -> Vec<Value> {
    let mut schema = snapshot_status::schema();
    schema["description"] = json!(status);
    let mut tools = vec![schema];
    tools.extend(snapshot_denial::schemas().map(|mut tool| {
        tool["description"] = json!(refusal);
        tool
    }));
    tools
}

#[cfg(target_os = "linux")]
fn local_call(
    params: &Map<String, Value>,
    status: impl FnOnce() -> CatalogResult<Value>,
    unavailable_code: &str,
    unavailable_message: &str,
    reviewed: bool,
) -> CallResult {
    let tool = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| names_call(params, name))
        .ok_or(INVALID_PARAMS)?;
    let known = tool == snapshot_status::TOOL || snapshot_denial::TOOLS.contains(&tool);
    if !reviewed && !known {
        return Err(INVALID_PARAMS);
    }
    if reviewed
        && params
            .get("_meta")
            .is_some_and(|v| !(v.is_null() || v.is_object()))
    {
        return Err(INVALID_PARAMS);
    }
    let no_args = json!({});
    let arguments = match params.get("arguments") {
        None => &no_args,
        Some(value) if reviewed && value.is_null() => &no_args,
        Some(value) if value.is_object() => value,
        _ => return Err(INVALID_PARAMS),
    };
    // The scoped endpoint has the same tool-level unknown-name and empty
    // argument handling as the SDK; neither needs a service request.
    let output = match mcp_input::validate(tool, arguments) {
        // A real current-scope read is required for every valid call, even
        // retrieval refusals. Do not cache a previous unbound state.
        Ok(_) => match status() {
            Ok(status) if tool == snapshot_status::TOOL => status,
            Ok(status) => snapshot_denial::not_configured(&status["sync_status"]),
            Err(_) => json!({"error":{
                "code":unavailable_code,
                "message":unavailable_message,
            }}),
        },
        Err(error) => json!({"error":{"code":error.code,"message":error.message}}),
    };
    Ok(tool_result(output))
}

fn snapshot_call(params: &Map<String, Value>, data: &Snapshot) -> CallResult {
    let result = match () {
        () if is_call(params, TOOL) => counts_result(data.counts),
        () if is_call(params, SOURCE_TOOL) && data.sources.is_some() => {
            let Some(Some(sources)) = &data.sources else {
                return Err((-32603, "Snapshot source eligibility unavailable"));
            };
            tool_result(sources.clone())
        }
        () if names_call(params, snapshot_status::TOOL) && data.status.is_some() => {
            let no_args = json!({});
            let arguments = params.get("arguments").unwrap_or(&no_args);
            if !arguments.is_object() {
                return Err(INVALID_PARAMS);
            }
            let status = match mcp_input::validate(snapshot_status::TOOL, arguments) {
                Ok(_) => data.status.clone().expect("checked above"),
                Err(error) => json!({"error":{"code":error.code,"message":error.message}}),
            };
            tool_result(status)
        }
        () if data.status.is_some() => {
            let Some(tool) = snapshot_denial::TOOLS
                .into_iter()
                .find(|tool| names_call(params, tool))
            else {
                return Err(INVALID_PARAMS);
            };
            let no_args = json!({});
            let arguments = params.get("arguments").unwrap_or(&no_args);
            if !arguments.is_object() {
                return Err(INVALID_PARAMS);
            }
            let status = data.status.as_ref().expect("checked above");
            tool_result(snapshot_denial::deny(
                tool,
                arguments,
                &status["sync_status"],
            ))
        }
        _ => return Err(INVALID_PARAMS),
    };
    Ok(result)
}

fn send(output: &mut impl Write, message: Value) -> io::Result<()> {
    writeln!(output, "{message}")?;
    output.flush()
}

fn serve(mut input: impl BufRead, mut output: impl Write, data: Server) -> io::Result<ExitCode> {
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

// This is admission only, not an account authorization or a provider call.
// The configured handler rechecks the current archive and generation before
// every effect. The protected inspector does not migrate or write app data.
#[cfg(target_os = "linux")]
fn configured_mcp_scope(path: &Path) -> Option<CatalogResult<bool>> {
    use rusqlite::OptionalExtension;

    live_show::inspect_cli_owner(path, true, |tx| {
        let setting = |key: &str| -> CatalogResult<Value> {
            let raw: Option<String> = tx
                .query_row(
                    "SELECT CASE WHEN typeof(value)='text' AND length(value)<=65536
                    THEN value ELSE 'invalid' END FROM main.settings WHERE key=?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| "archive_unavailable")?;
            raw.map_or(Ok(Value::Null), |raw| {
                serde_json::from_str(&raw).map_err(|_| "archive_unavailable")
            })
        };
        let notebook = setting("notebook_id")?;
        let Some(id) = notebook.as_str() else {
            return Ok(false);
        };
        if id.is_empty()
            || id.len() > 128
            || !id.as_bytes()[0].is_ascii_alphanumeric()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Ok(false);
        }
        // Python publication observes Docs only for a truthy setting. Keep
        // that entire unsupported family with its established owner.
        let docs = setting("docs_web_session")?;
        let docs_enabled = match docs {
            Value::Null | Value::Bool(false) => false,
            Value::Number(n) => n.as_f64() != Some(0.0),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
            Value::Bool(true) => true,
        };
        if docs_enabled {
            return Ok(false);
        }
        // The configured inventory owner explicitly refuses custom triggers;
        // compatibility retains the ordinary trigger-aware journal path.
        let triggers: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')",
                [],
                |row| row.get(0),
            )
            .map_err(|_| "archive_unavailable")?;
        Ok(!triggers)
    })
}

// Resolve the installed SDK storage profile without starting its bootstrap.
// Refuse ambiguous or escaping paths and never read credential contents.
#[cfg(target_os = "linux")]
fn native_default_storage() -> Option<PathBuf> {
    use std::{fs, path::Component};

    fn canonical_prefix(path: &Path) -> Option<PathBuf> {
        if !path.is_absolute() || path.as_os_str().as_encoded_bytes().len() > 4096 {
            return None;
        }
        let mut pending = Vec::new();
        let mut cursor = path;
        loop {
            match cursor.canonicalize() {
                Ok(mut base) => {
                    for part in pending.into_iter().rev() {
                        base.push(part);
                    }
                    return Some(base);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if fs::symlink_metadata(cursor).is_ok() {
                        return None;
                    }
                    pending.push(cursor.file_name()?.to_owned());
                    cursor = cursor.parent()?;
                }
                Err(_) => return None,
            }
        }
    }

    let home = match env::var_os("NOTEBOOKLM_HOME").filter(|v| !v.is_empty()) {
        Some(v) => {
            let raw = PathBuf::from(v);
            if raw.starts_with("~") {
                PathBuf::from(env::var_os("HOME")?).join(raw.strip_prefix("~").ok()?)
            } else if raw.is_absolute() {
                raw
            } else {
                env::current_dir().ok()?.join(raw)
            }
        }
        None => PathBuf::from(env::var_os("HOME")?).join(".notebooklm"),
    };
    let home = canonical_prefix(&home)?;
    let profile = match env::var("NOTEBOOKLM_PROFILE") {
        Ok(value) if !value.is_empty() => value,
        Err(env::VarError::NotUnicode(_)) => return None,
        _ => {
            let mut raw = Vec::new();
            match fs::File::open(home.join("config.json")) {
                Ok(file) => {
                    file.take(65537).read_to_end(&mut raw).ok()?;
                    if raw.len() > 65536 {
                        return None;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
            serde_json::from_slice::<Value>(&raw)
                .ok()
                .and_then(|config| config["default_profile"].as_str().map(str::to_owned))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "default".to_owned())
        }
    };
    let relative = Path::new(&profile);
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let profiles = canonical_prefix(&home.join("profiles"))?;
    let directory = canonical_prefix(&profiles.join(relative))?;
    if directory == profiles || !directory.starts_with(&profiles) {
        return None;
    }
    let storage = directory.join("storage_state.json");
    let legacy = home.join("storage_state.json");
    if profile == "default" && !storage.exists() && legacy.exists() {
        Some(legacy)
    } else {
        Some(storage)
    }
}

#[cfg(target_os = "linux")]
fn serve_from_installed(archive: PathBuf, legacy_peer: PathBuf, probe: bool) -> ExitCode {
    if !archive.is_absolute() || !legacy_peer.is_absolute() {
        return ExitCode::from(2);
    }
    let Some(storage) = native_default_storage() else {
        if !probe {
            eprintln!("native_mcp_storage_profile_unavailable");
        }
        return ExitCode::from(78);
    };
    // The historical peer argument is accepted for wire compatibility only.
    // No executable is run. All admission and public framing are native.
    serve_configured_native(archive, storage, legacy_peer, probe)
}

// The trusted launcher supplies the already resolved installed interpreter
// and default storage. Unlike the SDK-bootstrap route, public framing and
// classification never start a Python MCP peer. The provider-only adapter
// remains isolated behind the configured handler and its request tickets.
#[cfg(target_os = "linux")]
fn serve_configured_native(
    archive: PathBuf,
    default_storage: PathBuf,
    trusted_python: PathBuf,
    probe: bool,
) -> ExitCode {
    if !archive.is_absolute()
        || !default_storage.is_absolute()
        || !trusted_python.is_absolute()
        || !trusted_python.is_file()
    {
        return ExitCode::from(2);
    }
    let blocked = || {
        if !probe {
            eprintln!("Configured MCP archive unavailable. Check the archive and retry.");
        }
        ExitCode::FAILURE
    };
    let unsupported = || if probe { ExitCode::from(79) } else { blocked() };
    match configured_mcp_scope(&archive) {
        None | Some(Ok(false)) => return unsupported(),
        Some(Err(_)) => return blocked(),
        Some(Ok(true)) => {}
    }
    if !configured_services::admits(&archive, &default_storage, &trusted_python) {
        return unsupported();
    }
    if probe {
        return ExitCode::SUCCESS;
    }
    let handler = configured_services::handler(archive, default_storage, trusted_python);
    // Admission is complete; never select a second public reader.
    match typed_transport::run_native(handler) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => blocked(),
    }
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let mode = args.next();
    #[cfg(target_os = "linux")]
    if mode.as_deref().is_some_and(|mode| {
        mode == "--stdio-configured-native-v1" || mode == "--stdio-configured-native-probe-v1"
    }) {
        let probe = mode.as_deref() == Some("--stdio-configured-native-probe-v1".as_ref());
        let (Some(archive), Some(storage), Some(python), None) =
            (args.next(), args.next(), args.next(), args.next())
        else {
            return ExitCode::from(2);
        };
        return serve_configured_native(archive.into(), storage.into(), python.into(), probe);
    }
    #[cfg(target_os = "linux")]
    if mode.as_deref().is_some_and(|mode| {
        mode == "--stdio-configured-installed-v1" || mode == "--stdio-configured-installed-probe-v1"
    }) {
        let probe = mode.as_deref() == Some("--stdio-configured-installed-probe-v1".as_ref());
        let (Some(archive), Some(bootstrap), None) = (args.next(), args.next(), args.next()) else {
            return ExitCode::from(2);
        };
        return serve_from_installed(archive.into(), bootstrap.into(), probe);
    }
    #[cfg(target_os = "linux")]
    if mode.as_deref() == Some(std::ffi::OsStr::new("--configured-once-v1")) {
        let (Some(archive), Some(storage), Some(python), None) =
            (args.next(), args.next(), args.next(), args.next())
        else {
            return ExitCode::from(2);
        };
        return configured_once::run(archive.into(), storage.into(), python.into());
    }
    #[cfg(target_os = "linux")]
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--stdio-configured-v1")
    {
        let (Some(archive), Some(default_storage), Some(trusted_python)) =
            (args.next(), args.next(), args.next())
        else {
            return ExitCode::from(2);
        };
        let trace_fd = match (args.next(), args.next()) {
            (None, None) => None,
            (Some(value), None) => match value.to_str().and_then(|value| value.parse::<i32>().ok())
            {
                Some(fd) if fd >= 3 => Some(fd),
                _ => return ExitCode::from(2),
            },
            _ => return ExitCode::from(2),
        };
        let archive = PathBuf::from(archive);
        let default_storage = PathBuf::from(default_storage);
        let trusted_python = PathBuf::from(trusted_python);
        if !archive.is_absolute()
            || !default_storage.is_absolute()
            || !trusted_python.is_absolute()
            || !trusted_python.is_file()
        {
            return ExitCode::from(2);
        }
        match configured_mcp_scope(&archive) {
            Some(Ok(true)) => {}
            None | Some(Ok(false)) => return ExitCode::from(2),
            Some(Err(_)) => {
                // Same length as the typed hello, on the inherited private
                // peer only. No bootstrap or public stdin has been read.
                let _ = io::stderr().lock().write_all(b"memory-mcp-block-v1\n");
                return ExitCode::FAILURE;
            }
        }
        if !configured_services::admits(&archive, &default_storage, &trusted_python) {
            // Unsupported shape, still before private bootstrap/public input.
            return ExitCode::from(2);
        }
        // Construct the scoped handler without reading public input. Tool
        // execution remains behind the typed bootstrap gate.
        let handler = configured_services::handler(archive, default_storage, trusted_python);
        return typed_transport::serve_configured(trace_fd, handler);
    }
    #[cfg(target_os = "linux")]
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--ordinary-local-v1" || mode == "--ordinary-local-check-v1")
    {
        let probe = mode.as_deref() == Some(std::ffi::OsStr::new("--ordinary-local-check-v1"));
        let (Some(path), None) = (args.next(), args.next()) else {
            eprintln!("invalid_arguments");
            return ExitCode::from(2);
        };
        return match ordinary_local::Session::open(path.into()) {
            Ok(_) if probe => ExitCode::SUCCESS,
            Ok(session) => ordinary_local::serve(session),
            Err(refusal) => {
                if !probe {
                    eprintln!("{}", refusal.diagnostic());
                }
                ExitCode::from(78)
            }
        };
    }
    #[cfg(target_os = "linux")]
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--stdio-typed-v2")
    {
        let trace_fd = match (args.next(), args.next()) {
            (None, None) => None,
            (Some(value), None) => match value.to_str().and_then(|value| value.parse::<i32>().ok())
            {
                Some(fd) if fd >= 3 => Some(fd),
                _ => return ExitCode::from(2),
            },
            _ => return ExitCode::from(2),
        };
        return typed_transport::serve(trace_fd);
    }
    #[cfg(target_os = "linux")]
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--isolated-socket")
    {
        let parsed = (|| {
            let [path, uid_flag, uid, instance_flag, instance] =
                args.collect::<Vec<_>>().try_into().ok()?;
            if uid_flag != "--isolated-service-uid" || instance_flag != "--isolated-archive-id" {
                return None;
            }
            Some(ReviewedService {
                endpoint: path.into(),
                uid: uid.to_str()?.parse().ok()?,
                archive_identity: instance.into_string().ok()?,
            })
        })();
        let Some(service) = parsed else {
            eprintln!("invalid_arguments");
            return ExitCode::from(2);
        };
        if service.status().is_err() {
            eprintln!("isolated_local_scope_unavailable");
            return ExitCode::FAILURE;
        }
        return stdio(Server::ReviewedService(service));
    }
    #[cfg(target_os = "linux")]
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--stdio-stream-v1")
    {
        let trace_fd = match (args.next(), args.next()) {
            (None, None) => None,
            (Some(value), None) => match value.to_str().and_then(|s| s.parse::<i32>().ok()) {
                Some(fd) if fd >= 3 => Some(fd),
                _ => return ExitCode::from(2),
            },
            _ => return ExitCode::from(2),
        };
        return stdio_relay::stream(trace_fd);
    }
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--stdio-relay-v1")
    {
        let (Some(legacy_peer), Some(archive), None) = (args.next(), args.next(), args.next())
        else {
            eprintln!("invalid_arguments");
            return ExitCode::from(2);
        };
        if !Path::new(&legacy_peer).is_absolute() || !Path::new(&archive).is_absolute() {
            eprintln!("relay_invalid_arguments");
            return ExitCode::from(2);
        }
        #[cfg(target_os = "linux")]
        {
            return match ordinary_local::Session::open(PathBuf::from(&archive)) {
                Ok(session) => ordinary_local::serve(session),
                Err(ordinary_local::AdmissionRefusal::Configured) => {
                    serve_from_installed(archive.into(), legacy_peer.into(), false)
                }
                Err(refusal) => {
                    eprintln!("{}", refusal.diagnostic());
                    ExitCode::from(78)
                }
            };
        }
        #[cfg(not(target_os = "linux"))]
        {
            eprintln!("native_mcp_relay_unavailable");
            return ExitCode::from(78);
        }
    }
    #[cfg(target_os = "linux")]
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--mcp-isolated-protocol")
        && args.next().is_none()
    {
        return match writeln!(io::stdout().lock(), "memory-rust-mcp-isolated-v1") {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    if mode.as_deref().is_some_and(|mode| mode == "--mcp-protocol") && args.next().is_none() {
        return match writeln!(io::stdout().lock(), "memory-rust-mcp-v1") {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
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
    #[cfg(target_os = "linux")]
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--local-read-worker-v1")
        && args.next().is_none()
    {
        return match citation_worker::run(
            io::stdin().lock(),
            io::stdout().lock(),
            citation_worker::ARCHIVE_HELLO,
            leased_status_batch,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--citation-worker-v1")
        && args.next().is_none()
    {
        return match citation_worker::run(
            io::stdin().lock(),
            io::stdout().lock(),
            citation_worker::HELLO,
            citation_candidate::project_scoped_headings,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    if mode.as_deref().is_some_and(|mode| {
        mode == "--project-heading-citations-v1"
            || mode == "--project-heading-citations-v2"
            || mode == "--project-heading-citations-v3"
    }) && args.next().is_none()
    {
        let expected_version = match mode.as_deref().and_then(|mode| mode.to_str()) {
            Some("--project-heading-citations-v1") => 1,
            Some("--project-heading-citations-v2") => 2,
            _ => 3,
        };
        const MAX_CITATION_PACKET: usize = 192 * 1024;
        let mut packet = Vec::new();
        let input = io::stdin()
            .lock()
            .take((MAX_CITATION_PACKET + 1) as u64)
            .read_to_end(&mut packet);
        if input.is_ok() && packet.len() <= MAX_CITATION_PACKET {
            if let Some(projected) =
                serde_json::from_slice::<Value>(&packet)
                    .ok()
                    .and_then(|value| {
                        if value.get("version").and_then(Value::as_u64) != Some(expected_version) {
                            return None;
                        }
                        if expected_version != 1 {
                            citation_candidate::project_scoped_headings(value)
                        } else {
                            citation_candidate::project_heading_digests(&value)
                        }
                    })
            {
                return match send(&mut io::stdout().lock(), projected) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(_) => ExitCode::FAILURE,
                };
            }
        }
        eprintln!("citation_projection_deferred");
        return ExitCode::FAILURE;
    }
    // Private installed-gateway route: the caller keeps its validated Store
    // open for the whole child lifetime. No tool input or credentials travel
    // across this bridge. Read the binding and status in one WAL snapshot.
    #[cfg(target_os = "linux")]
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--leased-local-v1")
    {
        let (Some(path), Some(operation), None) = (args.next(), args.next(), args.next()) else {
            eprintln!("invalid_arguments");
            return ExitCode::from(2);
        };
        if path.is_empty()
            || (operation != "status" && operation != "deny" && operation != "archive-status")
        {
            eprintln!("invalid_arguments");
            return ExitCode::from(2);
        }
        let output = live_show::inspect_leased(Path::new(&path), |tx| {
            if operation == "archive-status" {
                // Only local metrics. The gateway still performs remote
                // inventory verification and owns the whole binding lifecycle.
                let raw = memory_rust_catalog::archive_status::cli_pretty(tx, true)?;
                let result: Value =
                    serde_json::from_slice(&raw).map_err(|_| LIVE_STATUS_UNAVAILABLE)?;
                return Ok(json!({"version": 1, "result": result}));
            }
            let status = ordinary_status(tx)?;
            let result = if operation == "deny" {
                snapshot_denial::not_configured(&status["sync_status"])
            } else {
                status
            };
            Ok(json!({"version": 1, "result": result}))
        });
        return match output {
            Ok(response) => match send(&mut io::stdout().lock(), response) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            },
            Err(_) => {
                eprintln!("{LIVE_STATUS_UNAVAILABLE}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if mode
        .as_deref()
        .is_some_and(|mode| mode == "--protected-live-status")
    {
        let Some(path) = args.next().filter(|path| !path.is_empty()) else {
            eprintln!("invalid_arguments");
            return ExitCode::from(2);
        };
        if args.next().is_some() {
            eprintln!("invalid_arguments");
            return ExitCode::from(2);
        }
        let archive = match live_show::ProtectedArchive::new(path.into()).and_then(|archive| {
            archive.inspect(protected_status)?;
            Ok(archive)
        }) {
            Ok(archive) => archive,
            Err(_) => {
                eprintln!("{LIVE_STATUS_UNAVAILABLE}");
                return ExitCode::FAILURE;
            }
        };
        return stdio(Server::ProtectedLive(archive));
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
    stdio(Server::Snapshot(snapshot))
}

fn stdio(server: Server) -> ExitCode {
    match serve(io::stdin().lock(), io::stdout().lock(), server) {
        Ok(code) => code,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("transport_failed");
            ExitCode::FAILURE
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod local_call_tests {
    use super::*;

    #[test]
    fn reviewed_stdio_normalizes_null_but_requires_fresh_scope_for_valid_tools() {
        let args = json!({"name":"memory_status","arguments":null,"_meta":null});
        let calls = std::cell::Cell::new(0);
        let check = || {
            calls.set(calls.get() + 1);
            Err("held")
        };
        let reply = local_call(args.as_object().unwrap(), check, "held", "Held.", true).unwrap();
        assert_eq!(reply["structuredContent"]["error"]["code"], "held");
        assert_eq!(calls.get(), 1);
        assert!(local_call(args.as_object().unwrap(), check, "held", "Held.", false).is_err());
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn reviewed_stdio_unknown_tool_is_redacted_without_service_access() {
        let ask = |args: Value| {
            local_call(
                args.as_object().unwrap(),
                || panic!("invalid request must not access local service"),
                "held",
                "Held.",
                true,
            )
        };
        let result = ask(json!({"name":"SYNTHETIC_UNKNOWN_TOOL","arguments":null})).unwrap();
        assert_eq!(result["structuredContent"]["error"]["code"], "unknown_tool");
        assert!(!result.to_string().contains("SYNTHETIC_UNKNOWN_TOOL"));
        assert!(ask(json!({"name":"memory_status","arguments":[]})).is_err());
        assert!(ask(json!({"name":"memory_status","_meta":"invalid"})).is_err());
    }
}
