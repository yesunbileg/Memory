//! Evaluated typed provider bridge. Public RPC identities and protocol frames
//! stay in Rust; the authenticated in-process application's private peer sees
//! only validated {token, name, arguments} calls and token cancellation.
use memory_rust_catalog::mcp_input;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::{fd::AsFd, unix::net::UnixStream},
    process::ExitCode,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

#[path = "mcp_configured_dispatch.rs"]
pub(super) mod configured_dispatch;

const LIMIT: usize = 4 * 1024 * 1024;
const MAX_ACTIVE: usize = 32;
const MAX_TOOLS: usize = 64;
const MAX_CONTROLS: usize = 16;
const MAX_CONTROL_BURST: usize = 4;
// Sum retained public IDs and not-yet-dispatched private bytes. The bounded
// reader and current writer each have at most one additional bounded frame.
const MAX_STAGED_BYTES: usize = 8 * 1024 * 1024;
const MAX_INTEGER_ID_DIGITS: usize = 4300;
const MAX_RESYNC: usize = 16 * 1024 * 1024;
const MAX_LARGE_RESULT: usize = 16 * 1024 * 1024;
const MAX_LARGE_RETAINED: usize = 24 * 1024 * 1024;
const RESULT_CHUNK: usize = 64 * 1024;
const LATEST: &str = "2025-11-25";
pub(super) const VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", LATEST];

pub(super) fn line(input: &mut impl BufRead, bytes: &mut Vec<u8>) -> io::Result<bool> {
    bytes.clear();
    if input.take(LIMIT as u64 + 1).read_until(b'\n', bytes)? == 0 {
        return Ok(false);
    }
    if bytes.len() > LIMIT || !bytes.ends_with(b"\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid frame size",
        ));
    }
    Ok(true)
}

// Called after the bounded reader found a prefix without a newline. Never
// inspect or buffer the discarded bytes, and never mistake them for a frame.
pub(super) fn resync(input: &mut impl BufRead) -> io::Result<bool> {
    let mut remaining = MAX_RESYNC;
    while remaining > 0 {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(false);
        }
        let available = chunk.len().min(remaining);
        if let Some(end) = chunk[..available].iter().position(|byte| *byte == b'\n') {
            input.consume(end + 1);
            return Ok(true);
        }
        input.consume(available);
        remaining -= available;
    }
    Ok(false)
}

fn private_frame(value: &Value) -> serde_json::Result<Option<Vec<u8>>> {
    let mut frame = serde_json::to_vec(value)?;
    if frame.len() >= LIMIT {
        return Ok(None);
    }
    frame.push(b'\n');
    Ok(Some(frame))
}

#[derive(Clone, Serialize)]
#[serde(untagged)]
pub(super) enum PublicId {
    Text(String),
    Integer(Box<RawValue>),
}

impl PartialEq for PublicId {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::Integer(a), Self::Integer(b)) => a.get() == b.get(),
            _ => false,
        }
    }
}

impl Eq for PublicId {}

impl std::hash::Hash for PublicId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            Self::Text(value) => {
                std::hash::Hash::hash(&0_u8, state);
                std::hash::Hash::hash(value, state);
            }
            Self::Integer(value) => {
                std::hash::Hash::hash(&1_u8, state);
                std::hash::Hash::hash(value.get(), state);
            }
        }
    }
}

pub(super) fn public_error<'a>(id: &'a PublicId, code: i32, message: &str) -> PublicResponse<'a> {
    PublicResponse::Error {
        jsonrpc: "2.0",
        id,
        error: json!({"code":code,"message":message}),
    }
}

pub(super) fn public_id(raw: Option<&&RawValue>) -> Result<Option<PublicId>, ()> {
    let Some(raw) = raw else { return Ok(None) };
    let lexeme = raw.get();
    if lexeme.starts_with('"') {
        return serde_json::from_str::<String>(lexeme)
            .map(|decoded| Some(PublicId::Text(decoded)))
            .map_err(|_| ());
    }
    let digits = lexeme.strip_prefix('-').unwrap_or(lexeme);
    // RawValue already checked the JSON grammar. SDK integer identifiers
    // exclude bools, floats, exponents, objects and arrays; never coerce them.
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(None);
    }
    if digits.len() > MAX_INTEGER_ID_DIGITS {
        return Err(());
    }
    // CPython's int model normalizes JSON -0; its cancellation can use either
    // spelling, while a text identifier "0" remains a distinct key.
    let exact = if lexeme == "-0" {
        serde_json::from_str::<&RawValue>("0")
            .map_err(|_| ())?
            .to_owned()
    } else {
        (*raw).to_owned()
    };
    Ok(Some(PublicId::Integer(exact)))
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum PublicResponse<'a> {
    Result {
        jsonrpc: &'static str,
        id: &'a PublicId,
        result: Value,
    },
    Error {
        jsonrpc: &'static str,
        id: &'a PublicId,
        error: Value,
    },
}

// Mirror gateway.py's CallToolResult field order and json.dumps text.
fn unknown_tool_reply(
    id: &PublicId,
    error: &mcp_input::ValidationError,
) -> serde_json::Result<Box<RawValue>> {
    let code = serde_json::to_string(error.code)?;
    let message = serde_json::to_string(error.message)?;
    let text = format!(r#"{{"error": {{"code": {code}, "message": {message}}}}}"#);
    let payload = format!(
        r#"{{"content":[{{"type":"text","text":{}}}],"structuredContent":{{"error":{{"code":{code},"message":{message}}}}},"isError":true}}"#,
        serde_json::to_string(&text)?,
    );
    let result = RawValue::from_string(payload)?;
    serde_json::value::to_raw_value(&PublicResult {
        jsonrpc: "2.0",
        id,
        result: &result,
    })
}

fn tool_failure<'a>(id: &'a PublicId, code: &str, message: &str) -> PublicResponse<'a> {
    let body = json!({"error":{
        "code":code,
        "message":message
    }});
    result(
        id,
        json!({
            "content":[{"type":"text","text":body.to_string()}],
            "structuredContent":body,"isError":true
        }),
    )
}

pub(super) fn send(output: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *output, value)?;
    output.write_all(b"\n")?;
    output.flush()
}

pub(super) fn invalid(id: &PublicId) -> PublicResponse<'_> {
    PublicResponse::Error {
        jsonrpc: "2.0",
        id,
        error: json!({
            "code":-32602,"message":"Invalid request parameters","data":""
        }),
    }
}

fn overloaded(id: &PublicId) -> PublicResponse<'_> {
    PublicResponse::Error {
        jsonrpc: "2.0",
        id,
        error: json!({"code":-32000,"message":"Too many pending requests; retry after an earlier request completes"}),
    }
}

pub(super) fn unsupported(id: &PublicId) -> PublicResponse<'_> {
    PublicResponse::Error {
        jsonrpc: "2.0",
        id,
        error: json!({
            "code":-32601,"message":"Method not found"
        }),
    }
}

fn cancelled_reply(id: &PublicId) -> PublicResponse<'_> {
    PublicResponse::Error {
        jsonrpc: "2.0",
        id,
        error: json!({
            "code":0,"message":"Request cancelled"
        }),
    }
}

fn shape_id(value: &Value) -> bool {
    value.is_string() || value.is_i64() || value.is_u64()
}

fn optional(value: &Value, predicate: fn(&Value) -> bool) -> bool {
    value.is_null() || predicate(value)
}

fn request_params(params: &Value) -> bool {
    optional(params, Value::is_object)
        && optional(&params["task"], Value::is_object)
        && optional(&params["task"]["ttl"], |ttl| ttl.is_i64() || ttl.is_u64())
        && optional(&params["_meta"], Value::is_object)
        && optional(&params["_meta"]["progressToken"], |token| {
            shape_id(token)
                || token.is_boolean()
                || token.as_f64().is_some_and(|value| value.fract() == 0.0)
        })
}

pub(super) fn fields(raw: &str) -> Option<HashMap<String, &RawValue>> {
    match raw.as_bytes().first() {
        Some(b'{') => serde_json::from_str(raw).ok(),
        _ if raw == "null" => Some(HashMap::new()),
        _ => None,
    }
}

