//! Concrete private SDK transport for one fenced configured MCP operation.
//! The caller owns archive binding, raw question preparation, source selection and verification.
//! No retry, provider discovery, account inference, or archive access here.

use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_REQUEST: usize = 2 * 1024 * 1024;
const MAX_RESPONSE: usize = 16 * 1024 * 1024;
const INVALID: &str = "notebooklm_error";
const POLL: Duration = Duration::from_millis(10);
const NOT_STARTED: u8 = 0;
const SUPERVISING: u8 = 1;
const REAPED: u8 = 2;
const REAP_FAILED: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// Failure with no verified provider result. Never retry within this operation.
    Uncertain,
    /// Fixed safe provider error code; never exception text.
    Provider(&'static str),
}

impl TransportError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Uncertain => INVALID,
            Self::Provider(code) => code,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    version: u8,
    sequence: u8,
    op: String,
    payload: Value,
    error: Value,
}

fn decode(bytes: &[u8], sequence: u8, op: &str) -> Result<Value, TransportError> {
    let reply: Reply = serde_json::from_slice(bytes).map_err(|_| TransportError::Uncertain)?;
    if reply.version != 1 || reply.sequence != sequence || reply.op != op {
        return Err(TransportError::Uncertain);
    }
    if reply.error.is_null() && !reply.payload.is_null() {
        return Ok(reply.payload);
    }
    if !reply.payload.is_null() {
        return Err(TransportError::Uncertain);
    }
    let code = match reply.error.as_str() {
        Some("auth_required") => "auth_required",
        Some("rate_limited") => "rate_limited",
        Some("remote_missing") => "remote_missing",
        Some("processing_failed") => "processing_failed",
        Some("not_ready") => "not_ready",
        Some("timeout") => "timeout",
        Some("network_error") => "network_error",
        Some("notebooklm_error") => "notebooklm_error",
        _ => return Err(TransportError::Uncertain),
    };
    Err(TransportError::Provider(code))
}

struct Exchange {
    request: Vec<u8>,
    result: SyncSender<Result<Vec<u8>, TransportError>>,
}

