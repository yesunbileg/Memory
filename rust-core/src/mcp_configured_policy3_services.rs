//! Private request-scoped local oracle for configured MCP's Policy3Services.
//! This module owns no provider, archive, MCP transport, or SDK framing.
use super::{configured_archive_owner::Policy3Services, configured_provider::OwnerError};
use memory_rust_catalog::{
    local_archive_build::compact_clock::PinnedCompactClock,
    privacy,
    render::{CompactClock, OracleFailure},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    ops::Range,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_FIELD: usize = 2 * 1024 * 1024;
const MAX_REQUEST: usize = 6 * MAX_FIELD + 1024;
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_SPANS: usize = 100_000;
const MAX_TIMESTAMP: usize = 4096;
const MAX_CALLS: usize = 65_536;
const MAX_SESSION_BYTES: usize = 64 * 1024 * 1024;
const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const WORK_BUDGET: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(20);

#[derive(Serialize)]
struct Request<'a> {
    version: u8,
    policy: u8,
    operation: &'a str,
    text: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    version: u8,
    policy: u8,
    operation: String,
    sha256: String,
    result: serde_json::Value,
}

fn decode<T: DeserializeOwned>(
    raw: &[u8],
    request: &[u8],
    operation: &str,
) -> Result<T, OracleFailure> {
    if raw.is_empty() || raw.len() > MAX_RESPONSE {
        return Err(OracleFailure);
    }
    let reply: Reply = serde_json::from_slice(raw).map_err(|_| OracleFailure)?;
    if reply.version != 1
        || reply.policy != 3
        || reply.operation != operation
        || reply.sha256 != format!("{:x}", Sha256::digest(request))
    {
        return Err(OracleFailure);
    }
    serde_json::from_value(reply.result).map_err(|_| OracleFailure)
}

// A private process group protects teardown against inherited pipe handles.
// Do not signal an already reaped PID, which might have been reused.
struct LocalChild(Child, bool);
impl Drop for LocalChild {
    fn drop(&mut self) {
        if self.1 {
            return;
        }
        if let Some(pid) = rustix::process::Pid::from_raw(self.0.id() as i32) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Exchange {
    request: Vec<u8>,
    reply: mpsc::SyncSender<Result<Vec<u8>, OracleFailure>>,
}

fn exchange_loop(
    mut input: impl Write,
    output: impl Read,
    requests: mpsc::Receiver<Exchange>,
) -> Result<(), OracleFailure> {
    let mut output = BufReader::new(output);
    while let Ok(exchange) = requests.recv() {
        let result = (|| {
            input
                .write_all(&exchange.request)
                .map_err(|_| OracleFailure)?;
            input.write_all(b"\n").map_err(|_| OracleFailure)?;
            input.flush().map_err(|_| OracleFailure)?;
            let mut raw = Vec::new();
            (&mut output)
                .take((MAX_RESPONSE + 2) as u64)
                .read_until(b'\n', &mut raw)
                .map_err(|_| OracleFailure)?;
            if raw.len() > MAX_RESPONSE + 1 || raw.pop() != Some(b'\n') || raw.is_empty() {
                return Err(OracleFailure);
            }
            Ok(raw)
        })();
        let stop = result.is_err();
        if exchange.reply.send(result).is_err() || stop {
            return Err(OracleFailure);
        }
    }
    // Close stdin and verify no unsolicited response remains before EOF.
    drop(input);
    let mut trailing = [0_u8; 1];
    if output.read(&mut trailing).map_err(|_| OracleFailure)? != 0 {
        return Err(OracleFailure);
    }
    Ok(())
}

/// Clone only the cancellation capability, not the worker or any raw input.
/// The enclosing configured request can signal this from its cancellation path.
#[derive(Clone)]
pub struct Policy3Cancellation {
    flag: Arc<AtomicBool>,
    shared: Weak<Shared>,
    external: Arc<dyn Fn() -> bool + Send + Sync>,
}
impl Policy3Cancellation {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        // An idle worker can be killed immediately. If an exchange holds the
        // lock, its bounded poll observes the flag and kills/reaps instead.
        // An old token must never affect a later configured request.
        if let Some(shared) = self.shared.upgrade() {
            if let Ok(mut state) = shared.active.try_lock() {
                if let Some(active) = state.as_mut() {
                    if Arc::ptr_eq(&self.flag, &active.cancel.flag) {
                        active.poison();
                    }
                }
            };
        }
    }
    fn cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire) || (self.external)()
    }
    pub fn healthy(&self) -> bool {
        if self.cancelled() {
            return false;
        }
        self.shared.upgrade().is_some_and(|shared| {
            shared.active.lock().is_ok_and(|slot| {
                slot.as_ref().is_some_and(|active| {
                    !active.poisoned && Arc::ptr_eq(&self.flag, &active.cancel.flag)
                })
            })
        })
    }
}