fn optional_raw(
    object: &HashMap<String, &RawValue>,
    name: &str,
    predicate: impl FnOnce(&str) -> bool,
) -> bool {
    object
        .get(name)
        .is_none_or(|raw| raw.get() == "null" || predicate(raw.get()))
}

fn raw_integer(raw: &str) -> Option<bool> {
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(digits.len() <= MAX_INTEGER_ID_DIGITS)
}

fn raw_string(raw: &str) -> bool {
    raw.starts_with('"') && serde_json::from_str::<String>(raw).is_ok()
}

fn progress_token(raw: &str) -> bool {
    if raw_string(raw) || matches!(raw, "true" | "false") {
        return true;
    }
    if let Some(bounded) = raw_integer(raw) {
        return bounded;
    }
    // The pinned SDK's lax integer alternative admits fractional notation
    // only if it resolves to an integral float strictly inside signed i64.
    raw.parse::<f64>().is_ok_and(|n| {
        let upper = (1u64 << 63) as f64;
        n > -upper && n < upper && n.fract() == 0.0
    })
}

pub(super) fn control_params(raw: &str, list: bool) -> bool {
    let Some(params) = fields(raw) else {
        return false;
    };
    control_fields(&params, list)
}

fn control_fields(params: &HashMap<String, &RawValue>, list: bool) -> bool {
    optional_raw(params, "task", |task| {
        fields(task)
            .is_some_and(|task| optional_raw(&task, "ttl", |ttl| raw_integer(ttl) == Some(true)))
    }) && optional_raw(params, "_meta", |meta| {
        fields(meta).is_some_and(|meta| optional_raw(&meta, "progressToken", progress_token))
    }) && (!list || optional_raw(params, "cursor", raw_string))
}

// Decode only provider-owned fields. Public metadata is validated as raw JSON
// and discarded, including integers beyond serde_json Value's numeric range.
pub(super) fn call_params(
    raw: &str,
) -> serde_json::Result<Option<(String, serde_json::Map<String, Value>)>> {
    let Some(params) = fields(raw) else {
        return Ok(None);
    };
    if !control_fields(&params, false) {
        return Ok(None);
    }
    let Some(name) = params
        .get("name")
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
    else {
        return Ok(None);
    };
    let arguments = match params.get("arguments") {
        Some(raw) => serde_json::from_str::<Value>(raw.get())?,
        None => Value::Null,
    };
    match arguments {
        Value::Null => Ok(Some((name, serde_json::Map::new()))),
        Value::Object(arguments) => Ok(Some((name, arguments))),
        _ => Ok(None),
    }
}

// The pinned SDK has these paginated request envelopes even when the server
// exposes no corresponding capability. No application classifier is needed.
pub(super) fn native_unsupported_list(method: &str, init: &Value) -> bool {
    let capability = match method {
        "resources/list" | "resources/templates/list" => "resources",
        "prompts/list" => "prompts",
        _ => return false,
    };
    init["capabilities"][capability].is_null()
}

// Only the simplest pinned paginated envelope is owned here. Unfamiliar
// metadata, fields or capabilities still go through the existing SDK path.
fn owns_tasks_list(method: &str, params: &Value) -> bool {
    method == "tasks/list"
        && (params.is_null()
            || params.as_object().is_some_and(|fields| {
                fields
                    .iter()
                    .all(|(name, value)| name == "cursor" && (value.is_null() || value.is_string()))
            }))
}

#[derive(Clone, Copy, Default)]
struct NativeUnsupportedControls {
    list: bool,
    by_id: bool,
    logging_set_level: bool,
}

impl NativeUnsupportedControls {
    fn owns(self, method: &str, params: &Value) -> bool {
        // The pinned SDK accepts these exact level strings. Other request
        // shapes remain with its classifier, and no logging capability is
        // implied by this native Method not found response.
        if self.logging_set_level
            && method == "logging/setLevel"
            && params.as_object().is_some_and(|fields| {
                fields.len() == 1
                    && fields
                        .get("level")
                        .and_then(Value::as_str)
                        .is_some_and(|level| {
                            matches!(
                                level,
                                "debug"
                                    | "info"
                                    | "notice"
                                    | "warning"
                                    | "error"
                                    | "critical"
                                    | "alert"
                                    | "emergency"
                            )
                        })
            })
        {
            return true;
        }
        if self.list && owns_tasks_list(method, params) {
            return true;
        }
        // These three pinned SDK request classes require a string taskId.
        // Metadata, additional fields and malformed shapes stay SDK-owned.
        self.by_id
            && matches!(method, "tasks/get" | "tasks/result" | "tasks/cancel")
            && params.as_object().is_some_and(|fields| {
                fields.len() == 1 && fields.get("taskId").is_some_and(Value::is_string)
            })
    }
}

pub(super) fn result(id: &PublicId, result: Value) -> PublicResponse<'_> {
    PublicResponse::Result {
        jsonrpc: "2.0",
        id,
        result,
    }
}

pub(super) fn malformed() -> Value {
    json!({"jsonrpc":"2.0","method":"notifications/message","params":{
        "level":"error","logger":"mcp.server.exception_handler","data":"Internal Server Error"
    }})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateReply<'a> {
    token: u64,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    cancelled: Option<bool>,
    result_too_large: Option<bool>,
    valid_request: Option<bool>,
    result_begin: Option<usize>,
    result_chunk: Option<usize>,
}

impl<'a> PrivateReply<'a> {
    fn payload(&self) -> io::Result<ReplyKind<'a>> {
        match (
            self.result,
            self.cancelled,
            self.result_too_large,
            self.valid_request,
            self.result_begin,
            self.result_chunk,
        ) {
            (Some(raw), None, None, None, None, None) if raw.get().starts_with('{') => {
                Ok(ReplyKind::Result(raw))
            }
            (None, Some(true), None, None, None, None) => Ok(ReplyKind::Cancelled),
            (None, None, Some(true), None, None, None) => Ok(ReplyKind::Oversized),
            (None, None, None, Some(valid), None, None) => Ok(ReplyKind::Control(valid)),
            (None, None, None, None, Some(size), None) => Ok(ReplyKind::Begin(size)),
            (None, None, None, None, None, Some(size)) => Ok(ReplyKind::Chunk(size)),
            _ => Err(io::Error::other("bad private result")),
        }
    }
}

enum ReplyKind<'a> {
    Result(&'a RawValue),
    Cancelled,
    Oversized,
    InvalidLarge,
    Control(bool),
    Begin(usize),
    Chunk(usize),
}

struct LargeReply {
    expected: usize,
    received: usize,
    payload: Option<Vec<u8>>,
}

enum ChunkProgress {
    More,
    Finished(Option<Vec<u8>>),
}

#[derive(Default)]
struct LargeInbox {
    replies: HashMap<u64, LargeReply>,
    retained: usize,
}

impl LargeInbox {
    fn begin(&mut self, token: u64, expected: usize, cancelled: bool) -> io::Result<()> {
        if !(1..=MAX_LARGE_RESULT).contains(&expected) || self.replies.contains_key(&token) {
            return Err(io::Error::other("invalid private result size"));
        }
        let payload = if !cancelled && self.retained + expected <= MAX_LARGE_RETAINED {
            self.retained += expected;
            Some(Vec::with_capacity(expected))
        } else {
            None
        };
        self.replies.insert(
            token,
            LargeReply {
                expected,
                received: 0,
                payload,
            },
        );
        Ok(())
    }

    // Cancellation ends the public result, not the private stream framing.
    // Release its allocation once, keeping the manifest and byte counters so
    // any in-flight chunks can still be validated and drained until the ack.
    fn discard_payload(&mut self, token: u64) {
        if let Some(reply) = self.replies.get_mut(&token) {
            if reply.payload.take().is_some() {
                self.retained -= reply.expected;
            }
        }
    }

    fn drop_reply(&mut self, token: u64) -> Option<Vec<u8>> {
        let reply = self.replies.remove(&token)?;
        if reply.payload.is_some() {
            self.retained -= reply.expected;
        }
        reply.payload
    }