fn exchange_loop(
    mut input: impl Write,
    output: impl Read,
    requests: Receiver<Exchange>,
    control: RequestControl,
    stop: Arc<AtomicBool>,
) {
    let mut output = BufReader::new(output);
    loop {
        if control.check().is_err() || stop.load(Ordering::Acquire) {
            break;
        }
        let exchange = match requests.recv_timeout(POLL) {
            Ok(exchange) => exchange,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let result = (|| {
            // Refuse queued work after cancellation. A cancellation racing a
            // write is still an uncertain effect, never evidence of non-send.
            control.check().ok()?;
            if stop.load(Ordering::Acquire) {
                return None;
            }
            input.write_all(&exchange.request).ok()?;
            input.flush().ok()?;
            let mut raw = Vec::new();
            (&mut output)
                .take((MAX_RESPONSE + 1) as u64)
                .read_until(b'\n', &mut raw)
                .ok()?;
            if raw.len() > MAX_RESPONSE || raw.last() != Some(&b'\n') {
                return None;
            }
            Some(raw)
        })()
        .ok_or(TransportError::Uncertain);
        let stop = result.is_err();
        if exchange.result.send(result).is_err() || stop {
            break;
        }
    }
}

// The reader owns only the ticket. The closure owns the fenced operation;
// the supervisor exclusively owns the child. Never run the closure on the
// MCP framing reader, or join a worker from that reader.
struct RequestState {
    cancelled: AtomicBool,
    deadline: Instant,
    child_state: AtomicU8,
}

/// Borrowed capability for one configured SDK session in one request.
/// The capability cannot be reset or constructed from an MCP argument.
pub struct RequestControl(Arc<RequestState>);

impl RequestControl {
    fn new(timeout: Duration) -> Result<Self, TransportError> {
        if timeout.is_zero() {
            return Err(TransportError::Uncertain);
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(TransportError::Uncertain)?;
        Ok(Self(Arc::new(RequestState {
            cancelled: AtomicBool::new(false),
            deadline,
            child_state: AtomicU8::new(NOT_STARTED),
        })))
    }

    /// Check before acquiring a fence or accepting a local/provider result.
    pub fn check(&self) -> Result<(), TransportError> {
        self.remaining().map(|_| ())
    }

    pub fn cancellation_probe(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let control = self.shared();
        move || control.check().is_err()
    }
    fn remaining(&self) -> Result<Duration, TransportError> {
        let remaining = self.0.deadline.saturating_duration_since(Instant::now());
        if self.0.cancelled.load(Ordering::Acquire) || remaining.is_zero() {
            Err(TransportError::Uncertain)
        } else {
            Ok(remaining)
        }
    }

    fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
    }

    fn claim_child(&self) -> Result<(), TransportError> {
        self.check()?;
        self.0
            .child_state
            .compare_exchange(
                NOT_STARTED,
                SUPERVISING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| TransportError::Uncertain)
    }

    fn shared(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// Nonblocking handle for the MCP reader/dispatcher, keyed by the caller's
/// existing typed request ID and subject to its existing admission bound.
/// T is the *complete* fenced operation result, not an unverified SDK reply.
/// Dropping or cancelling a ticket never joins a thread or waits for a child.
/// A terminal cancellation/timeout is not proof of a remote non-effect.
#[must_use]
pub struct RequestTicket<T> {
    control: RequestControl,
    result: Receiver<Result<T, TransportError>>,
    consumed: bool,
}

impl<T: Send + 'static> RequestTicket<T> {
    pub fn spawn(
        timeout: Duration,
        work: impl FnOnce(&RequestControl) -> Result<T, TransportError> + Send + 'static,
    ) -> Result<Self, TransportError> {
        let control = RequestControl::new(timeout)?;
        let worker = control.shared();
        let (send, result) = mpsc::sync_channel(1);
        thread::Builder::new()
            .spawn(move || {
                let outcome = worker.check().and_then(|_| work(&worker));
                // Do not publish a late result, even if a provider reply arrived.
                let outcome = worker.check().and(outcome);
                let _ = send.send(outcome);
            })
            .map_err(|_| TransportError::Uncertain)?;
        Ok(Self {
            control,
            result,
            consumed: false,
        })
    }

    /// Called by the MCP reader on a matching cancellation notification.
    pub fn cancel(&self) {
        self.control.cancel();
    }

    /// Nonblocking cleanup observation, independent of result delivery.
    /// A cancelled ticket can be retained until the direct child is reaped.
    pub fn child_cleanup(&self) -> ChildCleanup {
        match self.control.0.child_state.load(Ordering::Acquire) {
            NOT_STARTED => ChildCleanup::NotStarted,
            SUPERVISING => ChildCleanup::Running,
            REAPED => ChildCleanup::Complete,
            _ => ChildCleanup::Failed,
        }
    }

    /// Poll on the dispatch/event loop. None means pending (or already consumed).
    /// A cancellation/timeout wins over even a queued successful response.
    /// Cleanup is independently supervised and may still be in progress.
    pub fn try_result(&mut self) -> Option<Result<T, TransportError>> {
        if self.consumed {
            return None;
        }
        let result = if self.control.check().is_err() {
            self.control.cancel();
            Err(TransportError::Uncertain)
        } else {
            match self.result.try_recv() {
                Ok(result) => self.control.check().and(result),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => Err(TransportError::Uncertain),
            }
        };
        if result.is_err() {
            self.control.cancel();
        }
        self.consumed = true;
        Some(result)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildCleanup {
    /// No child has been claimed yet; an active worker may still claim one.
    NotStarted,
    Running,
    /// The child was reaped, or no process was created after the claim.
    Complete,
    /// OS wait failed; this is not evidence that the child was reaped.
    Failed,
}

impl<T> Drop for RequestTicket<T> {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

// The supervisor is started before the child exists, so failure to spawn a
// supervisor cannot leak a process. It never waits on the pipe reader/writer.
// Only it calls try_wait/kill/wait, avoiding PID reuse and concurrent reap.
fn supervise(
    mut command: Command,
    requests: Receiver<Exchange>,
    control: RequestControl,
    stop: Arc<AtomicBool>,
    exited: SyncSender<Result<(), TransportError>>,
) {
    let active = || control.check().is_ok() && !stop.load(Ordering::Acquire);
    let mut reaped = true; // no process exists until spawn succeeds
    let result = (|| {
        if !active() {
            return Err(TransportError::Uncertain);
        }
        let mut child = command.spawn().map_err(|_| TransportError::Uncertain)?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        let io_started = if let Some((input, output)) = pipes.filter(|_| active()) {
            let io_control = control.shared();
            let io_stop = Arc::clone(&stop);
            thread::Builder::new()
                .spawn(move || {
                    exchange_loop(input, output, requests, io_control, io_stop);
                })
                .is_ok()
        } else {
            false
        };
        if io_started {
            while active() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        reaped = true;
                        return if status.success() {
                            Ok(())
                        } else {
                            Err(TransportError::Uncertain)
                        };
                    }
                    Ok(None) => thread::sleep(POLL),
                    Err(_) => break,
                }
            }
        }
        // Also covers stalled writes, reads, open/close, idle between calls,
        // timeout, dropped tickets, and failure to create the pipe thread.
        let _ = child.kill();
        reaped = child.wait().is_ok();
        Err(TransportError::Uncertain)
    })();
    control
        .0
        .child_state
        .store(if reaped { REAPED } else { REAP_FAILED }, Ordering::Release);
    let _ = exited.send(result);
}

// Both the pipe exchange and clean child exit use the same deadline. A
// stalled pipe never prevents the independent supervisor from killing/reaping.
fn receive_before<T>(receive: &Receiver<T>, control: &RequestControl) -> Result<T, TransportError> {
    loop {
        let wait = control.remaining()?.min(POLL);
        match receive.recv_timeout(wait) {
            Ok(value) => {
                control.check()?;
                return Ok(value);
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Err(TransportError::Uncertain),
        }
    }
}

/// A session uses exactly one pinned SDK adapter. Construct only from the
/// already trusted absolute installed interpreter selected by the MCP launcher;
/// never from an MCP argument, an archive setting, PATH, or provider output.
/// Drop on cancellation or rebind. An error poisons the entire session.
pub struct SdkTransport {
    control: RequestControl,
    stop: Arc<AtomicBool>,
    exited: Receiver<Result<(), TransportError>>,
    requests: Option<SyncSender<Exchange>>,
    phase: u8,
}

impl SdkTransport {
    /// Compatibility for callers already off the framing reader. Ordinary
    /// MCP dispatch must use RequestTicket::spawn and open_cancellable instead.
    pub fn open(
        trusted_python: &Path,
        notebook_id: &str,
        storage_path: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, TransportError> {
        let control = RequestControl::new(timeout)?;
        Self::open_cancellable(trusted_python, notebook_id, storage_path, &control)
    }

    pub fn open_cancellable(
        trusted_python: &Path,
        notebook_id: &str,
        storage_path: Option<&str>,
        control: &RequestControl,
    ) -> Result<Self, TransportError> {
        if !trusted_python.is_absolute()
            || !trusted_python.is_file()
            || notebook_id.trim().is_empty()
            || notebook_id.contains('\0')
            || storage_path.is_some_and(|s| s.is_empty() || s.contains('\0'))
        {
            return Err(TransportError::Uncertain);
        }
        // Same isolated installed-module launch as the pinned MCP stdio relay.
        // Inherit the ordinary SDK environment (including configured profile
        // resolution), not a reconstructed cookie store or alternate identity.
        let mut command = Command::new(trusted_python);
        command
            .args(["-I", "-m", "ai_memory.rust_mcp_provider_worker"])
            .env_remove("AI_MEMORY_TRACE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut session = Self::start(command, control)?;
        let response = session.call(
            1,
            "open",
            json!({
                "version": 1, "sequence": 1, "op": "open",
                "notebook_id": notebook_id, "storage_path": storage_path
            }),
        )?;
        if response != Value::Bool(true) {
            return Err(TransportError::Uncertain);
        }
        Ok(session)
    }

    /// One installed SDK context for the ordinary mapped cleanup run.
    /// The child cannot upload, delete, select a different source, or open SQLite.
    pub fn open_cleanup(
        trusted_python: &Path,
        notebook: &str,
        storage: Option<&str>,
        source: &str,
        timeout: Duration,
    ) -> Result<Self, TransportError> {
        if !trusted_python.is_absolute()
            || !trusted_python.is_file()
            || notebook.trim().is_empty()
            || notebook.contains('\0')
            || storage.is_some_and(|s| s.is_empty() || s.contains('\0'))
            || source.is_empty()
            || source.contains('\0')
        {
            return Err(TransportError::Uncertain);
        }
        let control = RequestControl::new(timeout)?;
        let mut command = Command::new(trusted_python);
        command
            .args(["-I", "-m", "ai_memory.rust_mcp_provider_worker"])
            .env_remove("AI_MEMORY_TRACE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut session = Self::start(command, &control)?;
        let response = session.call(
            1,
            "open_cleanup",
            json!({
                "version": 1, "sequence": 1, "op": "open_cleanup",
                "notebook_id": notebook, "storage_path": storage, "source": source,
            }),
        )?;
        if response != Value::Bool(true) {
            return Err(TransportError::Uncertain);
        }
        Ok(session)
    }

    pub fn cleanup_inventory(&mut self, sequence: u8) -> Result<Value, TransportError> {
        if !matches!(sequence, 2 | 3) {
            self.stop();
            return Err(TransportError::Uncertain);
        }
        let result = self.call(
            sequence,
            "cleanup_inventory",
            json!({
                "version": 1, "sequence": sequence, "op": "cleanup_inventory"
            }),
        )?;
        if !result.is_array() {
            self.stop();
            return Err(TransportError::Uncertain);
        }
        Ok(result)
    }

    /// The SDK observes the source pinned at open; no source selection on wire.
    pub fn cleanup_wait(&mut self) -> Result<(), TransportError> {
        let response = self.call(
            4,
            "cleanup_wait",
            json!({
                "version": 1, "sequence": 4, "op": "cleanup_wait",
            }),
        )?;
        if response == Value::Bool(true) {
            Ok(())
        } else {
            self.stop();
            Err(TransportError::Uncertain)
        }
    }

    pub fn finish_cleanup(&mut self) -> Result<(), TransportError> {
        let sequence = self.phase + 1;
        if !matches!(sequence, 3..=5) {
            self.stop();
            return Err(TransportError::Uncertain);
        }
        let response = self.call(
            sequence,
            "close",
            json!({
                "version": 1, "sequence": sequence, "op": "close",
            }),
        )?;
        if response != Value::Bool(true) {
            self.stop();
            return Err(TransportError::Uncertain);
        }
        self.finish_child()
    }

    fn start(command: Command, control: &RequestControl) -> Result<Self, TransportError> {
        control.claim_child()?;
        let (send, receive) = mpsc::sync_channel(1);
        let (exit_send, exited) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let supervisor_stop = Arc::clone(&stop);
        let supervisor_control = control.shared();
        if thread::Builder::new()
            .spawn(move || {
                supervise(
                    command,
                    receive,
                    supervisor_control,
                    supervisor_stop,
                    exit_send,
                );
            })
            .is_err()
        {
            // No child was spawned. Do not permit a second attempt.
            control.0.child_state.store(REAPED, Ordering::Release);
            return Err(TransportError::Uncertain);
        }
        Ok(Self {
            control: control.shared(),
            stop,
            exited,
            requests: Some(send),
            phase: 0,
        })
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.requests.take();
    }

    // The SDK has already closed its adapter before the final acknowledgement.
    // Require a clean, reaped child exit within the same absolute deadline.
    fn finish_child(&mut self) -> Result<(), TransportError> {
        self.requests.take();
        let result = receive_before(&self.exited, &self.control).and_then(|value| value);
        if result.is_err() {
            self.stop();
        }
        result
    }

    /// For status or an early no-eligible-sources decision after inventory.
    /// The caller must finish successful inventory-only operations explicitly.
    pub fn finish(&mut self) -> Result<(), TransportError> {
        let reply = self.call(
            3,
            "close",
            json!({
                "version": 1, "sequence": 3, "op": "close"
            }),
        )?;
        if reply != Value::Bool(true) {
            self.stop();
            return Err(TransportError::Uncertain);
        }
        self.finish_child()
    }

    fn call(&mut self, sequence: u8, op: &str, packet: Value) -> Result<Value, TransportError> {
        let result = (|| {
            self.control.check()?;
            if sequence != self.phase + 1 {
                return Err(TransportError::Uncertain);
            }
            let mut request = serde_json::to_vec(&packet).map_err(|_| TransportError::Uncertain)?;
            request.push(b'\n');
            if request.len() > MAX_REQUEST {
                return Err(TransportError::Uncertain);
            }
            let (send, receive) = mpsc::sync_channel(1);
            self.control.check()?;
            self.requests
                .as_ref()
                .ok_or(TransportError::Uncertain)?
                .try_send(Exchange {
                    request,
                    result: send,
                })
                .map_err(|_| TransportError::Uncertain)?;
            let raw = receive_before(&receive, &self.control)??;
            self.control.check()?;
            let decoded = decode(&raw, sequence, op);
            self.control.check()?;
            decoded
        })();
        if result.is_ok() {
            self.phase = sequence;
        } else {
            self.stop();
        }
        result
    }

    /// Fresh SDK inventory only; Rust still validates and applies observations.
    pub fn inventory(&mut self) -> Result<Value, TransportError> {
        let result = self.call(
            2,
            "inventory",
            json!({
                "version": 1, "sequence": 2, "op": "inventory"
            }),
        )?;
        if !result.is_array() {
            self.stop();
            return Err(TransportError::Uncertain);
        }
        Ok(result)
    }

    /// The question MUST be validated original policy-4 text, and IDs
    /// MUST come from the fenced authorized source scope. No default/all IDs.
    pub fn ask(
        &mut self,
        raw_question: &str,
        source_ids: &[String],
        configured_prompt: bool,
    ) -> Result<Value, TransportError> {
        if raw_question.trim().is_empty()
            || raw_question.chars().count() > 4000
            || source_ids.is_empty()
            || source_ids
                .iter()
                .any(|id| id.is_empty() || id.contains('\0'))
            || source_ids.iter().collect::<HashSet<_>>().len() != source_ids.len()
        {
            self.stop();
            return Err(TransportError::Uncertain);
        }
        let result = self.call(
            3,
            "ask",
            json!({
                "version": 1, "sequence": 3, "op": "ask", "question": raw_question,
                "source_ids": source_ids, "configured_prompt": configured_prompt
            }),
        )?;
        if !result.is_object() {
            self.stop();
            return Err(TransportError::Uncertain);
        }
        // After the final query response the Python side closes the adapter.
        // No second query can be sent on this session.
        self.finish_child()?;
        Ok(result)
    }
}

impl Drop for SdkTransport {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correlated_result_and_fixed_error() {
        let raw = br#"{"version":1,"sequence":2,"op":"inventory","payload":[],"error":null}"#;
        assert_eq!(decode(raw, 2, "inventory"), Ok(json!([])));
        assert_eq!(decode(raw, 3, "ask"), Err(TransportError::Uncertain));
        let raw = br#"{"version":1,"sequence":2,"op":"inventory","payload":null,"error":"auth_required"}"#;
        assert_eq!(
            decode(raw, 2, "inventory"),
            Err(TransportError::Provider("auth_required"))
        );
    }

    #[test]
    fn malformed_or_leaking_reply_refused() {
        for raw in [
            r#"{"version":1,"sequence":2,"op":"inventory","payload":null,"error":"secret"}"#,
            r#"{"version":1,"sequence":2,"op":"inventory","payload":[],"error":"timeout"}"#,
            r#"{"version":1,"sequence":2,"sequence":2,"op":"inventory","payload":[],"error":null}"#,
            r#"{"version":1,"sequence":2,"op":"inventory","payload":[],"error":null,"extra":1}"#,
        ] {
            assert_eq!(
                decode(raw.as_bytes(), 2, "inventory"),
                Err(TransportError::Uncertain)
            );
        }
    }
    // These use only a local shell stand-in with a cleared environment, never
    // the installed Python SDK, archive, authentication or network.
    #[cfg(unix)]
    fn fixture(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    }

    #[cfg(unix)]
    const OPEN_AND_INVENTORY: &str = r#"
        IFS= read -r line || exit 1
        printf '%s\n' '{"version":1,"sequence":1,"op":"open","payload":true,"error":null}'
        IFS= read -r line || exit 1
        printf '%s\n' '{"version":1,"sequence":2,"op":"inventory","payload":[{"id":"only","ready":true}],"error":null}'
    "#;

    #[cfg(unix)]
    fn fixture_open(
        command: Command,
        control: &RequestControl,
    ) -> Result<SdkTransport, TransportError> {
        let mut session = SdkTransport::start(command, control)?;
        if session.call(
            1,
            "open",
            json!({
                "version": 1, "sequence": 1, "op": "open",
                "notebook_id": "synthetic", "storage_path": null
            }),
        )? != Value::Bool(true)
        {
            return Err(TransportError::Uncertain);
        }
        Ok(session)
    }

    fn wait_until(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !predicate() {
            assert!(Instant::now() < deadline, "synthetic wait expired");
            thread::sleep(POLL);
        }
    }

    fn result_of<T: Send + 'static>(ticket: &mut RequestTicket<T>) -> Result<T, TransportError> {
        let mut outcome = None;
        wait_until(|| {
            outcome = ticket.try_result();
            outcome.is_some()
        });
        outcome.unwrap()
    }

    #[test]
    fn cancellation_discards_even_a_queued_success() {
        // Deterministically queue a success before cancellation, without
        // depending on the worker's scheduling or consuming the receipt.
        let (send, result) = mpsc::sync_channel(1);
        send.send(Ok(42)).unwrap();
        let mut ticket = RequestTicket {
            control: RequestControl::new(Duration::from_secs(5)).unwrap(),
            result,
            consumed: false,
        };
        ticket.cancel();
        assert_eq!(ticket.try_result(), Some(Err(TransportError::Uncertain)));
        assert_eq!(ticket.try_result(), None);
        let mut normal = RequestTicket::spawn(Duration::from_secs(5), |_| Ok(42)).unwrap();
        assert_eq!(result_of(&mut normal), Ok(42));
        assert_eq!(normal.try_result(), None);
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_control_refuses_first_child_claim() {
        let control = RequestControl::new(Duration::from_secs(5)).unwrap();
        control.cancel();
        assert!(SdkTransport::start(fixture("exit 9"), &control).is_err());
        assert_eq!(control.0.child_state.load(Ordering::Acquire), NOT_STARTED);
    }

    #[cfg(unix)]
    #[test]
    fn one_session_preserves_explicit_scope_and_clean_exit() {
        let mut ticket = RequestTicket::spawn(Duration::from_secs(5), |control| {
            let script = format!("{OPEN_AND_INVENTORY}\n{}", r#"
                IFS= read -r line || exit 1
                case "$line" in
                    *'"source_ids":["only"]'*) ;;
                    *) exit 2 ;;
                esac
                case "$line" in
                    *'"question":"  synthetic password = fixture-only 🧪é́\r\nEND ж  "'*) ;;
                    *) exit 3 ;;
                esac
                printf '%s\n' '{"version":1,"sequence":3,"op":"ask","payload":{"answer":"fixture","references":[]},"error":null}'
            "#);
            let mut session = fixture_open(fixture(&script), control)?;
            assert!(SdkTransport::start(fixture("exit 9"), control).is_err());
            assert_eq!(session.inventory()?, json!([{"id":"only","ready":true}]));
            let result = session.ask("  synthetic password = fixture-only 🧪é́\r\nEND ж  ", &["only".into()], false)?;
            assert!(session.ask("second", &["only".into()], false).is_err());
            assert!(SdkTransport::start(fixture("exit 9"), control).is_err());
            Ok(result)
        }).unwrap();
        assert_eq!(
            result_of(&mut ticket),
            Ok(json!({"answer":"fixture","references":[]}))
        );
        assert_eq!(ticket.child_cleanup(), ChildCleanup::Complete);
    }

    #[cfg(unix)]
    #[test]
    fn cancel_reaps_idle_child_while_operation_worker_is_held() {
        let (ready, reached) = mpsc::sync_channel(1);
        let (release, held) = mpsc::sync_channel(1);
        let mut ticket = RequestTicket::spawn(Duration::from_secs(10), move |control| {
            let script = format!("{OPEN_AND_INVENTORY}\nIFS= read -r line || exit 1");
            let mut session = fixture_open(fixture(&script), control)?;
            session.inventory()?;
            ready.send(()).unwrap();
            // Simulates local generation-fence work between provider calls.
            // The child must be reaped even though this worker cannot Drop it.
            let _ = held.recv();
            session.finish()
        })
        .unwrap();
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ticket.child_cleanup(), ChildCleanup::Running);
        ticket.cancel();
        assert_eq!(ticket.try_result(), Some(Err(TransportError::Uncertain)));
        wait_until(|| ticket.child_cleanup() == ChildCleanup::Complete);
        // The supervisor completed cleanup before this release.
        release.send(()).unwrap();
        assert_eq!(ticket.try_result(), None);
    }

    #[cfg(unix)]
    #[test]
    fn cancel_kills_and_reaps_child_with_partial_reply() {
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::AtomicU64;
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "memory-sdk-ticket-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700).create(&root).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let marker = root.join("ask-received");
        let fixture_marker = marker.clone();
        let mut ticket = RequestTicket::spawn(Duration::from_secs(10), move |control| {
            let script = format!(
                "{OPEN_AND_INVENTORY}\n{}",
                r#"
                IFS= read -r line || exit 1
                printf '%s' '{"version":1'
                printf '%s' "$$" > "$1"
                IFS= read -r line || exit 1
            "#
            );
            let mut command = fixture(&script);
            command.arg("fixture").arg(fixture_marker);
            let mut session = fixture_open(command, control)?;
            session.inventory()?;
            session.ask("masked fixture", &["only".into()], false)
        })
        .unwrap();
        wait_until(|| std::fs::read_to_string(&marker).is_ok_and(|s| !s.is_empty()));
        let pid = std::fs::read_to_string(&marker).unwrap();
        ticket.cancel();
        assert_eq!(ticket.try_result(), Some(Err(TransportError::Uncertain)));
        wait_until(|| ticket.child_cleanup() == ChildCleanup::Complete);
        #[cfg(target_os = "linux")]
        assert!(
            !Path::new("/proc").join(pid).exists(),
            "direct child not reaped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn deadline_covers_idle_time_and_prevents_late_provider_call() {
        let (ready, reached) = mpsc::sync_channel(1);
        let (release, held) = mpsc::sync_channel(1);
        let mut ticket = RequestTicket::spawn(Duration::from_secs(2), move |control| {
            let script = format!("{OPEN_AND_INVENTORY}\nIFS= read -r line || exit 1");
            let mut session = fixture_open(fixture(&script), control)?;
            session.inventory()?;
            ready.send(()).unwrap();
            let _ = held.recv();
            session.finish()
        })
        .unwrap();
        reached.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(result_of(&mut ticket), Err(TransportError::Uncertain));
        wait_until(|| ticket.child_cleanup() == ChildCleanup::Complete);
        release.send(()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dropped_ticket_cancels_without_waiting_for_worker() {
        let (ready, reached) = mpsc::sync_channel(1);
        let (release, held) = mpsc::sync_channel(1);
        let ticket = RequestTicket::spawn(Duration::from_secs(10), move |control| {
            let script = format!("{OPEN_AND_INVENTORY}\nIFS= read -r line || exit 1");
            let mut session = fixture_open(fixture(&script), control)?;
            session.inventory()?;
            ready.send(()).unwrap();
            let _ = held.recv();
            session.finish()
        })
        .unwrap();
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        let state = Arc::clone(&ticket.control.0);
        drop(ticket);
        wait_until(|| state.child_state.load(Ordering::Acquire) == REAPED);
        release.send(()).unwrap();
    }
}