fn remaining(deadline: Instant, cancel: &Policy3Cancellation) -> Result<Duration, OracleFailure> {
    if cancel.cancelled() {
        return Err(OracleFailure);
    }
    let time = deadline
        .checked_duration_since(Instant::now())
        .ok_or(OracleFailure)?;
    if time.is_zero() {
        return Err(OracleFailure);
    }
    Ok(time.min(POLL))
}

struct Resident {
    child: Option<LocalChild>,
    requests: Option<mpsc::SyncSender<Exchange>>,
    io: Option<JoinHandle<Result<(), OracleFailure>>>,
}

impl Resident {
    fn open(mut command: Command) -> Result<Self, OracleFailure> {
        let mut child = LocalChild(
            command
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| OracleFailure)?,
            false,
        );
        let input = child.0.stdin.take().ok_or(OracleFailure)?;
        let output = child.0.stdout.take().ok_or(OracleFailure)?;
        let (send, receive) = mpsc::sync_channel(1);
        let io = thread::Builder::new()
            .spawn(move || exchange_loop(input, output, receive))
            .map_err(|_| OracleFailure)?;
        Ok(Self {
            child: Some(child),
            requests: Some(send),
            io: Some(io),
        })
    }

    fn exchange(
        &self,
        request: Vec<u8>,
        deadline: Instant,
        cancel: &Policy3Cancellation,
    ) -> Result<Vec<u8>, OracleFailure> {
        remaining(deadline, cancel)?;
        let (send, receive) = mpsc::sync_channel(1);
        // Exactly one outstanding exchange, guarded by the request mutex.
        self.requests
            .as_ref()
            .ok_or(OracleFailure)?
            .try_send(Exchange {
                request,
                reply: send,
            })
            .map_err(|_| OracleFailure)?;
        loop {
            match receive.recv_timeout(remaining(deadline, cancel)?) {
                Ok(result) => {
                    remaining(deadline, cancel)?;
                    return result;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(OracleFailure),
            }
        }
    }

    fn finish(
        mut self,
        deadline: Instant,
        cancel: &Policy3Cancellation,
    ) -> Result<(), OracleFailure> {
        self.requests.take();
        loop {
            let delay = remaining(deadline, cancel)?;
            // Keep the PID unreaped until the reply pipe reaches EOF. If a
            // descendant unexpectedly holds that pipe, the deadline still
            // permits process-group cleanup instead of an unbounded join.
            if !self.io.as_ref().ok_or(OracleFailure)?.is_finished() {
                thread::sleep(delay);
                continue;
            }
            let child = self.child.as_mut().ok_or(OracleFailure)?;
            match child.0.try_wait().map_err(|_| OracleFailure)? {
                Some(status) => {
                    child.1 = true;
                    if !status.success() {
                        return Err(OracleFailure);
                    }
                    break;
                }
                None => thread::sleep(delay),
            }
        }
        self.io
            .take()
            .ok_or(OracleFailure)?
            .join()
            .map_err(|_| OracleFailure)??;
        remaining(deadline, cancel)?;
        Ok(())
    }
}

impl Drop for Resident {
    fn drop(&mut self) {
        self.requests.take();
        // Kill/reap before joining blocked pipe I/O. The installed worker
        // disables subprocess accelerators and refuses new child launches.
        drop(self.child.take());
        if let Some(io) = self.io.take() {
            let _ = io.join();
        }
    }
}

struct ActiveRequest {
    resident: Option<Resident>,
    poisoned: bool,
    spent: Duration,
    cancel: Policy3Cancellation,
    calls: usize,
    bytes: usize,
}

impl ActiveRequest {
    fn poison(&mut self) {
        self.poisoned = true;
        drop(self.resident.take());
    }