    fn chunk(
        &mut self,
        token: u64,
        size: usize,
        input: &mut impl Read,
        scratch: &mut [u8],
    ) -> io::Result<ChunkProgress> {
        let reply = self
            .replies
            .get_mut(&token)
            .ok_or_else(|| io::Error::other("private chunk without manifest"))?;
        if size == 0 || size > scratch.len() || size > reply.expected - reply.received {
            return Err(io::Error::other("invalid private chunk size"));
        }
        if let Some(payload) = reply.payload.as_mut() {
            // Keep the full response private until validation, but read directly
            // into its bounded destination rather than copy through scratch.
            let before = payload.len();
            payload.resize(before + size, 0);
            input.read_exact(&mut payload[before..])?;
        } else {
            input.read_exact(&mut scratch[..size])?;
        }
        reply.received += size;
        if reply.received == reply.expected {
            Ok(ChunkProgress::Finished(self.drop_reply(token)))
        } else {
            Ok(ChunkProgress::More)
        }
    }
}

// RawValue preserves whitespace, but MCP stdio must emit exactly one line.
// Validate the complete received object before writing any public bytes.
fn validate_large(payload: &[u8]) -> Option<&RawValue> {
    if payload.first() != Some(&b'{') || payload.contains(&b'\n') || payload.contains(&b'\r') {
        return None;
    }
    serde_json::from_slice(payload).ok()
}

#[derive(Serialize)]
struct PublicResult<'a> {
    jsonrpc: &'static str,
    id: &'a PublicId,
    result: &'a RawValue,
}

enum NativeReply {
    UnknownTool(mcp_input::ValidationError),
    UnsupportedControl,
}

struct Entry {
    id: PublicId,
    id_bytes: usize,
    classify: bool,
    active: bool,
    cancelled: bool,
    emitting: bool,
    started: Option<Instant>,
    native_reply: Option<NativeReply>,
}

#[derive(Default)]
struct Pending {
    sequence: u64,
    calls: HashMap<u64, Entry>,
    tooling: VecDeque<(u64, Vec<u8>)>,
    controls: VecDeque<(u64, Vec<u8>)>,
    cancels: VecDeque<u64>,
    ready_native: VecDeque<u64>,
    active_tools: usize,
    tools_count: usize,
    controls_count: usize,
    controls_since_tool: usize,
    retained_bytes: usize,
    closed: bool,
    configured: configured_dispatch::Dispatch,
}

impl Pending {
    fn remove(&mut self, token: u64) -> Option<Entry> {
        let entry = self.calls.remove(&token)?;
        self.retained_bytes -= entry.id_bytes;
        if entry.classify {
            self.controls_count -= 1;
        } else {
            self.tools_count -= 1;
            if entry.active {
                self.active_tools -= 1;
            }
        }
        Some(entry)
    }
}

#[derive(Default)]
struct Front {
    state: Mutex<Pending>,
    changed: Condvar,
    configured_handler: Option<Arc<configured_dispatch::Handler>>,
    native_only: bool,
}

enum Admission {
    Accepted,
    Invalid,
    Full,
}

impl Front {
    fn lock(&self) -> io::Result<MutexGuard<'_, Pending>> {
        self.state.lock().map_err(|_| io::Error::other("pending"))
    }

    fn lock_configured_admission(&self) -> io::Result<MutexGuard<'_, Pending>> {
        let state = self.lock()?;
        if !state.configured.emitting() {
            return Ok(state);
        }
        // The client may have read the terminal line before the writer records
        // Emitted. Synchronize with that write, not with provider cleanup.
        // Match the writer's stdout -> state lock order.
        drop(state);
        let _output = io::stdout().lock();
        self.lock()
    }

    fn owns_configured(&self, id: &PublicId) -> io::Result<bool> {
        let mut state = self.lock_configured_admission()?;
        state.configured.retire();
        Ok(state.configured.owns(id))
    }

    fn admit_tool(
        &self,
        id: &PublicId,
        started: Option<Instant>,
        name: String,
        arguments: serde_json::Map<String, Value>,
    ) -> io::Result<Admission> {
        if let Some(handler) = self
            .configured_handler
            .as_ref()
            .filter(|_| self.native_only || configured_dispatch::handles(&name))
        {
            let mut state = self.lock_configured_admission()?;
            if state.calls.values().any(|entry| entry.id == *id) {
                return Ok(Admission::Invalid);
            }
            if state.closed {
                return Ok(Admission::Full);
            }
            // A known tool in configured mode never falls through to the
            // legacy peer after refusal, cancellation or an uncertain result.
            return Ok(state.configured.admit(
                id,
                Arc::clone(handler),
                name,
                arguments,
                configured_dispatch::TIMEOUT,
            ));
        }
        let arguments = Value::Object(arguments);
        let unknown = if self.configured_handler.is_some() {
            // Do not turn a mismatch between the dispatch table and validator
            // into a native rejection of a known tool.
            match mcp_input::validate(&name, &arguments) {
                Err(error) if error.code == "unknown_tool" => Some(NativeReply::UnknownTool(error)),
                _ => None,
            }
        } else {
            None
        };
        self.admit_entry(
            id,
            false,
            started,
            unknown,
            |token| json!({"op":"call", "token":token, "name":name, "arguments":arguments}),
        )
    }

    fn admit(
        &self,
        id: &PublicId,
        classify: bool,
        started: Option<Instant>,
        frame: impl FnOnce(u64) -> Value,
    ) -> io::Result<Admission> {
        self.admit_entry(id, classify, started, None, frame)
    }

    fn admit_control(
        &self,
        id: &PublicId,
        started: Option<Instant>,
        method: &str,
        params: &Value,
        native_controls: NativeUnsupportedControls,
    ) -> io::Result<Admission> {
        let frame = |token| {
            json!({
                "op":"classify","token":token,"method":method,"params":params,
            })
        };
        if native_controls.owns(method, params) {
            self.admit_entry(
                id,
                true,
                started,
                Some(NativeReply::UnsupportedControl),
                frame,
            )
        } else {
            self.admit(id, true, started, frame)
        }
    }

    fn admit_entry(
        &self,
        id: &PublicId,
        classify: bool,
        started: Option<Instant>,
        native_reply: Option<NativeReply>,
        frame: impl FnOnce(u64) -> Value,
    ) -> io::Result<Admission> {
        let mut state = self.lock()?;
        state.configured.retire();
        if state.configured.owns(id) || state.calls.values().any(|entry| entry.id == *id) {
            return Ok(Admission::Invalid);
        }
        if state.closed
            || (!classify && state.tools_count == MAX_TOOLS)
            || (classify && state.controls_count == MAX_CONTROLS)
        {
            return Ok(Admission::Full);
        }
        let sequence = state
            .sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("sequence exhausted"))?;
        let Some(frame) = private_frame(&frame(sequence))? else {
            return Ok(Admission::Invalid);
        };
        let id_bytes = match id {
            PublicId::Text(text) => text.len(),
            PublicId::Integer(integer) => integer.get().len(),
        };
        if state.retained_bytes + frame.len() + id_bytes > MAX_STAGED_BYTES {
            return Ok(Admission::Full);
        }
        state.sequence = sequence;
        state.retained_bytes += frame.len() + id_bytes;
        state.calls.insert(
            sequence,
            Entry {
                id: id.clone(),
                id_bytes,
                classify,
                active: false,
                cancelled: false,
                emitting: false,
                started,
                native_reply,
            },
        );
        if classify {
            state.controls_count += 1;
            state.controls.push_back((sequence, frame));
        } else {
            state.tools_count += 1;
            state.tooling.push_back((sequence, frame));
        }
        self.changed.notify_one();
        Ok(Admission::Accepted)
    }

    fn cancel(&self, id: &PublicId) -> io::Result<Option<PublicId>> {
        let mut state = self.lock()?;
        if state.configured.cancel(id) {
            return Ok(None); // the output worker owns the single cancellation reply
        }
        let Some((token, active)) = state
            .calls
            .iter()
            .find(|(_, entry)| {
                entry.id == *id && !entry.cancelled && !entry.classify && !entry.emitting
            })
            .map(|(token, entry)| (*token, entry.active))
        else {
            return Ok(None);
        };
        if active {
            let entry = state.calls.get_mut(&token).expect("present");
            entry.cancelled = true;
            if entry.native_reply.is_none() {
                state.cancels.push_back(token);
            }
            self.changed.notify_one();
            return Ok(None);
        }
        // Staged requests never touch the provider. Return their public
        // cancellation immediately without replaying them through Python.
        let index = state
            .tooling
            .iter()
            .position(|(queued, _)| *queued == token)
            .ok_or_else(|| io::Error::other("staged request absent"))?;
        let (_, frame) = state.tooling.remove(index).expect("checked index");
        state.retained_bytes -= frame.len();
        Ok(state.remove(token).map(|entry| entry.id))
    }

    fn next(&self) -> io::Result<Option<Vec<u8>>> {
        let mut state = self.lock()?;
        loop {
            if state.closed {
                return Ok(None);
            }
            if let Some(token) = state.cancels.pop_front() {
                return Ok(private_frame(&json!({"op":"cancel","token":token}))?);
            }
            let tool_ready = state.active_tools < MAX_ACTIVE && !state.tooling.is_empty();
            let classify = !state.controls.is_empty()
                && (!tool_ready || state.controls_since_tool < MAX_CONTROL_BURST);
            let queued = if classify {
                state.controls_since_tool = (state.controls_since_tool + 1).min(MAX_CONTROL_BURST);
                state.controls.pop_front()
            } else if tool_ready {
                state.controls_since_tool = 0;
                state.tooling.pop_front()
            } else {
                None
            };
            if let Some((token, frame)) = queued {
                state.retained_bytes -= frame.len();
                let entry = state
                    .calls
                    .get_mut(&token)
                    .ok_or_else(|| io::Error::other("unpaired request"))?;
                entry.active = true;
                let native = entry.native_reply.is_some();
                if !classify {
                    state.active_tools += 1;
                }
                if native {
                    // The original frame was retained for admission limits and
                    // queue fairness, but never leaves this process.
                    state.ready_native.push_back(token);
                    continue;
                }
                return Ok(Some(frame));
            }
            state = self
                .changed
                .wait(state)
                .map_err(|_| io::Error::other("pending"))?;
        }
    }

    fn close(&self) {
        if let Ok(mut state) = self.lock() {
            state.closed = true;
            state.configured.close();
            self.changed.notify_all();
        }
    }
}

