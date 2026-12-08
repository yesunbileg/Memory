//! One ordinary configured CLI request. The only compatibility refusal is
//! before request admission. Never replay a timeout or unsuccessful result.
use super::{configured_mcp_scope, configured_services};
use memory_rust_catalog::mcp_configured_sdk_transport::{ChildCleanup, RequestTicket};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

const MAX_REQUEST: usize = 32 * 1024;
const MAX_RESULT: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    tool: String,
    arguments: Map<String, Value>,
}

pub(super) fn run(archive: PathBuf, storage: PathBuf, python: PathBuf) -> ExitCode {
    if !archive.is_absolute()
        || !storage.is_absolute()
        || !python.is_absolute()
        || !python.is_file()
    {
        return ExitCode::FAILURE;
    }
    match configured_mcp_scope(&archive) {
        None | Some(Ok(false)) => return ExitCode::from(78),
        Some(Err(_)) => return ExitCode::FAILURE,
        Some(Ok(true)) if !configured_services::admits(&archive, &storage, &python) => {
            return ExitCode::from(78);
        }
        Some(Ok(true)) => {}
    }
    let mut raw = Vec::new();
    if io::stdin()
        .lock()
        .take((MAX_REQUEST + 1) as u64)
        .read_to_end(&mut raw)
        .is_err()
        || raw.is_empty()
        || raw.len() > MAX_REQUEST
    {
        return ExitCode::FAILURE;
    }
    let Ok(request) = serde_json::from_slice::<Request>(&raw) else {
        return ExitCode::FAILURE;
    };
    if request.version != 1 || !matches!(request.tool.as_str(), "memory_status" | "memory_ask") {
        return ExitCode::FAILURE;
    }
    let mut ticket = match RequestTicket::spawn(Duration::from_secs(120), move |control| {
        configured_services::call(
            archive,
            storage,
            &python,
            control,
            &request.tool,
            &Value::Object(request.arguments),
        )
    }) {
        Ok(ticket) => ticket,
        Err(_) => return ExitCode::FAILURE,
    };
    let outcome = loop {
        if let Some(outcome) = ticket.try_result() {
            break outcome;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let until = Instant::now() + Duration::from_secs(2);
    while ticket.child_cleanup() == ChildCleanup::Running && Instant::now() < until {
        thread::sleep(Duration::from_millis(10));
    }
    if matches!(
        ticket.child_cleanup(),
        ChildCleanup::Running | ChildCleanup::Failed
    ) {
        return ExitCode::FAILURE;
    }
    let Ok(Some(value)) = outcome else {
        return ExitCode::FAILURE;
    };
    let Ok(bytes) = serde_json::to_vec(&value) else {
        return ExitCode::FAILURE;
    };
    if bytes.len() > MAX_RESULT {
        return ExitCode::FAILURE;
    }
    match io::stdout().lock().write_all(&bytes) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