    fn call<T: DeserializeOwned>(
        &mut self,
        command: impl FnOnce() -> Command,
        operation: &str,
        text: Option<&str>,
    ) -> Result<T, OracleFailure> {
        let start = Instant::now();
        let result = (|| {
            if self.poisoned || self.calls >= MAX_CALLS {
                return Err(OracleFailure);
            }
            let deadline = start
                + WORK_BUDGET
                    .checked_sub(self.spent)
                    .ok_or(OracleFailure)?
                    .min(FRAME_TIMEOUT);
            remaining(deadline, &self.cancel)?;
            let raw = serde_json::to_vec(&Request {
                version: 1,
                policy: 3,
                operation,
                text,
            })
            .map_err(|_| OracleFailure)?;
            if raw.len() > MAX_REQUEST {
                return Err(OracleFailure);
            }
            self.bytes = self.bytes.checked_add(raw.len() + 1).ok_or(OracleFailure)?;
            if self.bytes > MAX_SESSION_BYTES {
                return Err(OracleFailure);
            }
            self.calls += 1;
            // First admitted operation starts the worker. No restart after
            // refusal, cancellation, timeout or invalid response.
            if self.resident.is_none() {
                self.resident = Some(Resident::open(command())?);
            }
            let reply = self.resident.as_ref().ok_or(OracleFailure)?.exchange(
                raw.clone(),
                deadline,
                &self.cancel,
            )?;
            self.bytes = self
                .bytes
                .checked_add(reply.len() + 1)
                .ok_or(OracleFailure)?;
            if self.bytes > MAX_SESSION_BYTES {
                return Err(OracleFailure);
            }
            let decoded = decode(&reply, &raw, operation)?;
            remaining(deadline, &self.cancel)?;
            Ok(decoded)
        })();
        if result.is_err() {
            self.poison();
        }
        result
    }
}

struct Shared {
    python: Option<PathBuf>,
    tzpath: Option<OsString>,
    active: Mutex<Option<ActiveRequest>>,
}

pub struct LocalPolicy3Services(Arc<Shared>);
pub struct Policy3Controller(Arc<Shared>);

/// One guard per configured request; the archive owner (and its generation
/// fence) can persist across requests. The guard must cover all callbacks.
#[must_use = "hold through the configured call and finish before releasing a result"]
pub struct Policy3Request<'a> {
    controller: &'a mut Policy3Controller,
    cancel: Policy3Cancellation,
    finished: bool,
}

impl Policy3Controller {
    pub fn begin_request(&mut self) -> Result<Policy3Request<'_>, OwnerError> {
        self.begin_request_with(|| false)
    }

    pub fn begin_request_with(
        &mut self,
        external: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Policy3Request<'_>, OwnerError> {
        let cancel = Policy3Cancellation {
            flag: Arc::new(AtomicBool::new(false)),
            shared: Arc::downgrade(&self.0),
            external: Arc::new(external),
        };
        {
            let mut active = self.0.active.lock().map_err(|_| OwnerError::Unavailable)?;
            if active.is_some() {
                return Err(OwnerError::Unavailable);
            }
            *active = Some(ActiveRequest {
                resident: None,
                poisoned: false,
                spent: Duration::ZERO,
                cancel: cancel.clone(),
                calls: 0,
                bytes: 0,
            });
        }
        Ok(Policy3Request {
            controller: self,
            cancel,
            finished: false,
        })
    }
}

impl Policy3Request<'_> {
    pub fn cancellation(&self) -> Policy3Cancellation {
        self.cancel.clone()
    }

    /// Require successful EOF/exit before releasing an answer. A poisoned
    /// oracle cannot be made healthy by a subsequent successful callback.
    pub fn finish(mut self) -> Result<(), OwnerError> {
        let mut active = self
            .controller
            .0
            .active
            .lock()
            .map_err(|_| OwnerError::Unavailable)?
            .take()
            .ok_or(OwnerError::Unavailable)?;
        self.finished = true;
        if active.poisoned || self.cancel.cancelled() {
            return Err(OwnerError::Unavailable);
        }
        if let Some(resident) = active.resident.take() {
            let deadline = Instant::now()
                + WORK_BUDGET
                    .checked_sub(active.spent)
                    .ok_or(OwnerError::Unavailable)?
                    .min(FRAME_TIMEOUT);
            resident
                .finish(deadline, &self.cancel)
                .map_err(|_| OwnerError::Unavailable)?;
        }
        if self.cancel.cancelled() {
            return Err(OwnerError::Unavailable);
        }
        Ok(())
    }
}