fn private_output(mut peer: UnixStream, front: &Front) -> io::Result<()> {
    while let Some(frame) = front.next()? {
        peer.write_all(&frame)?;
    }
    Ok(())
}

// Never poll or wait for a configured ticket on the public reader. Reserve
// stdout before claiming emission; cancellation received before this commit
// point always wins, even when a successful result is already queued.
fn configured_output(front: &Front) -> io::Result<()> {
    loop {
        {
            let mut output = io::stdout().lock();
            let mut state = front.lock()?;
            if state.closed {
                return Ok(());
            }
            if let Some(emission) = state.configured.poll() {
                drop(state);
                emission.write(&mut output)?;
                front.lock()?.configured.emitted();
            } else if let Some(token) = state.ready_native.pop_front() {
                let entry = state
                    .calls
                    .get_mut(&token)
                    .ok_or_else(|| io::Error::other("unpaired native result"))?;
                entry.emitting = true;
                let id = entry.id.clone();
                let cancelled = entry.cancelled;
                let reply = entry.native_reply.take().expect("queued native reply");
                drop(state);
                if cancelled {
                    send(&mut output, &cancelled_reply(&id))?;
                } else {
                    match reply {
                        NativeReply::UnknownTool(error) => {
                            send(&mut output, &unknown_tool_reply(&id, &error)?)?;
                        }
                        NativeReply::UnsupportedControl => send(&mut output, &unsupported(&id))?,
                    }
                }
                front.lock()?.remove(token);
                front.changed.notify_one();
                continue;
            }
        }
        thread::sleep(configured_dispatch::POLL);
    }
}

// Off the public reader. Fail closed if a direct child has not been reaped
// or its operation has not left by the bounded shutdown grace period.
fn settle_configured(front: &Front) -> io::Result<()> {
    front.close();
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        if front.lock()?.configured.settled() {
            return Ok(());
        }
        if Instant::now() >= until {
            return Err(io::Error::other("configured request cleanup incomplete"));
        }
        thread::sleep(configured_dispatch::POLL);
    }
}

fn public(
    mut input: impl BufRead,
    front: &Front,
    init: Value,
    tools: &RawValue,
    profiling: bool,
    native_controls: NativeUnsupportedControls,
) -> io::Result<()> {
    let mut initialized = false;
    let mut bytes = Vec::new();
    loop {
        match line(&mut input, &mut bytes) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                send(&mut io::stdout().lock(), &malformed())?;
                if bytes.last() == Some(&b'\n') || resync(&mut input)? {
                    continue;
                }
                // No delimiter within the recoverable tail budget.
                return Err(error);
            }
            Err(error) => return Err(error),
        }
        let started = profiling.then(Instant::now);
        let Ok(message) = serde_json::from_slice::<HashMap<String, &RawValue>>(&bytes) else {
            send(&mut io::stdout().lock(), &malformed())?;
            continue;
        };
        let jsonrpc = message
            .get("jsonrpc")
            .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
        let method = message
            .get("method")
            .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
        let params_raw = message.get("params").map(|raw| raw.get()).unwrap_or("null");
        let Ok(id) = public_id(message.get("id")) else {
            send(&mut io::stdout().lock(), &malformed())?;
            continue;
        };
        if jsonrpc.as_deref() != Some("2.0")
            || method.is_none()
            || !(params_raw == "null" || params_raw.starts_with('{'))
        {
            send(&mut io::stdout().lock(), &malformed())?;
            continue;
        }
        let method = method.as_deref().expect("checked");
        // Cancellation's public target uses the same lossless strict ID
        // decoder as the original request. Do not send either ID to Python.
        if id.is_none() && method == "notifications/cancelled" {
            if front.configured_handler.is_some() {
                let Ok(target) = configured_dispatch::cancellation_target(&bytes) else {
                    send(&mut io::stdout().lock(), &malformed())?;
                    continue;
                };
                if let Some(target) = target {
                    if let Some(cancelled) = front.cancel(&target)? {
                        send(&mut io::stdout().lock(), &cancelled_reply(&cancelled))?;
                    }
                }
                continue;
            }
            if let Ok(params) = serde_json::from_str::<HashMap<String, &RawValue>>(params_raw) {
                let Ok(target) = public_id(params.get("requestId")) else {
                    send(&mut io::stdout().lock(), &malformed())?;
                    continue;
                };
                let reason_ok = params.get("reason").is_none_or(|raw| {
                    raw.get() == "null" || serde_json::from_str::<String>(raw.get()).is_ok()
                });
                let meta_ok = params
                    .get("_meta")
                    .is_none_or(|raw| raw.get() == "null" || raw.get().starts_with('{'));
                if let Some(target) = target.filter(|_| reason_ok && meta_ok) {
                    if let Some(cancelled) = front.cancel(&target)? {
                        send(&mut io::stdout().lock(), &cancelled_reply(&cancelled))?;
                    }
                }
            }
            continue;
        }
        if let Some(id) = id.as_ref() {
            if front.configured_handler.is_some() && front.owns_configured(id)? {
                send(&mut io::stdout().lock(), &invalid(id))?;
                continue;
            }
            if matches!(method, "ping" | "tools/list") {
                let list = method == "tools/list";
                let mut output = io::stdout().lock();
                if (list && !initialized) || !control_params(params_raw, list) {
                    send(&mut output, &invalid(id))?;
                } else if list {
                    send(
                        &mut output,
                        &PublicResult {
                            jsonrpc: "2.0",
                            id,
                            result: tools,
                        },
                    )?;
                } else {
                    send(&mut output, &result(id, json!({})))?;
                }
                continue;
            }
        }
        if let Some(id) = id.as_ref() {
            if method == "tools/call" {
                let response = match call_params(params_raw) {
                    Ok(Some((name, arguments))) if initialized => {
                        match front.admit_tool(id, started, name, arguments)? {
                            Admission::Accepted => continue,
                            Admission::Invalid => invalid(id),
                            Admission::Full => overloaded(id),
                        }
                    }
                    Ok(_) => invalid(id),
                    Err(_) => {
                        send(&mut io::stdout().lock(), &malformed())?;
                        continue;
                    }
                };
                send(&mut io::stdout().lock(), &response)?;
                continue;
            }
            if native_unsupported_list(method, &init) {
                let response = if initialized && control_params(params_raw, true) {
                    unsupported(id)
                } else {
                    invalid(id)
                };
                send(&mut io::stdout().lock(), &response)?;
                continue;
            }
        }
        let Ok(params) = serde_json::from_str::<Value>(params_raw) else {
            send(&mut io::stdout().lock(), &malformed())?;
            continue;
        };
        let Some(id) = id.as_ref() else {
            if method == "notifications/initialized" && optional(&params["_meta"], Value::is_object)
            {
                initialized = true;
            }
            continue;
        };
        let params = &params;
        let response = match method {
            "initialize"
                if request_params(params)
                    && params["protocolVersion"].is_string()
                    && params["capabilities"].is_object()
                    && params["clientInfo"]["name"].is_string()
                    && params["clientInfo"]["version"].is_string() =>
            {
                let wanted = params["protocolVersion"].as_str().expect("checked");
                let mut reply = init.clone();
                reply["protocolVersion"] = json!(if VERSIONS.contains(&wanted) {
                    wanted
                } else {
                    LATEST
                });
                initialized = true;
                result(id, reply)
            }
            method
                if initialized
                    && !matches!(method, "initialize" | "ping" | "tools/list" | "tools/call") =>
            {
                if front.native_only {
                    let response = if native_controls.owns(method, params) {
                        unsupported(id)
                    } else {
                        invalid(id)
                    };
                    send(&mut io::stdout().lock(), &response)?;
                    continue;
                }
                // Non-native envelopes still need the pinned SDK's exact
                // method-specific validation. The peer returns one Boolean.
                match front.admit_control(id, started, method, params, native_controls)? {
                    Admission::Accepted => continue,
                    Admission::Invalid => invalid(id),
                    Admission::Full => overloaded(id),
                }
            }
            _ => invalid(id),
        };
        send(&mut io::stdout().lock(), &response)?;
    }
}

