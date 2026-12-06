//! Narrow native stdio front end. The canonical SDK child owns initialization,
//! all mutable state, cancellation and any provider work. Only a repeat of
//! the same static, successfully listed tool contract or ping is dispatched here.

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    process::{Command, ExitCode, Stdio},
    sync::{Arc, Mutex},
    thread,
};

const MAX_INSPECT: u64 = 64 * 1024;
const MAX_PENDING: usize = 128;
const QUALIFIED_VERSION: &str = "2025-11-25";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Probe {
    Other,
    ToolsList,
    Ping,
}

#[derive(Default)]
struct Relay {
    pending: HashMap<i64, Probe>,
    ping: bool,
    tools: Option<Value>,
    initial: Option<i64>,
    negotiated: bool,
    disabled: bool,
}

impl Relay {
    fn disable(&mut self) {
        self.pending.clear();
        self.tools = None;
        self.disabled = true;
    }

    fn client(&mut self, bytes: &[u8]) -> Option<(Value, &'static str)> {
        if self.disabled {
            return None;
        }
        let Ok(frame) = serde_json::from_slice::<Value>(bytes) else {
            // Preserve the SDK's own response to any frame we cannot model.
            self.disable();
            return None;
        };
        let Some(obj) = frame.as_object() else {
            self.disable();
            return None;
        };
        let initialize = obj.get("method").is_some_and(|v| v == "initialize");
        if initialize && (self.initial.is_some() || self.negotiated) {
            // A repeat handshake remains canonical for the rest of the pipe.
            self.disable();
            return None;
        }
        let Some(id) = obj.get("id").and_then(Value::as_i64) else {
            if obj.contains_key("id") {
                self.disable();
            }
            return None;
        };
        if initialize {
            if obj
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .is_some_and(|version| version == QUALIFIED_VERSION)
            {
                self.initial = Some(id);
            } else {
                self.disable();
                return None;
            }
        }
        // Do not intercept reused or out-of-order outstanding IDs.
        if self.pending.contains_key(&id) || self.pending.len() == MAX_PENDING {
            self.disable();
            return None;
        }
        let plain = obj.get("jsonrpc").is_some_and(|v| v == "2.0")
            && obj
                .keys()
                .all(|key| matches!(key.as_str(), "id" | "jsonrpc" | "method" | "params"))
            && obj
                .get("params")
                .is_none_or(|v| v.as_object().is_some_and(|p| p.is_empty()));
        let probe = match (plain, obj.get("method").and_then(Value::as_str)) {
            (true, Some("tools/list")) => Probe::ToolsList,
            (true, Some("ping")) => Probe::Ping,
            _ => Probe::Other,
        };
        if let Some(tools) = &self.tools {
            match probe {
                Probe::ToolsList => {
                    return Some((
                        json!({"jsonrpc":"2.0","id":id,"result":tools}),
                        "rust_stdio_tools_list",
                    ));
                }
                Probe::Ping if self.ping => {
                    return Some((
                        json!({"jsonrpc":"2.0","id":id,"result":{}}),
                        "rust_stdio_ping",
                    ));
                }
                _ => {}
            }
        }
        self.pending.insert(id, probe);
        None
    }

    fn backend(&mut self, bytes: &[u8]) {
        if self.disabled {
            return;
        }
        let Ok(frame) = serde_json::from_slice::<Value>(bytes) else {
            self.disable();
            return;
        };
        if frame
            .get("method")
            .is_some_and(|v| v == "notifications/tools/list_changed")
        {
            self.disable();
            return;
        }
        if let Some(id) = frame.get("id").and_then(Value::as_i64) {
            if self.initial == Some(id) {
                self.initial = None;
                self.negotiated = frame.get("result").is_some_and(|init| {
                    init.get("protocolVersion")
                        .is_some_and(|v| v == QUALIFIED_VERSION)
                        && init
                            .get("serverInfo")
                            .and_then(|s| s.get("name"))
                            .is_some_and(|v| v == "AI Memory")
                        && init
                            .get("capabilities")
                            .and_then(|c| c.get("tools"))
                            .is_some_and(|tools| {
                                tools.is_object()
                                    && tools.get("listChanged").is_none_or(|v| v == false)
                            })
                });
                if !self.negotiated {
                    self.disable();
                    return;
                }
            }
            let response = self.pending.remove(&id);
            if response == Some(Probe::Ping) && self.tools.is_some() {
                self.ping = frame.get("result").is_some_and(|result| {
                    result.as_object().is_some_and(serde_json::Map::is_empty)
                });
            }
            if response == Some(Probe::ToolsList) && self.negotiated {
                // Cache only a successful single-page response from the SDK
                // itself, and only if its complete tool descriptor list fits.
                if let Some(result) = frame.get("result").and_then(Value::as_object) {
                    if result.len() == 1
                        && result
                            .get("tools")
                            .and_then(Value::as_array)
                            .is_some_and(|tools| {
                                let names: Vec<_> = tools
                                    .iter()
                                    .map(|t| t.get("name").and_then(Value::as_str))
                                    .collect();
                                names
                                    == [
                                        Some("memory_status"),
                                        Some("memory_ask"),
                                        Some("memory_ask_all_goals_requirements"),
                                    ]
                            })
                    {
                        self.tools = Some(Value::Object(result.clone()));
                    }
                }
            }
        }
    }
}