impl Drop for Policy3Request<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel.cancel();
            // Cancellation also interrupts a blocked frame on another thread.
            // Recover poisoned locks only to tear down, never to accept data.
            let mut active = self
                .controller
                .0
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            drop(active.take());
        }
    }
}

impl LocalPolicy3Services {
    pub fn new(trusted_python: &Path) -> Result<(Self, Policy3Controller), OwnerError> {
        if !trusted_python.is_absolute() || !trusted_python.is_file() {
            return Err(OwnerError::Unavailable);
        }
        Ok(Self::with_python(Some(trusted_python.to_owned())))
    }

    // No interpreter exists in the native-only request configuration.
    pub fn new_native() -> (Self, Policy3Controller) {
        Self::with_python(None)
    }

    fn with_python(python: Option<PathBuf>) -> (Self, Policy3Controller) {
        let shared = Arc::new(Shared {
            python,
            tzpath: std::env::var_os("PYTHONTZPATH"),
            active: Mutex::new(None),
        });
        (Self(Arc::clone(&shared)), Policy3Controller(shared))
    }

    fn command(&self, python: &Path) -> Command {
        let mut command = Command::new(python);
        command
            .args(["-I", "-B", "-m", "ai_memory.rust_mcp_policy3_worker"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C.UTF-8")
            .current_dir("/");
        if let Some(path) = &self.0.tzpath {
            command.env("PYTHONTZPATH", path);
        }
        command
    }

    fn call<T: DeserializeOwned, U>(
        &self,
        operation: &str,
        text: Option<&str>,
        check: impl FnOnce(T) -> Result<U, OracleFailure>,
    ) -> Result<U, OracleFailure> {
        let mut state = self.0.active.lock().map_err(|_| OracleFailure)?;
        let active = state.as_mut().ok_or(OracleFailure)?;
        let Some(python) = self.0.python.as_deref() else {
            active.poison();
            return Err(OracleFailure);
        };
        let start = Instant::now();
        let result = active
            .call(|| self.command(python), operation, text)
            .and_then(check);
        // Count validation too, not only pipe time. Do not impose a deadline
        // on the enclosing provider operation while the oracle is idle.
        let total = start.elapsed();
        active.spent = active.spent.saturating_add(total);
        if active.cancel.cancelled() || total >= FRAME_TIMEOUT || active.spent >= WORK_BUDGET {
            active.poison();
            return Err(OracleFailure);
        }
        if result.is_err() {
            active.poison();
        }
        result
    }

    // Reuse the already-qualified R92 exact clock subset rather than assuming
    // that Ulaanbaatar used UTC+08 at every historical timestamp. The rest
    // stays with the installed canonical worker, including custom TZ data.
    fn native_compact_clock(
        &self,
        stamp: Option<&str>,
    ) -> Option<Result<Option<CompactClock>, OwnerError>> {
        if self.0.tzpath.is_some() {
            return None;
        }
        let mut state = match self.0.active.lock() {
            Ok(state) => state,
            Err(_) => return Some(Err(OwnerError::Unavailable)),
        };
        let Some(active) = state.as_mut() else {
            return Some(Err(OwnerError::Unavailable));
        };
        // Once a resident has opened, it remains the single timezone
        // authority for that request. In particular, do not substitute a
        // view of a newly changed zone file for its cached view.
        if active.resident.is_some() {
            return None;
        }
        if active.poisoned || active.cancel.cancelled() || active.calls >= MAX_CALLS {
            active.poison();
            return Some(Err(OwnerError::Unavailable));
        }
        let started = Instant::now();
        let clock = PinnedCompactClock::open()?.compact_clock(stamp)?;
        let result = (|| {
            let raw = serde_json::to_vec(&Request {
                version: 1,
                policy: 3,
                operation: "compact_clock",
                text: stamp,
            })
            .map_err(|_| OwnerError::Unavailable)?;
            let reply = serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "policy": 3,
                "operation": "compact_clock",
                "sha256": format!("{:x}", Sha256::digest(&raw)),
                "result": clock.as_ref().map(|c| [c.month, c.day, c.hour, c.minute]),
            }))
            .map_err(|_| OwnerError::Unavailable)?;
            let total = started.elapsed();
            active.bytes = active
                .bytes
                .checked_add(raw.len() + reply.len() + 2)
                .ok_or(OwnerError::Unavailable)?;
            active.calls += 1;
            active.spent = active.spent.saturating_add(total);
            if active.cancel.cancelled()
                || total >= FRAME_TIMEOUT
                || active.spent >= WORK_BUDGET
                || raw.len() > MAX_REQUEST
                || reply.len() > MAX_RESPONSE
                || active.bytes > MAX_SESSION_BYTES
            {
                return Err(OwnerError::Unavailable);
            }
            Ok(clock)
        })();
        if result.is_err() {
            active.poison();
        }
        Some(result)
    }

    // Only complete native classification may replace the local oracle.
    // Unknown grammar retains the canonical path; cancellation and exhausted
    // budgets are hard failures, never permission to restart a worker.
    fn native_privacy<T: Serialize>(
        &self,
        operation: &str,
        text: &str,
        evaluate: impl FnOnce() -> Option<T>,
    ) -> Option<Result<T, OracleFailure>> {
        let mut state = match self.0.active.lock() {
            Ok(state) => state,
            Err(_) => return Some(Err(OracleFailure)),
        };
        let Some(active) = state.as_mut() else {
            return Some(Err(OracleFailure));
        };
        if active.poisoned
            || active.cancel.cancelled()
            || active.calls >= MAX_CALLS
            || active.spent >= WORK_BUDGET
        {
            active.poison();
            return Some(Err(OracleFailure));
        }
        if active.resident.is_some() {
            return None;
        }
        let start = Instant::now();
        let value = evaluate();
        let elapsed = start.elapsed();
        active.spent = active.spent.saturating_add(elapsed);
        if active.cancel.cancelled() || elapsed >= FRAME_TIMEOUT || active.spent >= WORK_BUDGET {
            active.poison();
            return Some(Err(OracleFailure));
        }
        let value = value?;
        let result = (|| {
            let raw = serde_json::to_vec(&Request {
                version: 1,
                policy: 3,
                operation,
                text: Some(text),
            })
            .map_err(|_| OracleFailure)?;
            let reply = serde_json::to_vec(&serde_json::json!({
                "version": 1, "policy": 3, "operation": operation,
                "sha256": format!("{:x}", Sha256::digest(&raw)),
                "result": &value,
            }))
            .map_err(|_| OracleFailure)?;
            active.bytes = active
                .bytes
                .checked_add(raw.len() + reply.len() + 2)
                .ok_or(OracleFailure)?;
            active.calls += 1;
            let total = start.elapsed();
            active.spent = active.spent.saturating_add(total.saturating_sub(elapsed));
            if active.cancel.cancelled()
                || total >= FRAME_TIMEOUT
                || active.spent >= WORK_BUDGET
                || raw.len() > MAX_REQUEST
                || reply.len() > MAX_RESPONSE
                || active.bytes > MAX_SESSION_BYTES
            {
                return Err(OracleFailure);
            }
            Ok(value)
        })();
        if result.is_err() {
            active.poison();
        }
        Some(result)
    }

    fn refuse(&self) -> OracleFailure {
        if let Ok(mut state) = self.0.active.lock() {
            if let Some(active) = state.as_mut() {
                active.poison();
            }
        }
        OracleFailure
    }
}