fn run(
    trace: Option<std::fs::File>,
    configured: Option<Arc<configured_dispatch::Handler>>,
) -> io::Result<()> {
    // Only an inherited anonymous connection can release the stdio gate.
    let mut peer = UnixStream::from(io::stderr().as_fd().try_clone_to_owned()?);
    peer.set_read_timeout(Some(Duration::from_millis(350)))?;
    peer.set_write_timeout(Some(Duration::from_millis(350)))?;
    peer.write_all(b"memory-mcp-typed-v2\n")?;
    let mut input = BufReader::new(peer);
    let mut bytes = Vec::new();
    if !line(&mut input, &mut bytes)? {
        return Err(io::Error::other("gate closed"));
    }
    let startup: Value = serde_json::from_slice(&bytes)?;
    run_peer(input, bytes, startup, trace, configured)
}

pub(super) fn run_peer(
    input: BufReader<UnixStream>,
    bytes: Vec<u8>,
    startup: Value,
    trace: Option<std::fs::File>,
    configured: Option<Arc<configured_dispatch::Handler>>,
) -> io::Result<()> {
    let profiling = trace.is_some();
    let init = &startup["initialize"];
    let tools = &startup["tool_list"];
    if startup["version"] != 2
        || init["serverInfo"]["name"] != "AI Memory"
        || !init["capabilities"]["tools"].is_object()
        || tools["tools"]
            .as_array()
            .is_none_or(|tools| tools.len() != 3)
    {
        return Err(io::Error::other("bad private bootstrap"));
    }
    input.get_ref().set_read_timeout(None)?;
    input.get_ref().set_write_timeout(None)?;
    let peer = input.get_ref().try_clone()?;
    let writer_peer = peer.try_clone()?;
    let configured_mode = configured.is_some();
    let native_controls = NativeUnsupportedControls {
        list: configured_mode
            && init["capabilities"]["tasks"].is_null()
            && startup["native_tasks_list"] == true,
        by_id: configured_mode
            && init["capabilities"]["tasks"].is_null()
            && startup["native_task_id_controls"] == true,
        logging_set_level: configured_mode
            && init["capabilities"]["logging"].is_null()
            && startup["native_logging_set_level"] == true,
    };
    let front = Arc::new(Front {
        configured_handler: configured,
        ..Front::default()
    });
    let public_state = front.clone();
    let writer_state = front.clone();
    // Tools are fixed by the private boot frame for this connection. Retain
    // one validated serialization rather than clone the schema on every page.
    let (init, tools) = (init.clone(), serde_json::value::to_raw_value(tools)?);
    if configured_mode
        && startup.get("trusted_python").is_some()
        && std::env::var_os("AI_MEMORY_TRACE").as_deref() == Some("1".as_ref())
    {
        eprintln!("{}", r#"{"stage":"rust_configured_launcher_ready"}"#);
    }
    if configured_mode {
        let output_state = front.clone();
        let output_peer = peer.try_clone()?;
        thread::Builder::new().spawn(move || {
            if configured_output(&output_state).is_err() {
                output_state.close();
                let _ = output_peer.shutdown(Shutdown::Both);
            }
        })?;
    }
    thread::spawn(move || {
        let _ = public(
            io::stdin().lock(),
            &public_state,
            init,
            &tools,
            profiling,
            native_controls,
        );
        public_state.close();
        let _ = peer.shutdown(Shutdown::Write);
    });
    thread::spawn(move || {
        if let Ok(writer) = writer_peer.try_clone() {
            let _ = private_output(writer, &writer_state);
        }
        writer_state.close();
        let _ = writer_peer.shutdown(Shutdown::Write);
    });
    let result = read_replies(&front, input, bytes, trace);
    if configured_mode {
        settle_configured(&front)?;
    }
    result
}

fn read_replies(
    front: &Front,
    mut input: BufReader<UnixStream>,
    mut bytes: Vec<u8>,
    mut trace: Option<std::fs::File>,
) -> io::Result<()> {
    let profiling = trace.is_some();
    let mut large = LargeInbox::default();
    let mut scratch = vec![0u8; RESULT_CHUNK];
    while line(&mut input, &mut bytes)? {
        let decode_started = profiling.then(Instant::now);
        let reply: PrivateReply<'_> = serde_json::from_slice(&bytes)?;
        let token = reply.token;
        let completed;
        let payload = match reply.payload()? {
            ReplyKind::Begin(size) => {
                let state = front.lock()?;
                let entry = state
                    .calls
                    .get(&token)
                    .filter(|entry| {
                        entry.active
                            && !entry.classify
                            && !entry.emitting
                            && entry.native_reply.is_none()
                    })
                    .ok_or_else(|| io::Error::other("private manifest without a tool"))?;
                // Cancellation is recorded under this same lock. Reclaim all
                // abandoned allocations before admitting another manifest.
                for (&pending_token, pending) in &state.calls {
                    if pending.cancelled {
                        large.discard_payload(pending_token);
                    }
                }
                large.begin(token, size, entry.cancelled)?;
                continue;
            }
            ReplyKind::Chunk(size) => {
                // Also stop collecting a cancelled stream even if no sibling
                // manifest arrives. Never hold the state lock across socket I/O.
                let cancelled = front
                    .lock()?
                    .calls
                    .get(&token)
                    .is_some_and(|entry| entry.cancelled);
                if cancelled {
                    large.discard_payload(token);
                }
                match large.chunk(token, size, &mut input, &mut scratch)? {
                    ChunkProgress::More => continue,
                    ChunkProgress::Finished(None) => ReplyKind::Oversized,
                    ChunkProgress::Finished(Some(chunked)) => {
                        completed = chunked;
                        match validate_large(&completed) {
                            Some(raw) => ReplyKind::Result(raw),
                            None => ReplyKind::InvalidLarge,
                        }
                    }
                }
            }
            ReplyKind::Cancelled => {
                large.drop_reply(token);
                ReplyKind::Cancelled
            }
            payload if !large.replies.contains_key(&token) => payload,
            _ => return Err(io::Error::other("conflicting chunked result")),
        };
        let mut state = front.lock()?;
        if let Some(entry) = state.calls.get_mut(&token) {
            if !entry.active
                || entry.emitting
                || entry.native_reply.is_some()
                || entry.classify != matches!(payload, ReplyKind::Control(_))
            {
                return Err(io::Error::other("unexpected reply kind"));
            }
            if entry.cancelled
                && matches!(
                    payload,
                    ReplyKind::Result(_) | ReplyKind::Oversized | ReplyKind::InvalidLarge
                )
            {
                continue;
            }
            let start = entry.started;
            let output_started = profiling.then(Instant::now);
            let id = entry.id.clone();
            let cancelled = entry.cancelled;
            entry.emitting = true;
            // Keep ownership to reject duplicate IDs until stdout completes,
            // but do not hold the admission lock across the client's read.
            drop(state);
            match (payload, cancelled) {
                (ReplyKind::Cancelled, true) => {
                    send(&mut io::stdout().lock(), &cancelled_reply(&id))?
                }
                (ReplyKind::Oversized, false) => send(
                    &mut io::stdout().lock(),
                    &tool_failure(
                        &id,
                        "mcp_result_too_large",
                        "This result exceeds the transport limit. Try a narrower request.",
                    ),
                )?,
                (ReplyKind::InvalidLarge, false) => send(
                    &mut io::stdout().lock(),
                    &tool_failure(
                        &id,
                        "mcp_result_invalid",
                        "The tool result could not be delivered.",
                    ),
                )?,
                (ReplyKind::Result(raw), false) => send(
                    &mut io::stdout().lock(),
                    &PublicResult {
                        jsonrpc: "2.0",
                        id: &id,
                        result: raw,
                    },
                )?,
                (ReplyKind::Control(true), false) => {
                    send(&mut io::stdout().lock(), &unsupported(&id))?
                }
                (ReplyKind::Control(false), false) => {
                    send(&mut io::stdout().lock(), &invalid(&id))?
                }
                _ => return Err(io::Error::other("unexpected control reply")),
            }
            front.lock()?.remove(token);
            front.changed.notify_one();
            if let (Some(trace), Some(start), Some(decode), Some(output)) =
                (trace.as_mut(), start, decode_started, output_started)
            {
                let row = format!(
                    "{{\"typed_phase\":\"rust\",\"token\":{},\"total_ns\":{},\"reply_parse_ns\":{},\"stdout_ns\":{}}}\n",
                    token,
                    start.elapsed().as_nanos(),
                    output.duration_since(decode).as_nanos(),
                    output.elapsed().as_nanos(),
                );
                let _ = trace.write_all(row.as_bytes());
            }
        }
    }
    Ok(())
}

// The native startup owner supplies a qualified handler directly. Reuse
// the exact-ID reader, single-flight scheduler and publication commit point;
// there is no private SDK peer, bootstrap, or replay path.
pub(super) fn run_native(handler: Arc<configured_dispatch::Handler>) -> io::Result<()> {
    let contract: Value = serde_json::from_str(include_str!("mcp_ordinary_local_contract.json"))?;
    let init = contract["initialize"].clone();
    let tools = serde_json::value::to_raw_value(&contract["tools"])?;
    let front = Arc::new(Front {
        configured_handler: Some(handler),
        native_only: true,
        ..Front::default()
    });
    let reader_state = front.clone();
    let reader = thread::Builder::new().spawn(move || {
        let result = public(
            io::stdin().lock(),
            &reader_state,
            init,
            &tools,
            false,
            NativeUnsupportedControls {
                list: true,
                by_id: true,
                logging_set_level: true,
            },
        );
        reader_state.close();
        result
    })?;
    let result = configured_output(&front);
    settle_configured(&front)?;
    result?;
    reader
        .join()
        .map_err(|_| io::Error::other("native MCP reader failed"))?
}

pub(super) fn serve(trace_fd: Option<i32>) -> ExitCode {
    serve_with(trace_fd, None)
}

// Only the trusted configured startup owner supplies this already-fenced
// handler. The public protocol and inherited peer bootstrap are unchanged.
pub(super) fn serve_configured(
    trace_fd: Option<i32>,
    handler: Arc<configured_dispatch::Handler>,
) -> ExitCode {
    serve_with(trace_fd, Some(handler))
}

fn serve_with(
    trace_fd: Option<i32>,
    configured: Option<Arc<configured_dispatch::Handler>>,
) -> ExitCode {
    std::panic::set_hook(Box::new(|_| {}));
    let trace = trace_fd.and_then(|fd| {
        std::fs::OpenOptions::new()
            .append(true)
            .open(format!("/proc/self/fd/{fd}"))
            .ok()
    });
    if run(trace, configured).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_front_uses_same_id_space_without_private_replay() {
        let handler: Arc<configured_dispatch::Handler> = Arc::new(|_, _, _| {
            Ok(configured_dispatch::HandlerResult {
                value: json!({"content":[]}),
                publication: None,
            })
        });
        let front = Front {
            configured_handler: Some(handler),
            ..Front::default()
        };
        let one = PublicId::Text("1".into());
        let two = PublicId::Text("2".into());
        assert!(matches!(
            front
                .admit_tool(&one, None, "memory_status".into(), Default::default())
                .unwrap(),
            Admission::Accepted
        ));
        assert!(matches!(
            front
                .admit_tool(&two, None, "memory_ask".into(), Default::default())
                .unwrap(),
            Admission::Full
        ));
        assert!(matches!(
            front.admit(&one, true, None, |_| json!({})).unwrap(),
            Admission::Invalid
        ));
        assert!(front.cancel(&one).unwrap().is_none());
        let mut state = front.lock().unwrap();
        assert!(state.tooling.is_empty() && state.cancels.is_empty());
        let reply = state.configured.poll().expect("cancelled ticket");
        let mut wire = Vec::new();
        reply.write(&mut wire).unwrap();
        assert!(
            String::from_utf8(wire)
                .unwrap()
                .contains("Request cancelled")
        );
        state.configured.emitted();
    }

    #[test]
    fn configured_unknown_preserves_legacy_admission_and_cancels_without_peer() {
        let handler: Arc<configured_dispatch::Handler> = Arc::new(|_, _, _| panic!("no provider"));
        let front = Front {
            configured_handler: Some(handler),
            ..Front::default()
        };
        let id = PublicId::Integer(RawValue::from_string("90071992547409930000".into()).unwrap());
        let tool = || "private-input".to_owned();
        let queued = || front.admit_tool(&id, None, tool(), Default::default());
        front.lock().unwrap().tools_count = MAX_TOOLS;
        assert!(matches!(queued().unwrap(), Admission::Full));
        front.lock().unwrap().tools_count = 0;
        assert!(matches!(queued().unwrap(), Admission::Accepted));
        assert!(matches!(queued().unwrap(), Admission::Invalid));
        assert!(front.cancel(&id).unwrap().as_ref() == Some(&id));
        assert!(matches!(queued().unwrap(), Admission::Accepted));

        // The next writer frame is the following legacy sibling, never the
        // rejected tool. Drive the queue without starting a socket or worker.
        let sibling = PublicId::Text("sibling".into());
        front
            .admit(&sibling, false, None, |_| json!({"op":"test"}))
            .unwrap();
        assert_eq!(front.next().unwrap().unwrap(), b"{\"op\":\"test\"}\n");
        assert!(front.cancel(&id).unwrap().is_none());
        let mut state = front.lock().unwrap();
        assert!(state.cancels.is_empty());
        let token = state.ready_native.pop_front().unwrap();
        let entry = state.calls.get(&token).unwrap();
        assert!(entry.cancelled);
        let Some(NativeReply::UnknownTool(error)) = entry.native_reply.as_ref() else {
            panic!("unpaired native reply");
        };
        let reply = unknown_tool_reply(&entry.id, error).unwrap();
        assert_eq!(
            reply.get(),
            r#"{"jsonrpc":"2.0","id":90071992547409930000,"result":{"content":[{"type":"text","text":"{\"error\": {\"code\": \"unknown_tool\", \"message\": \"Unknown memory tool.\"}}"}],"structuredContent":{"error":{"code":"unknown_tool","message":"Unknown memory tool."}},"isError":true}}"#,
        );
    }

    #[test]
    fn configured_tasks_own_only_negotiated_canonical_requests() {
        let controls = NativeUnsupportedControls {
            list: true,
            by_id: true,
            ..Default::default()
        };
        let task = json!({"taskId": "opaque"});
        for method in ["tasks/get", "tasks/result", "tasks/cancel"] {
            assert!(controls.owns(method, &task));
            assert!(!NativeUnsupportedControls::default().owns(method, &task));
            assert!(
                !NativeUnsupportedControls {
                    list: true,
                    by_id: false,
                    ..Default::default()
                }
                .owns(method, &task)
            );
            for params in [
                Value::Null,
                json!({}),
                json!({"taskId": 7}),
                json!({"taskId": null}),
                json!({"taskId": "opaque", "_meta": {}}),
                json!({"taskId": "opaque", "unfamiliar": true}),
            ] {
                assert!(!controls.owns(method, &params));
            }
        }
        assert!(!controls.owns("tasks/unknown", &task));
        for method in ["tasks/list", "tasks/get", "tasks/result", "tasks/cancel"] {
            let request = if method == "tasks/list" {
                json!({"cursor": "opaque"})
            } else {
                task.clone()
            };
            assert_canonical_tasks_queue(controls, method, &request);
        }
    }

    fn assert_canonical_tasks_queue(
        controls: NativeUnsupportedControls,
        method: &str,
        request: &Value,
    ) {
        let front = Front::default();
        let id = PublicId::Integer(RawValue::from_string("90071992547409930000".into()).unwrap());
        let sibling = PublicId::Text("90071992547409930000".into());
        let bad_cursor = json!({"cursor": 7});
        assert!(controls.owns("tasks/list", &Value::Null));
        assert!(controls.owns("tasks/list", &json!({})));
        assert!(!controls.owns("tasks/list", &json!({"_meta": {}})));

        front.lock().unwrap().controls_count = MAX_CONTROLS;
        assert!(matches!(
            front
                .admit_control(&id, None, method, request, controls)
                .unwrap(),
            Admission::Full
        ));
        front.lock().unwrap().controls_count = 0;
        assert!(matches!(
            front
                .admit_control(&id, None, method, request, controls)
                .unwrap(),
            Admission::Accepted
        ));
        assert!(matches!(
            front
                .admit_control(&id, None, method, request, controls)
                .unwrap(),
            Admission::Invalid
        ));
        assert!(front.cancel(&id).unwrap().is_none());

        // The same-spelling string ID can proceed through the private SDK
        // because its shape is not owned by the native control slice.
        assert!(matches!(
            front
                .admit_control(&sibling, None, method, &bad_cursor, controls)
                .unwrap(),
            Admission::Accepted
        ));
        let private: Value = serde_json::from_slice(&front.next().unwrap().unwrap()).unwrap();
        assert_eq!(private["op"], "classify");
        assert_eq!(private["method"], method);
        assert_eq!(private["params"], bad_cursor);
        assert!(front.cancel(&id).unwrap().is_none());
        let mut state = front.lock().unwrap();
        assert_eq!(state.cancels.len(), 0);
        let token = state.ready_native.pop_front().unwrap();
        let entry = state.calls.get(&token).unwrap();
        assert!(entry.id == id);
        assert!(entry.classify && !entry.cancelled);
        assert!(matches!(
            entry.native_reply,
            Some(NativeReply::UnsupportedControl)
        ));
        let mut wire = Vec::new();
        send(&mut wire, &unsupported(&entry.id)).unwrap();
        assert_eq!(
            std::str::from_utf8(&wire).unwrap(),
            concat!(
                r#"{"jsonrpc":"2.0","id":90071992547409930000,"error":{"code":-32601,"message":"Method not found"}}"#,
                "\n"
            ),
        );
    }

    #[test]
    fn configured_logging_owns_only_certified_canonical_levels() {
        let controls = NativeUnsupportedControls {
            logging_set_level: true,
            ..Default::default()
        };
        for level in [
            "debug",
            "info",
            "notice",
            "warning",
            "error",
            "critical",
            "alert",
            "emergency",
        ] {
            let params = json!({"level": level});
            assert!(controls.owns("logging/setLevel", &params));
            assert!(!NativeUnsupportedControls::default().owns("logging/setLevel", &params));
            assert!(!controls.owns("logging/other", &params));
        }
        for params in [
            Value::Null,
            json!({}),
            json!({"level": 7}),
            json!({"level": "WARN"}),
            json!({"level": "debug", "_meta": {}}),
            json!({"level": "warning", "unknown": true}),
        ] {
            assert!(!controls.owns("logging/setLevel", &params));
        }
        let front = Front::default();
        let id = PublicId::Text("logging".into());
        let params = json!({"level": "warning"});
        assert!(matches!(
            front
                .admit_control(&id, None, "logging/setLevel", &params, controls)
                .unwrap(),
            Admission::Accepted
        ));
        // Drive the existing shared control queue with a legacy sibling.
        // The next private frame must belong to the sibling, not logging.
        let sibling = PublicId::Text("legacy".into());
        assert!(matches!(
            front
                .admit_control(
                    &sibling,
                    None,
                    "logging/setLevel",
                    &json!({"level": 7}),
                    controls
                )
                .unwrap(),
            Admission::Accepted
        ));
        let private: Value = serde_json::from_slice(&front.next().unwrap().unwrap()).unwrap();
        assert_eq!(private["op"], "classify");
        assert_eq!(private["params"], json!({"level": 7}));
        let mut state = front.lock().unwrap();
        let token = state.ready_native.pop_front().unwrap();
        assert!(state.calls[&token].id == id);
        assert!(matches!(
            state.calls[&token].native_reply,
            Some(NativeReply::UnsupportedControl)
        ));
    }

    #[test]
    fn ordinary_front_keeps_existing_private_tool_admission() {
        let front = Front::default();
        let id = PublicId::Text("ordinary".into());
        assert!(matches!(
            front
                .admit_tool(&id, None, "memory_status".into(), Default::default())
                .unwrap(),
            Admission::Accepted
        ));
        let frame = front.next().unwrap().unwrap();
        let private: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(private["op"], "call");
        assert_eq!(private["name"], "memory_status");
    }

    #[test]
    fn call_metadata_uses_bounded_raw_integers_without_forwarding() {
        let digits = "9".repeat(MAX_INTEGER_ID_DIGITS);
        let raw = format!(
            r#"{{"name":"memory_status","arguments":{{"value":1}},"_meta":{{"progressToken":{digits},"private":1e400}},"task":{{"ttl":-{digits}}},"ignored":1e400}}"#
        );
        let (name, args) = call_params(&raw).unwrap().unwrap();
        assert_eq!(name, "memory_status");
        assert_eq!(args, json!({"value":1}).as_object().unwrap().clone());
        let over = format!(r#"{{"name":"memory_status","_meta":{{"progressToken":{digits}0}}}}"#);
        assert!(call_params(&over).unwrap().is_none());
        let over = format!(r#"{{"name":"memory_status","task":{{"ttl":-{digits}0}}}}"#);
        assert!(call_params(&over).unwrap().is_none());
        for raw in [
            r#"{"name":5}"#,
            r#"{"name":"memory_status","arguments":[]}"#,
            r#"{"name":"memory_status","_meta":{"progressToken":1e400}}"#,
            r#"{"name":"memory_status","task":{"ttl":1.0}}"#,
        ] {
            assert!(call_params(raw).unwrap().is_none());
        }
        assert!(call_params(r#"{"name":"memory_status","arguments":{"x":1e400}}"#).is_err());
    }

    #[test]
    fn large_result_must_be_one_valid_object_on_one_public_line() {
        assert!(validate_large(br#"{"content":"escaped \n newline"}"#).is_some());
        assert!(validate_large(b"{\n\"content\":[]}").is_none());
        assert!(validate_large(b"{\r\"content\":[]}").is_none());
        assert!(validate_large(b"{}{}").is_none());
        assert!(validate_large(b"{\"missing\":}").is_none());
        assert!(validate_large(b"[]").is_none());
    }

    #[test]
    fn large_reply_assembly_is_per_token_and_exact() {
        let mut inbox = LargeInbox::default();
        let mut scratch = [0u8; 8];
        inbox.begin(1, 8, false).unwrap();
        inbox.begin(2, 2, false).unwrap();
        assert!(inbox.begin(1, 1, false).is_err());
        assert!(matches!(
            inbox
                .chunk(1, 4, &mut &b"{\"a\""[..], &mut scratch)
                .unwrap(),
            ChunkProgress::More
        ));
        assert!(matches!(
            inbox.chunk(2, 2, &mut &b"{}"[..], &mut scratch).unwrap(),
            ChunkProgress::Finished(Some(payload)) if payload == b"{}"
        ));
        assert!(inbox.chunk(1, 5, &mut io::empty(), &mut scratch).is_err());
        assert!(matches!(
            inbox.chunk(1, 4, &mut &b": 1}"[..], &mut scratch).unwrap(),
            ChunkProgress::Finished(Some(payload)) if payload == b"{\"a\": 1}"
        ));
        assert_eq!(inbox.retained, 0);
    }

    #[test]
    fn large_reply_budget_and_cancel_do_not_hold_other_slots() {
        let mut inbox = LargeInbox::default();
        inbox.begin(1, MAX_LARGE_RESULT, false).unwrap();
        inbox.begin(2, MAX_LARGE_RESULT, false).unwrap();
        assert_eq!(inbox.retained, MAX_LARGE_RESULT);
        assert!(inbox.replies[&2].payload.is_none());
        inbox.drop_reply(1);
        assert_eq!(inbox.retained, 0);
        inbox.begin(3, MAX_LARGE_RESULT, true).unwrap();
        assert!(inbox.replies[&3].payload.is_none());
        inbox.begin(4, MAX_LARGE_RESULT, false).unwrap();
        assert_eq!(inbox.retained, MAX_LARGE_RESULT);
        assert!(inbox.begin(5, MAX_LARGE_RESULT + 1, false).is_err());
    }

    #[test]
    fn discarded_payload_keeps_framing_and_reclaims_budget_once() {
        let mut inbox = LargeInbox::default();
        let mut scratch = [0u8; 8];
        inbox.begin(1, MAX_LARGE_RESULT, false).unwrap();
        assert!(matches!(
            inbox.chunk(1, 1, &mut &b"{"[..], &mut scratch).unwrap(),
            ChunkProgress::More
        ));
        inbox.begin(2, 2, false).unwrap();
        inbox.discard_payload(1);
        inbox.discard_payload(1);
        assert_eq!(inbox.retained, 2);
        assert_eq!(inbox.replies[&1].received, 1);
        assert_eq!(inbox.replies[&1].expected, MAX_LARGE_RESULT);
        assert!(inbox.replies[&1].payload.is_none());
        assert!(inbox.begin(1, 1, false).is_err());
        assert!(inbox.chunk(1, 9, &mut io::empty(), &mut scratch).is_err());
        assert!(matches!(
            inbox.chunk(1, 2, &mut &b"xx"[..], &mut scratch).unwrap(),
            ChunkProgress::More
        ));
        assert_eq!(inbox.replies[&1].received, 3);
        assert!(inbox.drop_reply(1).is_none());
        assert_eq!(inbox.retained, 2);
        assert!(matches!(
            inbox.chunk(2, 2, &mut &b"{}"[..], &mut scratch).unwrap(),
            ChunkProgress::Finished(Some(payload)) if payload == b"{}"
        ));
        assert_eq!(inbox.retained, 0);
    }

    #[test]
    fn control_bursts_cannot_starve_queued_tools() {
        let front = Front::default();
        for i in 0..8 {
            let id = PublicId::Text(format!("control-{i}"));
            assert!(matches!(
                front
                    .admit(
                        &id,
                        true,
                        None,
                        |token| json!({"op":"classify","token":token})
                    )
                    .unwrap(),
                Admission::Accepted
            ));
        }
        let tool = PublicId::Text("tool".into());
        assert!(matches!(
            front
                .admit(
                    &tool,
                    false,
                    None,
                    |token| json!({"op":"call","token":token})
                )
                .unwrap(),
            Admission::Accepted
        ));
        for _ in 0..MAX_CONTROL_BURST {
            let packet: Value = serde_json::from_slice(&front.next().unwrap().unwrap()).unwrap();
            assert_eq!(packet["op"], "classify");
        }
        let packet: Value = serde_json::from_slice(&front.next().unwrap().unwrap()).unwrap();
        assert_eq!(packet["op"], "call");
    }

    #[test]
    fn staged_byte_limit_is_reusable_without_sending_cancelled_work() {
        let front = Front::default();
        let large = "x".repeat(3 * 1024 * 1024);
        let one = PublicId::Text("one".into());
        let two = PublicId::Text("two".into());
        let three = PublicId::Text("three".into());
        let frame = |token| json!({"op":"call","token":token,"padding":large});
        assert!(matches!(
            front.admit(&one, false, None, frame).unwrap(),
            Admission::Accepted
        ));
        assert!(matches!(
            front.admit(&two, false, None, frame).unwrap(),
            Admission::Accepted
        ));
        assert!(matches!(
            front.admit(&three, false, None, frame).unwrap(),
            Admission::Full
        ));
        assert!(front.cancel(&one).unwrap().as_ref() == Some(&one));
        assert!(matches!(
            front.admit(&three, false, None, frame).unwrap(),
            Admission::Accepted
        ));
        let packet: Value = serde_json::from_slice(&front.next().unwrap().unwrap()).unwrap();
        assert_eq!(packet["token"], 2);
        let packet: Value = serde_json::from_slice(&front.next().unwrap().unwrap()).unwrap();
        assert_eq!(packet["token"], 3);
        assert!(front.lock().unwrap().retained_bytes <= MAX_STAGED_BYTES);
        front.close();
        assert!(front.next().unwrap().is_none());
    }

    #[test]
    fn strict_public_ids_keep_numeric_and_text_correlations_distinct() {
        fn id(text: &str) -> Option<PublicId> {
            let raw: &RawValue = serde_json::from_str(text).unwrap();
            public_id(Some(&raw)).unwrap()
        }
        assert!(id("-0") == id("0"));
        assert!(id(r#""0""#) != id("0"));
        assert!(id(r#""0""#) == id(r#""0""#));
        let huge = "18446744073709551616";
        let known = id(huge).unwrap();
        assert_eq!(serde_json::to_string(&known).unwrap(), huge);
        assert!(id(huge) != id("18446744073709551617"));
        for invalid in ["true", "null", "1.0", "-0.0", "1E4", "{}", "[]"] {
            assert!(id(invalid).is_none());
        }
    }

    #[test]
    fn borrowed_private_result_remains_one_validated_public_frame() {
        let bytes =
            r#"{"token":3,"result":{"text":"\n{invalid}","unicode":"🐧","n":1}}"#.as_bytes();
        let wire: PrivateReply<'_> = serde_json::from_slice(bytes).unwrap();
        let ReplyKind::Result(raw) = wire.payload().unwrap() else {
            panic!("tool result");
        };
        let id = PublicId::Text("typed:3".into());
        let mut output = Vec::new();
        send(
            &mut output,
            &PublicResult {
                jsonrpc: "2.0",
                id: &id,
                result: raw,
            },
        )
        .unwrap();
        assert_eq!(output.iter().filter(|byte| **byte == b'\n').count(), 1);
        let reply: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(reply["id"], "typed:3");
        assert_eq!(reply["result"]["unicode"], "🐧");
        assert!(
            serde_json::from_slice::<PrivateReply<'_>>(
                br#"{"token":3,"result":{},"cancelled":true,"unexpected":1}"#
            )
            .is_err()
        );
        let invalid: PrivateReply<'_> =
            serde_json::from_slice(br#"{"token":3,"result":[]}"#).unwrap();
        assert!(invalid.payload().is_err());
    }

    #[test]
    fn resync_preserves_next_frame_without_treating_tails_as_requests() {
        let mut input = BufReader::with_capacity(4, "untrusted-tail\n{}\n".as_bytes());
        assert!(resync(&mut input).unwrap());
        let mut next = String::new();
        input.read_line(&mut next).unwrap();
        assert_eq!(next, "{}\n");
    }

    #[test]
    fn resync_stops_at_the_tail_budget_without_allocating_the_tail() {
        let mut input = BufReader::new(
            io::repeat(b'x')
                .take(MAX_RESYNC as u64)
                .chain(&[b'\n', b'a'][..]),
        );
        assert!(!resync(&mut input).unwrap());
        let mut left = Vec::new();
        assert_eq!(input.read_to_end(&mut left).unwrap(), 2);
        assert_eq!(left, b"\na");
    }
}