fn chunk(
    input: &mut impl BufRead,
    bytes: &mut Vec<u8>,
    continuation: &mut bool,
) -> io::Result<Option<bool>> {
    bytes.clear();
    if input.take(MAX_INSPECT + 1).read_until(b'\n', bytes)? == 0 {
        return Ok(None);
    }
    let end = bytes.ends_with(b"\n");
    let inspect = !*continuation && end && bytes.len() <= MAX_INSPECT as usize;
    *continuation = !end;
    Ok(Some(inspect))
}

fn client(
    mut input: impl BufRead,
    mut backend: impl Write,
    state: &Mutex<Relay>,
    mut trace: Option<&mut dyn Write>,
) -> io::Result<()> {
    let mut bytes = Vec::new();
    let mut continuation = false;
    while let Some(inspect) = chunk(&mut input, &mut bytes, &mut continuation)? {
        let response = {
            let mut guard = state.lock().map_err(|_| io::Error::other("relay state"))?;
            if inspect {
                guard.client(&bytes)
            } else {
                guard.disable();
                None
            }
        };
        if let Some((response, stage)) = response {
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{response}")?;
            stdout.flush()?;
            if let Some(writer) = trace.as_deref_mut() {
                let _ = writeln!(writer, r#"{{"stage":"{stage}"}}"#);
            }
        } else {
            backend.write_all(&bytes)?;
            backend.flush()?;
        }
    }
    Ok(())
}

fn backend(mut input: impl BufRead, state: &Mutex<Relay>) -> io::Result<()> {
    let mut bytes = Vec::new();
    let mut continuation = false;
    while let Some(inspect) = chunk(&mut input, &mut bytes, &mut continuation)? {
        {
            let mut guard = state.lock().map_err(|_| io::Error::other("relay state"))?;
            if inspect {
                guard.backend(&bytes);
            } else {
                guard.disable();
            }
        }
        let mut output = io::stdout().lock();
        output.write_all(&bytes)?;
        // Keep stdout synchronized through the whole physical frame even when
        // forwarding chunks of an oversized response.
        while continuation {
            if chunk(&mut input, &mut bytes, &mut continuation)?.is_none() {
                return output.flush();
            }
            output.write_all(&bytes)?;
        }
        output.flush()?;
    }
    Ok(())
}

pub(super) fn serve(python: &std::path::Path, archive: &std::path::Path) -> ExitCode {
    if !python.is_absolute() || !archive.is_absolute() {
        eprintln!("relay_invalid_arguments");
        return ExitCode::from(2);
    }
    let mut child = match Command::new(python)
        .args(["-I", "-m", "ai_memory.rust_mcp_worker"])
        .arg(archive)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            eprintln!("relay_start_failed");
            return ExitCode::FAILURE;
        }
    };
    let writer = child.stdin.take().expect("piped stdin");
    let reader = child.stdout.take().expect("piped stdout");
    let state = Arc::new(Mutex::new(Relay::default()));
    let write_state = state.clone();
    // Run stdout/child supervision on the main thread. A backend failure can
    // then end the process even if the client kept its input pipe open.
    let _writer = thread::spawn(move || {
        let mut stderr = io::stderr();
        let trace = std::env::var_os("AI_MEMORY_TRACE")
            .is_some_and(|value| value == "1")
            .then_some(&mut stderr as &mut dyn Write);
        let _ = client(io::stdin().lock(), writer, &write_state, trace);
    });
    if backend(io::BufReader::new(reader), &state).is_err() {
        let _ = child.kill();
    }
    match child.wait() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