fn checked_ranges(text: &str, pairs: Vec<[usize; 2]>) -> Result<Vec<Range<usize>>, OracleFailure> {
    if pairs.len() > MAX_SPANS {
        return Err(OracleFailure);
    }
    let limit = text.chars().count();
    let mut end = 0;
    let mut ranges = Vec::with_capacity(pairs.len());
    let mut chars = text.chars();
    for [left, right] in pairs {
        if left < end || (!ranges.is_empty() && left == end) || left >= right || right > limit {
            return Err(OracleFailure);
        }
        // Worker spans describe only changed scalars, never existing stars or
        // CR/LF. Check this invariant in a single ordered traversal.
        if chars.by_ref().take(left - end).count() != left - end
            || chars
                .by_ref()
                .take(right - left)
                .any(|ch| matches!(ch, '*' | '\r' | '\n'))
        {
            return Err(OracleFailure);
        }
        ranges.push(left..right);
        end = right;
    }
    Ok(ranges)
}

// Project native redaction to the canonical changed Unicode scalar ranges.
fn native_span_pairs(text: &str) -> Option<Vec<[usize; 2]>> {
    let masked = privacy::redact_sensitive(text).ok()?;
    if text.chars().count() != masked.chars().count() {
        return None;
    }
    let mut pairs = Vec::new();
    let mut start = None;
    for (i, (old, new)) in text.chars().zip(masked.chars()).enumerate() {
        if old != new {
            if new != '*' || matches!(old, '\r' | '\n') {
                return None;
            }
            start.get_or_insert(i);
        } else if let Some(left) = start.take() {
            pairs.push([left, i]);
            if pairs.len() > MAX_SPANS {
                return None;
            }
        }
    }
    if let Some(left) = start {
        pairs.push([left, text.chars().count()]);
    }
    (pairs.len() <= MAX_SPANS).then_some(pairs)
}

