//! Resident transport for the installed local policy oracle. A final exact-byte
//! receipt is returned only after verified clean EOF and child exit.
use memory_rust_catalog::{
    local_sync_prequeue::{Policy3, Receipt},
    render::{CompactClock, OracleFailure},
};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    ops::Range,
    os::{
        fd::AsFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_INPUT: usize = 6 * MAX_BYTES + 1024;
const MAX_REPLY: usize = MAX_BYTES;
const MAX_SPANS: usize = 100_000;
const MAX_TIMESTAMP: usize = 4096;
const MAX_CALLS: usize = 65_536;
const MAX_SESSION: usize = 64 * 1024 * 1024;
const FRAME_TIMEOUT: Duration = Duration::from_secs(8);

struct Peer(Child);
impl Drop for Peer {
    fn drop(&mut self) {
        if !self.0.try_wait().is_ok_and(|status| status.is_some()) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply<T> {
    version: u8,
    policy: u8,
    operation: String,
    sha256: String,
    result: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultBytes {
    snapshot_sha256: String,
    byte_length: usize,
}

fn hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn nonblock(fd: impl AsFd) -> Result<(), OracleFailure> {
    let fd = fd.as_fd();
    let old = fcntl_getfl(fd).map_err(|_| OracleFailure)?;
    fcntl_setfl(fd, old | OFlags::NONBLOCK).map_err(|_| OracleFailure)
}

fn until(deadline: Instant) -> Result<(), OracleFailure> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or(OracleFailure)?;
    std::thread::sleep(Duration::from_millis(2).min(remaining));
    Ok(())
}

fn timed_write(
    input: &mut ChildStdin,
    mut bytes: &[u8],
    deadline: Instant,
) -> Result<(), OracleFailure> {
    while !bytes.is_empty() {
        if Instant::now() >= deadline {
            return Err(OracleFailure);
        }
        match input.write(bytes) {
            Ok(0) => return Err(OracleFailure),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => until(deadline)?,
            _ => return Err(OracleFailure),
        }
    }
    Ok(())
}

fn timed_read(
    output: &mut BufReader<ChildStdout>,
    deadline: Instant,
) -> Result<Vec<u8>, OracleFailure> {
    let mut frame = Vec::new();
    loop {
        if Instant::now() >= deadline {
            return Err(OracleFailure);
        }
        match output.fill_buf() {
            Ok([]) => return Err(OracleFailure),
            Ok(bytes) => {
                let end = bytes.iter().position(|b| *b == b'\n');
                let len = end.map_or(bytes.len(), |i| i + 1);
                if frame.len() + len > MAX_REPLY + 1 {
                    return Err(OracleFailure);
                }
                frame.extend_from_slice(&bytes[..len]);
                output.consume(len);
                if end.is_some() {
                    frame.pop();
                    if frame.is_empty() || frame.contains(&b'\r') {
                        return Err(OracleFailure);
                    }
                    return Ok(frame);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => until(deadline)?,
            _ => return Err(OracleFailure),
        }
    }
}

struct Resident {
    child: Peer,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

/// One pinned installed worker for all fields of one pending snapshot. The
/// same route can verify one already-immutable snapshot with no field calls.
pub(super) struct ResidentPolicy3 {
    peer: Option<Resident>,
    deadline: Instant,
    calls: usize,
    total: usize,
    custom_tzdata: bool,
}

impl ResidentPolicy3 {
    /// Caller obtains this interpreter from the already qualified installed
    /// sibling launcher. No PATH search, ambient Python modules or SDK state.
    pub(super) fn open(python: &Path, deadline: Instant) -> Result<Self, OracleFailure> {
        if !python.is_absolute() || Instant::now() >= deadline {
            return Err(OracleFailure);
        }
        let metadata = fs::metadata(python).map_err(|_| OracleFailure)?;
        let uid = rustix::process::geteuid().as_raw();
        if !metadata.is_file()
            || (metadata.uid() != 0 && metadata.uid() != uid)
            || metadata.mode() & 0o6022 != 0
            || metadata.mode() & 0o111 == 0
        {
            return Err(OracleFailure);
        }
        let mut child = Peer(
            Command::new(python)
                .args(["-I", "-B", "-m", "ai_memory.rust_mcp_policy3_worker"])
                .env_clear()
                .env("LC_ALL", "C.UTF-8")
                .env(
                    "AI_MEMORY_PRIVATE_WORKER_PARENT",
                    std::process::id().to_string(),
                )
                .current_dir("/")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| OracleFailure)?,
        );
        let input = child.0.stdin.take().ok_or(OracleFailure)?;
        let output = child.0.stdout.take().ok_or(OracleFailure)?;
        nonblock(&input)?;
        nonblock(&output)?;
        Ok(Self {
            peer: Some(Resident {
                child,
                input: Some(input),
                output: BufReader::new(output),
            }),
            deadline,
            calls: 0,
            total: 0,
            custom_tzdata: std::env::var_os("PYTHONTZPATH").is_some(),
        })
    }

    fn request<T: DeserializeOwned>(
        &mut self,
        operation: &str,
        text: Option<&str>,
    ) -> Result<T, OracleFailure> {
        let result = (|| {
            let deadline = self.deadline.min(Instant::now() + FRAME_TIMEOUT);
            self.calls = self.calls.checked_add(1).ok_or(OracleFailure)?;
            if self.calls > MAX_CALLS || Instant::now() >= deadline {
                return Err(OracleFailure);
            }
            let mut bytes = serde_json::to_vec(&serde_json::json!({
                "version":1,"policy":3,"operation":operation,"text":text,
            }))
            .map_err(|_| OracleFailure)?;
            if bytes.len() > MAX_INPUT {
                return Err(OracleFailure);
            }
            let request_sha = hex(&bytes);
            bytes.push(b'\n');
            self.total = self.total.checked_add(bytes.len()).ok_or(OracleFailure)?;
            if self.total > MAX_SESSION {
                return Err(OracleFailure);
            }
            let peer = self.peer.as_mut().ok_or(OracleFailure)?;
            timed_write(peer.input.as_mut().ok_or(OracleFailure)?, &bytes, deadline)?;
            let frame = timed_read(&mut peer.output, deadline)?;
            self.total = self
                .total
                .checked_add(frame.len() + 1)
                .ok_or(OracleFailure)?;
            if self.total > MAX_SESSION || Instant::now() >= deadline {
                return Err(OracleFailure);
            }
            let reply: Reply<T> = serde_json::from_slice(&frame).map_err(|_| OracleFailure)?;
            if reply.version != 1
                || reply.policy != 3
                || reply.operation != operation
                || reply.sha256 != request_sha
            {
                return Err(OracleFailure);
            }
            Ok(reply.result)
        })();
        if result.is_err() {
            self.peer.take();
        }
        result
    }

    fn finish(&mut self) -> Result<(), OracleFailure> {
        let mut peer = self.peer.take().ok_or(OracleFailure)?;
        drop(peer.input.take());
        let deadline = self.deadline.min(Instant::now() + FRAME_TIMEOUT);
        let mut byte = [0_u8; 1];
        loop {
            if Instant::now() >= deadline {
                return Err(OracleFailure);
            }
            match peer.output.read(&mut byte) {
                Ok(0) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => until(deadline)?,
                _ => return Err(OracleFailure),
            }
        }
        loop {
            if Instant::now() >= deadline {
                return Err(OracleFailure);
            }
            match peer.child.0.try_wait().map_err(|_| OracleFailure)? {
                Some(status) if status.success() => return Ok(()),
                Some(_) => return Err(OracleFailure),
                None => until(deadline)?,
            }
        }
    }

    fn refuse<T>(&mut self) -> Result<T, OracleFailure> {
        self.peer.take();
        Err(OracleFailure)
    }
}

impl Policy3 for ResidentPolicy3 {
    fn spans(&mut self, text: &str) -> Result<Vec<Range<usize>>, OracleFailure> {
        if text.len() > MAX_BYTES {
            return self.refuse();
        }
        let pairs: Vec<[usize; 2]> = self.request("spans", Some(text))?;
        if pairs.len() > MAX_SPANS {
            return self.refuse();
        }
        let mut spans = Vec::with_capacity(pairs.len());
        let mut chars = text.chars();
        let mut last = 0;
        for [left, right] in pairs {
            if left < last
                || left >= right
                || (!spans.is_empty() && left == last)
                || chars.by_ref().take(left - last).count() != left - last
            {
                return self.refuse();
            }
            let mut count = 0;
            for ch in chars.by_ref().take(right - left) {
                if matches!(ch, '*' | '\r' | '\n') {
                    return self.refuse();
                }
                count += 1;
            }
            if count != right - left {
                return self.refuse();
            }
            spans.push(left..right);
            last = right;
        }
        Ok(spans)
    }

    fn finds_secret(&mut self, text: &str) -> Result<bool, OracleFailure> {
        if text.len() > MAX_BYTES {
            return self.refuse();
        }
        self.request("finds_secret", Some(text))
    }

    fn compact_clock(
        &mut self,
        stamp: Option<&str>,
    ) -> Result<Option<CompactClock>, OracleFailure> {
        // The sanitized worker uses system tzdata; do not silently reinterpret
        // a clock if the caller configured a different Python zoneinfo source.
        if self.custom_tzdata || stamp.is_some_and(|s| s.len() > MAX_TIMESTAMP) {
            return self.refuse();
        }
        let value: Option<[u8; 4]> = self.request("compact_clock", stamp)?;
        let Some([month, day, hour, minute]) = value else {
            return Ok(None);
        };
        let days = match month {
            2 => 29,
            4 | 6 | 9 | 11 => 30,
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            _ => 0,
        };
        if day == 0 || day > days || hour > 23 || minute > 59 {
            return self.refuse();
        }
        Ok(Some(CompactClock {
            month,
            day,
            hour,
            minute,
        }))
    }

    fn verify_outbound(&mut self, text: &str) -> Result<Receipt, OracleFailure> {
        if text.is_empty() || text.len() > MAX_BYTES {
            return self.refuse();
        }
        let verdict: ResultBytes = self.request("verify_outbound", Some(text))?;
        if verdict.byte_length != text.len() || verdict.snapshot_sha256 != hex(text.as_bytes()) {
            return self.refuse();
        }
        // An unsolicited/extra reply, timeout or dead peer cannot yield a receipt
        // or permit reopening the channel. Finish before the caller stages.
        self.finish()?;
        Ok(Receipt {
            snapshot_sha256: verdict.snapshot_sha256,
            byte_length: verdict.byte_length,
        })
    }
}

/// Require the packaged wheel's exact on-disk policy as well as the proof's
/// compile-time pin. A nonstandard or split Python installation simply uses
/// the canonical worker. This is not an import resolver or sandbox.
pub(super) fn installed_native_policy(python: &Path) -> bool {
    let locate = || -> Option<(Vec<u8>, Vec<u8>)> {
        let lib = python.parent()?.parent()?.join("lib");
        let mut package = None;
        for (index, entry) in fs::read_dir(lib).ok()?.enumerate() {
            if index >= 32 {
                return None;
            }
            let entry = entry.ok()?;
            let name = entry.file_name();
            let Some(minor) = name.to_str()?.strip_prefix("python3.") else {
                continue;
            };
            if minor.is_empty() || !minor.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let candidate = entry.path().join("site-packages").join("ai_memory");
            if candidate.is_dir() && package.replace(candidate).is_some() {
                return None;
            }
        }
        let package = package?;
        let uid = rustix::process::geteuid().as_raw();
        let source = |name: &str| -> Option<Vec<u8>> {
            let path = package.join(name);
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(
                    rustix::fs::OFlags::NOFOLLOW.bits() as i32
                        | rustix::fs::OFlags::NONBLOCK.bits() as i32,
                )
                .open(path)
                .ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file()
                || meta.mode() & 0o022 != 0
                || (meta.uid() != 0 && meta.uid() != uid)
                || meta.len() > 256 * 1024
            {
                return None;
            }
            let mut bytes = Vec::new();
            file.take(256 * 1024 + 1).read_to_end(&mut bytes).ok()?;
            (bytes.len() <= 256 * 1024).then_some(bytes)
        };
        Some((source("privacy.py")?, source("rust_mcp_policy3_worker.py")?))
    };
    locate().is_some_and(|(privacy, worker)| {
        memory_rust_catalog::detector::outbound_negative::policy_sources_match(&privacy, &worker)
    })
}

pub(super) fn verified(python: &Path, bytes: &[u8], sha256: &str, limit: Instant) -> bool {
    if !python.is_absolute()
        || !python.is_file()
        || bytes.is_empty()
        || bytes.len() > MAX_BYTES
        || hex(bytes) != sha256
        || Instant::now() >= limit
    {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    if memory_rust_catalog::detector::outbound_negative::clear(text)
        && installed_native_policy(python)
    {
        return Instant::now() < limit;
    }

    let Ok(mut request) = serde_json::to_vec(&serde_json::json!({
        "version": 1, "policy": 3, "operation": "verify_outbound", "text": text,
    })) else {
        return false;
    };
    let request_sha = hex(&request);
    request.push(b'\n');
    let Ok(child) = Command::new(python)
        .args(["-I", "-m", "ai_memory.rust_mcp_policy3_worker"])
        .env(
            "AI_MEMORY_PRIVATE_WORKER_PARENT",
            std::process::id().to_string(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let mut child = Peer(child);
    (|| -> Option<()> {
        let mut input = child.0.stdin.take()?;
        let mut output = child.0.stdout.take()?;
        nonblock(&input).ok()?;
        nonblock(&output).ok()?;
        let mut pending = request.as_slice();
        while !pending.is_empty() {
            if Instant::now() >= limit {
                return None;
            }
            match input.write(pending) {
                Ok(0) => return None,
                Ok(n) => pending = &pending[n..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => until(limit).ok()?,
                _ => return None,
            }
        }
        drop(input);
        let mut reply = Vec::new();
        let mut chunk = [0_u8; 512];
        loop {
            if Instant::now() >= limit {
                return None;
            }
            match output.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) if reply.len() + n <= 1024 => reply.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => until(limit).ok()?,
                _ => return None,
            }
        }
        let status = loop {
            if Instant::now() >= limit {
                return None;
            }
            if let Some(status) = child.0.try_wait().ok()? {
                break status;
            }
            until(limit).ok()?;
        };
        if !status.success() {
            return None;
        }
        let one = reply.strip_suffix(b"\n")?;
        if one.contains(&b'\n') || one.contains(&b'\r') {
            return None;
        }
        let data: Reply<ResultBytes> = serde_json::from_slice(one).ok()?;
        (data.version == 1
            && data.policy == 3
            && data.operation == "verify_outbound"
            && data.sha256 == request_sha
            && data.result.snapshot_sha256 == sha256
            && data.result.byte_length == bytes.len())
        .then_some(())
    })()
    .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires exact Python paired fixture"]
    fn installed_oracle_confirms_only_the_exact_safe_snapshot() {
        let python =
            std::env::var_os("AI_MEMORY_POLICY_PYTHON").expect("paired oracle test fixture");
        let python = Path::new(&python);
        let clean = "## Synthetic archive\r\n\r\nЗөвхөн туршилтын мөр.\n".as_bytes();
        let deadline = || Instant::now() + Duration::from_secs(4);
        assert!(verified(python, clean, &hex(clean), deadline()));
        assert!(!verified(python, clean, &hex(b"changed"), deadline()));
        let denied = b"example API key: sk-abcdefghijklmnopqrstuv0123456789";
        assert!(!verified(python, denied, &hex(denied), deadline()));
        assert!(!verified(python, clean, &hex(clean), Instant::now()));
    }
    #[test]
    #[ignore = "requires exact Python paired fixture"]
    fn installed_resident_uses_one_child_and_terminal_receipt() {
        let python =
            std::env::var_os("AI_MEMORY_POLICY_PYTHON").expect("paired oracle test fixture");
        let mut resident =
            ResidentPolicy3::open(Path::new(&python), Instant::now() + Duration::from_secs(4))
                .ok()
                .unwrap();
        let pid = resident.peer.as_ref().unwrap().child.0.id();
        let secret = "Authorization: Bearer SyntheticResidentSecret987654321";
        assert!(!resident.spans(secret).ok().unwrap().is_empty());
        assert!(resident.finds_secret(secret).ok().unwrap());
        let clock = resident
            .compact_clock(Some("2026-01-01T20:34:56Z"))
            .ok()
            .unwrap()
            .unwrap();
        assert_eq!(
            (clock.month, clock.day, clock.hour, clock.minute),
            (1, 2, 4, 34)
        );
        assert_eq!(resident.peer.as_ref().unwrap().child.0.id(), pid);
        let approved = "Safe Монгол 🧭 document\n";
        let reply = resident.verify_outbound(approved).ok().unwrap();
        assert_eq!(
            (reply.snapshot_sha256, reply.byte_length),
            (hex(approved.as_bytes()), approved.len())
        );
        assert!(resident.peer.is_none());
        assert!(resident.spans("cannot reopen").is_err());
    }

    #[test]
    #[ignore = "requires exact Python paired fixture"]
    fn resident_rejects_corrupt_correlations_and_post_receipt_surplus() {
        use std::{
            os::unix::fs::{DirBuilderExt, PermissionsExt},
            sync::atomic::{AtomicU64, Ordering},
        };
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let python =
            std::env::var_os("AI_MEMORY_POLICY_PYTHON").expect("paired oracle test fixture");
        let dir = std::env::temp_dir().join(format!(
            "resident-fake-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _fixture = Fixture(dir.clone());
        for mode in [
            "wrong_hash",
            "wrong_operation",
            "malformed_span",
            "bad_count",
            "unsolicited",
        ] {
            let fake = dir.join(mode);
            let code = format!(
                r#"#!{python}
import hashlib, json, sys
mode={mode:?}
for line in sys.stdin.buffer:
    wire=line.removesuffix(b'\n')
    request=json.loads(wire)
    operation=request['operation']
    text=request['text']
    result={{'snapshot_sha256':hashlib.sha256(text.encode()).hexdigest(),'byte_length':len(text.encode())}}
    if mode=='bad_count': result['byte_length']+=1
    if mode=='malformed_span': result=[[0,1000]]
    reply={{'version':1,'policy':3,'operation': operation if mode!='wrong_operation' else 'other',
           'sha256': hashlib.sha256(wire).hexdigest() if mode!='wrong_hash' else 'x',
           'result':result}}
    print(json.dumps(reply),flush=True)
    if mode=='unsolicited': print(json.dumps(reply),flush=True)
"#,
                python = python.to_string_lossy()
            );
            fs::write(&fake, code).unwrap();
            fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
            let mut service = ResidentPolicy3::open(&fake, Instant::now() + Duration::from_secs(2))
                .ok()
                .unwrap();
            if mode == "malformed_span" {
                assert!(service.spans("input").is_err(), "{mode}");
            } else {
                assert!(service.verify_outbound("input").is_err(), "{mode}");
            }
            assert!(service.peer.is_none(), "{mode}");
            assert!(service.spans("should not retry").is_err(), "{mode}");
        }
    }
}