/// Existing Python interpreter owns the SDK; this child handles stdio. Do
/// not read even one byte of stdin until the authenticated parent releases it.
#[cfg(target_os = "linux")]
pub(super) fn stream(trace_fd: Option<i32>) -> ExitCode {
    use std::{
        net::Shutdown,
        os::{fd::AsFd, unix::net::UnixStream},
        time::Duration,
    };
    // FD 2 is the parent's inherited anonymous socket, not a log sink.
    // Suppress the default panic hook rather than printing into that socket.
    std::panic::set_hook(Box::new(|_| {}));

    fn connect() -> io::Result<UnixStream> {
        let fd = io::stderr().as_fd().try_clone_to_owned()?;
        let mut socket = UnixStream::from(fd);
        socket.set_read_timeout(Some(Duration::from_millis(350)))?;
        socket.set_write_timeout(Some(Duration::from_millis(350)))?;
        socket.write_all(b"memory-mcp-stream-v1\n")?;
        let mut go = [0];
        socket.read_exact(&mut go)?;
        if go != [1] {
            return Err(io::Error::other("relay gate closed"));
        }
        socket.set_read_timeout(None)?;
        socket.set_write_timeout(None)?;
        Ok(socket)
    }

    let Ok(socket) = connect() else {
        return ExitCode::FAILURE;
    };
    let Ok(mut writer) = socket.try_clone() else {
        return ExitCode::FAILURE;
    };
    let state = Arc::new(Mutex::new(Relay::default()));
    let write_state = state.clone();
    let _writer = thread::spawn(move || {
        let mut stderr = trace_fd.and_then(|fd| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(format!("/proc/self/fd/{fd}"))
                .ok()
        });
        let trace = stderr.as_mut().map(|file| file as &mut dyn Write);
        let _ = client(io::stdin().lock(), &mut writer, &write_state, trace);
        let _ = writer.shutdown(Shutdown::Write);
    });
    match backend(io::BufReader::new(socket), &state) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &[u8] = br#"{"jsonrpc":"2.0","id":11,"method":"tools/list"}"#;
    const SDK: &[u8] = br#"{"jsonrpc":"2.0","id":11,"result":{"tools":[{"name":"memory_status"},{"name":"memory_ask"},{"name":"memory_ask_all_goals_requirements"}]}}"#;

    #[test]
    fn lists_only_after_sdk_confirmation_and_invalidates_dynamically() {
        let mut relay = Relay::default();
        assert!(relay.client(LIST).is_none());
        relay.backend(SDK);
        assert!(relay.tools.is_none());
        assert!(relay.client(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#).is_none());
        relay.backend(br#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","serverInfo":{"name":"AI Memory"},"capabilities":{"tools":{"listChanged":false}}}}"#);
        assert!(relay.client(LIST).is_none());
        relay.backend(SDK);
        let second = br#"{"jsonrpc":"2.0","id":12,"method":"tools/list","params":{}}"#;
        assert_eq!(relay.client(second).unwrap().0["id"], 12);
        assert!(
            relay
                .client(br#"{"jsonrpc":"2.0","id":14,"method":"ping"}"#)
                .is_none()
        );
        relay.backend(br#"{"jsonrpc":"2.0","id":14,"result":{}}"#);
        assert_eq!(
            relay
                .client(br#"{"jsonrpc":"2.0","id":15,"method":"ping"}"#)
                .unwrap()
                .1,
            "rust_stdio_ping"
        );
        assert!(
            relay.client(br#"{"jsonrpc":"2.0","id":13,"method":"tools/list","params":{"_meta":{"progressToken":3}}}"#).is_none()
        );
        relay.backend(br#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#);
        assert!(relay.client(second).is_none());
    }

    #[test]
    fn partial_and_oversized_frames_stay_unmodified_and_uninspected() {
        let mut source = vec![b'x'; MAX_INSPECT as usize + 20];
        source.extend_from_slice(b"\n{}\n");
        let mut chunks = Vec::new();
        let mut flags = Vec::new();
        let mut input = io::Cursor::new(&source);
        let mut bytes = Vec::new();
        let mut continued = false;
        while let Some(inspect) = chunk(&mut input, &mut bytes, &mut continued).unwrap() {
            chunks.extend_from_slice(&bytes);
            flags.push(inspect);
        }
        assert_eq!(flags, [false, false, true]);
        assert_eq!(chunks, source);
    }
}