impl Policy3Services for LocalPolicy3Services {
    fn healthy(&self) -> bool {
        self.0.active.lock().is_ok_and(|slot| {
            slot.as_ref()
                .is_some_and(|active| !active.poisoned && !active.cancel.cancelled())
        })
    }
    fn spans(&self, text: &str) -> Result<Vec<Range<usize>>, OracleFailure> {
        if text.len() > MAX_FIELD {
            return Err(self.refuse());
        }
        if let Some(result) = self.native_privacy("spans", text, || native_span_pairs(text)) {
            return result
                .and_then(|pairs| checked_ranges(text, pairs))
                .map_err(|_| self.refuse());
        }
        self.call("spans", Some(text), |pairs: Vec<[usize; 2]>| {
            checked_ranges(text, pairs)
        })
    }
    fn finds_secret(&self, text: &str) -> Result<bool, OracleFailure> {
        if text.len() > MAX_FIELD {
            return Err(self.refuse());
        }
        if let Some(result) = self.native_privacy("finds_secret", text, || {
            privacy::find_sensitive(text)
                .ok()
                .map(|labels| !labels.is_empty())
        }) {
            return result;
        }
        self.call("finds_secret", Some(text), Ok)
    }
    fn compact_clock(&self, timestamp: Option<&str>) -> Result<Option<CompactClock>, OwnerError> {
        if timestamp.is_some_and(|value| value.len() > MAX_TIMESTAMP) {
            self.refuse();
            return Err(OwnerError::Unavailable);
        }
        if let Some(proved) = self.native_compact_clock(timestamp) {
            return proved;
        }
        let clock: Option<[u8; 4]> = self
            .call("compact_clock", timestamp, |clock: Option<[u8; 4]>| {
                if let Some([month, day, hour, minute]) = clock {
                    let days = match month {
                        2 => 29,
                        4 | 6 | 9 | 11 => 30,
                        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                        _ => 0,
                    };
                    if day == 0 || day > days || hour > 23 || minute > 59 {
                        return Err(OracleFailure);
                    }
                }
                Ok(clock)
            })
            .map_err(|_| OwnerError::Unavailable)?;
        Ok(clock.map(|[month, day, hour, minute]| CompactClock {
            month,
            day,
            hour,
            minute,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proved_clock_retains_the_resident_request_fence() {
        const STAMP: &str = "2026-01-01T20:34:56Z";
        let (oracle, mut controller) = LocalPolicy3Services::new(Path::new("/bin/false"))
            .ok()
            .unwrap();
        assert!(oracle.compact_clock(Some(STAMP)).is_err());

        // Some hosts intentionally carry different ZoneInfo data or override
        // PYTHONTZPATH. That is not a licensed native qualification.
        if PinnedCompactClock::open()
            .and_then(|clock| clock.compact_clock(Some(STAMP)))
            .is_none()
        {
            return;
        }
        let request = controller.begin_request().ok().unwrap();
        let clock = oracle.compact_clock(Some(STAMP)).ok().flatten().unwrap();
        assert_eq!(
            [clock.month, clock.day, clock.hour, clock.minute],
            [1, 2, 4, 34]
        );
        {
            let state = oracle.0.active.lock().unwrap();
            let active = state.as_ref().unwrap();
            assert!(active.resident.is_none());
            assert_eq!(active.calls, 1);
            assert!(active.bytes > STAMP.len());
        }
        assert!(request.finish().is_ok());

        let request = controller.begin_request().ok().unwrap();
        request.cancellation().cancel();
        assert!(oracle.compact_clock(Some(STAMP)).is_err());
        assert!(request.finish().is_err());
    }

    #[test]
    fn admitted_native_privacy_matches_python_without_worker() {
        use std::process::Command;
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("checkout");
        let python = std::env::var_os("MEMORY_PARITY_PYTHON")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let venv = root.join(".venv/bin/python");
                if venv.is_file() {
                    venv
                } else {
                    "python3".into()
                }
            });
        let inputs = [
            "Discussed Rust migration phases and unit test structure.",
            "password = synthetic-value",
            "password = ***************",
            "",
        ];
        let output = Command::new(python).current_dir(root)
            .env("PYTHONPATH", root.join("src")).env("PYTHONDONTWRITEBYTECODE", "1")
            .arg("-c").arg("import json,sys; from ai_memory import privacy; from ai_memory.rust_mcp_policy3_worker import _spans; print(json.dumps([[_spans(s,privacy.redact_sensitive(s)),bool(privacy.find_sensitive(s))] for s in sys.argv[1:]]))")
            .args(inputs).output().expect("Python oracle");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected: Vec<(Vec<[usize; 2]>, bool)> =
            serde_json::from_slice(&output.stdout).expect("oracle");
        let (oracle, mut controller) = LocalPolicy3Services::new(Path::new("/bin/false"))
            .ok()
            .expect("sentinel");
        let request = controller.begin_request().ok().expect("request");
        for (text, (spans, finding)) in inputs.into_iter().zip(expected) {
            assert_eq!(
                oracle.spans(text).ok(),
                Some(spans.into_iter().map(|[a, b]| a..b).collect()),
                "{}",
                text
            );
            assert_eq!(oracle.finds_secret(text).ok(), Some(finding));
        }
        assert!(
            oracle
                .0
                .active
                .lock()
                .expect("active")
                .as_ref()
                .expect("request")
                .resident
                .is_none()
        );
        assert!(request.finish().is_ok());
        // Non-admitted native grammar must not yield an empty plan. A dead
        // canonical worker makes the whole request fail closed.
        let request = controller.begin_request().ok().expect("request");
        assert!(oracle.spans("password = Монгол").is_err());
        assert!(request.finish().is_err());
        let request = controller.begin_request().ok().expect("request");
        request.cancellation().cancel();
        assert!(oracle.spans("ordinary text").is_err());
        assert!(request.finish().is_err());
    }

    #[test]
    fn unicode_ranges_and_order() {
        assert!(
            matches!(checked_ranges("Ө😀abc", vec![[1, 2], [3, 5]]), Ok(v) if v == vec![1..2, 3..5])
        );
        assert!(checked_ranges("Ө😀abc", vec![[1, 3], [2, 5]]).is_err());
        assert!(checked_ranges("Ө😀abc", vec![[1, 7]]).is_err());
        assert!(checked_ranges("a*b", vec![[0, 2]]).is_err());
        assert!(checked_ranges("a\nb", vec![[1, 2]]).is_err());
        assert!(checked_ranges("abc", vec![[0, 1], [1, 2]]).is_err());
    }
    #[test]
    fn strict_receipt_binding() {
        let request = b"synthetic";
        let reply = serde_json::json!({"version":1,"policy":3,"operation":"finds_secret","sha256":format!("{:x}",Sha256::digest(request)),"result":false});
        let raw = serde_json::to_vec(&reply).unwrap();
        assert!(matches!(
            decode::<bool>(&raw, request, "finds_secret"),
            Ok(false)
        ));
        assert!(decode::<bool>(&raw, b"different", "finds_secret").is_err());
        assert!(decode::<bool>(&raw, request, "spans").is_err());
        let mut malformed = reply;
        malformed["result"] = serde_json::json!(0);
        assert!(
            decode::<bool>(
                &serde_json::to_vec(&malformed).unwrap(),
                request,
                "finds_secret"
            )
            .is_err()
        );
        let absent = serde_json::json!({"version":1,"policy":3,"operation":"compact_clock","sha256":format!("{:x}",Sha256::digest(request))});
        assert!(
            decode::<Option<[u8; 4]>>(
                &serde_json::to_vec(&absent).unwrap(),
                request,
                "compact_clock"
            )
            .is_err()
        );
    }
    #[test]
    fn resident_refusal_timeout_and_cancel() {
        for script in ["exit 1", "sleep 60 & wait", "head -c 2097154 /dev/zero"] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            let Ok(resident) = Resident::open(command) else {
                panic!("fixture spawn failed")
            };
            let cancel = Policy3Cancellation {
                flag: Arc::new(AtomicBool::new(false)),
                shared: Weak::new(),
                external: Arc::new(|| false),
            };
            let start = Instant::now();
            assert!(
                resident
                    .exchange(
                        b"fixture".to_vec(),
                        start + Duration::from_millis(150),
                        &cancel
                    )
                    .is_err()
            );
            drop(resident);
            assert!(start.elapsed() < Duration::from_secs(5));
        }
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 60 & wait"]);
        let Ok(resident) = Resident::open(command) else {
            panic!("fixture spawn failed")
        };
        let cancel = Policy3Cancellation {
            flag: Arc::new(AtomicBool::new(false)),
            shared: Weak::new(),
            external: Arc::new(|| false),
        };
        let signal = cancel.clone();
        let thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            signal.cancel();
        });
        let start = Instant::now();
        assert!(
            resident
                .exchange(
                    b"fixture".to_vec(),
                    start + Duration::from_secs(10),
                    &cancel
                )
                .is_err()
        );
        drop(resident);
        thread.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn clean_finish_requires_eof_and_no_unsolicited_frames() {
        for (script, success) in [
            (
                "read -r line; printf 'fixture\\n'; read -r extra || exit 0",
                true,
            ),
            ("read -r line; printf 'fixture\\nextra\\n'; exit 0", false),
            (
                "read -r line; printf 'fixture\\n'; sleep 60 & exit 0",
                false,
            ),
        ] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            let Ok(resident) = Resident::open(command) else {
                panic!("fixture spawn failed")
            };
            let cancel = Policy3Cancellation {
                flag: Arc::new(AtomicBool::new(false)),
                shared: Weak::new(),
                external: Arc::new(|| false),
            };
            let start = Instant::now();
            assert!(
                matches!(resident.exchange(b"fixture".to_vec(), start + Duration::from_secs(2), &cancel), Ok(raw) if raw.as_slice() == b"fixture")
            );
            assert_eq!(
                resident
                    .finish(Instant::now() + Duration::from_millis(300), &cancel)
                    .is_ok(),
                success
            );
            assert!(start.elapsed() < Duration::from_secs(5));
        }
    }

    #[test]
    #[ignore = "requires a trusted installed synthetic-test interpreter"]
    fn installed_worker_policy3_contract() {
        let python = std::env::var_os("AI_MEMORY_POLICY3_TEST_PYTHON")
            .expect("fixture interpreter required");
        let Ok((oracle, mut controller)) = LocalPolicy3Services::new(Path::new(&python)) else {
            panic!("fixture interpreter refused");
        };
        assert!(oracle.spans("outside scope").is_err());
        let Ok(request) = controller.begin_request() else {
            panic!("request refused")
        };
        let text = "password = 'synthetic-private-value'\r\nӨ😀";
        let masked = memory_rust_catalog::render::mask_for_upload(
            text,
            |s| oracle.spans(s),
            |s| oracle.finds_secret(s),
        );
        assert_ne!(masked.as_str(), "***");
        assert!(!masked.as_str().contains("synthetic-private-value"));
        assert_eq!(masked.as_str().chars().count(), text.chars().count());
        let pid = oracle
            .0
            .active
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .resident
            .as_ref()
            .unwrap()
            .child
            .as_ref()
            .unwrap()
            .0
            .id();
        for _ in 0..3 {
            assert!(matches!(oracle.finds_secret(masked.as_str()), Ok(false)));
        }
        let Ok(Some(clock)) = oracle.compact_clock(Some("2026-01-01T20:34:56Z")) else {
            panic!("clock refused");
        };
        assert_eq!(
            [clock.month, clock.day, clock.hour, clock.minute],
            [1, 2, 4, 34]
        );
        assert_eq!(
            pid,
            oracle
                .0
                .active
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .resident
                .as_ref()
                .unwrap()
                .child
                .as_ref()
                .unwrap()
                .0
                .id()
        );
        let stale = request.cancellation();
        assert!(request.finish().is_ok());
        assert!(oracle.spans(text).is_err());
        let Ok(request) = controller.begin_request() else {
            panic!("request refused")
        };
        stale.cancel(); // old request cannot cancel new session
        assert!(matches!(oracle.finds_secret(masked.as_str()), Ok(false)));
        request.cancellation().cancel(); // kill idle child without waiting for next frame
        assert!(
            oracle
                .0
                .active
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .resident
                .is_none()
        );
        assert!(oracle.spans(text).is_err());
        assert!(request.finish().is_err());
    }
}
