//! Explicitly enrolled, one-frame browser host. Reads never re-enter Python.

use memory_rust_catalog::{
    browser_capture_normalize::{
        normalize_basic_capture, normalize_direct_chatgpt_capture, normalize_direct_claude_capture,
        normalize_direct_dot_capture,
    },
    native_discovery_envelope::{IsolatedOperation, MAX_DISCOVERY_BODY, isolated_requested},
};
use rustix::{
    fs::{MemfdFlags, Mode, OFlags, memfd_create, open},
    net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
        sockopt::socket_peercred,
    },
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read as _, Seek as _, Write as _},
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt as _, MetadataExt as _},
        net::UnixStream,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const MAX_BINARY: u64 = 32 * 1024 * 1024;
const MAX_CONFIG: u64 = 4096;
const MAX_REPLY: u32 = 4096;
const UNAVAILABLE: &str = "archive_unavailable";
const CHANGED: &str = "archive_changed";
const UNAUTHORIZED: &str = "unauthorized";
const INVALID: &str = "invalid_payload";
// Internal handoff to the process boundary, not a browser JSON error.
pub(super) const UNCONFIRMED: &str = "capture_has_no_browser_ack";
pub(super) const NO_ACK_EXIT: i32 = 75;
type Failure<T> = Result<T, &'static str>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    version: u32,
    archive_instance_id: String,
    allowed_origin: String,
    socket: PathBuf,
    service_uid: u32,
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn canonical(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| !matches!(c, Component::ParentDir))
}

fn secure_dirs(path: &Path, uid: u32, allow_sticky: bool) -> Failure<()> {
    if !canonical(path) || uid == 0 {
        return Err(UNAVAILABLE);
    }
    for ancestor in path.ancestors() {
        let meta = fs::symlink_metadata(ancestor).map_err(|_| UNAVAILABLE)?;
        if !meta.is_dir()
            || !matches!(meta.uid(), 0) && meta.uid() != uid
            || meta.mode() & 0o022 != 0 && !(allow_sticky && meta.mode() & 0o1000 != 0)
        {
            return Err(UNAVAILABLE);
        }
    }
    Ok(())
}

fn config(path: &Path, digest: &str, archive_id: &str, origin: &str) -> Failure<Binding> {
    let uid = geteuid().as_raw();
    let parent = path.parent().ok_or(UNAVAILABLE)?;
    secure_dirs(parent, uid, true)?;
    let owner = fs::symlink_metadata(parent).map_err(|_| UNAVAILABLE)?;
    if owner.uid() != uid || owner.mode() & 0o7777 != 0o700 {
        return Err(UNAVAILABLE);
    }
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| UNAVAILABLE)?;
    let file = File::from(fd);
    let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o600
        || meta.len() == 0
        || meta.len() > MAX_CONFIG
    {
        return Err(UNAVAILABLE);
    }
    let mut data = Vec::new();
    file.take(MAX_CONFIG + 1)
        .read_to_end(&mut data)
        .map_err(|_| UNAVAILABLE)?;
    if data.len() as u64 > MAX_CONFIG || format!("{:x}", Sha256::digest(&data)) != digest {
        return Err(UNAVAILABLE);
    }
    let binding: Binding = serde_json::from_slice(&data).map_err(|_| UNAVAILABLE)?;
    if binding.version != 1
        || binding.archive_instance_id != archive_id
        || binding.allowed_origin != origin
    {
        return Err(UNAVAILABLE);
    }
    Ok(binding)
}

pub(super) fn verify_executable_hash(expected: &str) -> Failure<()> {
    let file = File::open("/proc/self/exe").map_err(|_| UNAVAILABLE)?;
    let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
    if !meta.is_file()
        || !matches!(meta.uid(), 0) && meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o6022 != 0
        || !(4..=MAX_BINARY).contains(&meta.len())
    {
        return Err(UNAVAILABLE);
    }
    let mut digest = Sha256::new();
    let mut limited = file.take(MAX_BINARY + 1);
    let mut read = 0u64;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let count = limited.read(&mut buffer).map_err(|_| UNAVAILABLE)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        read += count as u64;
    }
    if read != meta.len() || format!("{:x}", digest.finalize()) != expected {
        return Err(UNAVAILABLE);
    }
    Ok(())
}

fn open_service(binding: &Binding) -> Failure<UnixStream> {
    let uid = binding.service_uid;
    let parent = binding.socket.parent().ok_or(UNAVAILABLE)?;
    secure_dirs(parent, uid, false)?;
    let parent_meta = fs::symlink_metadata(parent).map_err(|_| UNAVAILABLE)?;
    let meta = fs::symlink_metadata(&binding.socket).map_err(|_| UNAVAILABLE)?;
    let overflow: u32 = fs::read_to_string("/proc/sys/kernel/overflowuid")
        .map_err(|_| UNAVAILABLE)?
        .trim()
        .parse()
        .map_err(|_| UNAVAILABLE)?;
    if uid == geteuid().as_raw()
        || uid == overflow
        || parent_meta.uid() != uid
        || !matches!(parent_meta.mode() & 0o7777, 0o711 | 0o755)
        || !meta.file_type().is_socket()
        || meta.uid() != uid
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o666
    {
        return Err(UNAVAILABLE);
    }
    let address = SocketAddrUnix::new(&binding.socket).map_err(|_| UNAVAILABLE)?;
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(|_| UNAVAILABLE)?;
    connect(&fd, &address).map_err(|_| UNAVAILABLE)?;
    let peer = socket_peercred(&fd).map_err(|_| UNAVAILABLE)?;
    if peer.pid.as_raw_nonzero().get() <= 0 || peer.uid.as_raw() != uid {
        return Err(UNAVAILABLE);
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false).map_err(|_| UNAVAILABLE)?;
    Ok(stream)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IdentityReply {
    Identity(Identity),
    Error(ServiceError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    version: u32,
    status: String,
    archive_instance_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceError {
    version: u32,
    error: String,
}

fn reply(body: &[u8], expected: &str) -> Failure<()> {
    let value: IdentityReply = serde_json::from_slice(body).map_err(|_| UNAVAILABLE)?;
    match value {
        IdentityReply::Identity(identity)
            if identity.version == 1
                && identity.status == "ok"
                && identity.archive_instance_id == expected =>
        {
            Ok(())
        }
        IdentityReply::Error(error) if error.version == 1 && error.error == CHANGED => Err(CHANGED),
        _ => Err(UNAVAILABLE),
    }
}

struct DeadlineReader<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl io::Read for DeadlineReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(output)
    }
}

fn identity(binding: &Binding) -> Failure<()> {
    let mut peer = open_service(binding)?;
    let limit = Duration::from_secs(10);
    let deadline = Instant::now() + limit;
    peer.set_write_timeout(Some(limit))
        .map_err(|_| UNAVAILABLE)?;
    let body = format!(
        r#"{{"version":1,"op":"check","archive_instance_id":"{}"}}"#,
        binding.archive_instance_id
    );
    let mut wire = (body.len() as u32).to_be_bytes().to_vec();
    wire.extend_from_slice(body.as_bytes());
    peer.write_all(&wire).map_err(|_| UNAVAILABLE)?;
    peer.shutdown(Shutdown::Write).map_err(|_| UNAVAILABLE)?;
    reply(
        &read_reply(&peer, deadline).map_err(|_| UNAVAILABLE)?,
        &binding.archive_instance_id,
    )
}

fn read_reply(peer: &UnixStream, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut reader = DeadlineReader {
        stream: peer,
        deadline,
    };
    let mut size = [0u8; 4];
    reader.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size);
    if size == 0 || size > MAX_REPLY {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; size as usize];
    reader.read_exact(&mut body)?;
    if reader.read(&mut [0u8])? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(body)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CaptureReply {
    Commit(Commit),
    Error(ServiceError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Commit {
    version: u32,
    archive_instance_id: String,
    receipt: CommitReceipt,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CommitReceipt {
    conversations: u32,
    created: u32,
    updated: u32,
    unchanged: u32,
}

fn capture_reply(body: &[u8], expected_id: &str, expected_rows: usize) -> Failure<String> {
    match serde_json::from_slice::<CaptureReply>(body).map_err(|_| UNCONFIRMED)? {
        CaptureReply::Commit(commit)
            if commit.version == 1
                && commit.archive_instance_id == expected_id
                && commit.receipt.conversations as usize == expected_rows
                && commit.receipt.conversations <= 100
                && commit
                    .receipt
                    .created
                    .checked_add(commit.receipt.updated)
                    .and_then(|value| value.checked_add(commit.receipt.unchanged))
                    == Some(commit.receipt.conversations) =>
        {
            serde_json::to_string(&commit.receipt).map_err(|_| UNCONFIRMED)
        }
        CaptureReply::Error(error) if error.version == 1 => match error.error.as_str() {
            "archive_changed" => Err(CHANGED),
            "requires_reconciliation" => Err("requires_reconciliation"),
            "archive_busy"
            | "archive_unavailable"
            | "writer_fence_changed"
            | "invalid_request"
            | "unsupported_archive"
            | "unsupported_state" => Err(UNAVAILABLE),
            _ => Err(UNCONFIRMED),
        },
        _ => Err(UNCONFIRMED),
    }
}

fn direct_capture_write(binding: &Binding, records: Vec<serde_json::Value>) -> Failure<String> {
    let count = records.len();
    let request = serde_json::json!({
        "version":1, "archive_instance_id":binding.archive_instance_id, "conversations":records,
    });
    let wire = serde_json::to_vec(&request).map_err(|_| INVALID)?;
    if wire.len() > MAX_DISCOVERY_BODY as usize {
        return Err(INVALID);
    }
    identity(binding)?;
    send_capture(
        binding,
        &wire,
        count,
        Instant::now() + Duration::from_secs(10),
    )
}

fn send_capture(
    binding: &Binding,
    wire: &[u8],
    count: usize,
    deadline: Instant,
) -> Failure<String> {
    // The service repeats binding/path/normalization checks in its transaction.
    let mut peer = open_service(binding)?;
    let size = (wire.len() as u32).to_be_bytes();
    // From first write attempt, even transport failure is not evidence that
    // no commit occurred. This branch never executes a compatibility child.
    let mut attempted = false;
    let transmitted = write_before(&mut peer, &size, deadline, &mut attempted)
        .and_then(|()| write_before(&mut peer, wire, deadline, &mut attempted));
    transmitted.map_err(|_| if attempted { UNCONFIRMED } else { UNAVAILABLE })?;
    peer.shutdown(Shutdown::Write).map_err(|_| UNCONFIRMED)?;
    let reply = read_reply(&peer, deadline).map_err(|_| UNCONFIRMED)?;
    capture_reply(&reply, &binding.archive_instance_id, count)
}

fn write_before(
    peer: &mut UnixStream,
    mut bytes: &[u8],
    deadline: Instant,
    attempted: &mut bool,
) -> io::Result<()> {
    while !bytes.is_empty() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        peer.set_write_timeout(Some(remaining))?;
        *attempted = true;
        match peer.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CanonicalRequest<'a> {
    version: u32,
    archive_instance_id: &'a str,
    conversations: Vec<serde::de::IgnoredAny>,
}

fn compatibility_capture(python: &Path, binding: &Binding, body: &[u8]) -> Failure<String> {
    // Keep normalizer and writer within one browser ACK window. A late
    // normalizer cannot trigger a write after the browser has given up.
    let request_deadline = Instant::now() + Duration::from_secs(18);
    identity(binding)?;
    if !canonical(python) {
        return Err(UNAVAILABLE);
    }
    let normalized = serde_json::from_slice(body)
        .ok()
        .and_then(|packet| normalize_basic_capture(&packet))
        .and_then(|records| serde_json::to_vec(&records).ok())
        .filter(|bytes| bytes.len() <= MAX_DISCOVERY_BODY as usize);
    let fd = memfd_create("memory-browser-in", MemfdFlags::CLOEXEC).map_err(|_| UNAVAILABLE)?;
    let mut file = File::from(fd);
    let mut frame = |bytes: &[u8]| {
        file.write_all(&(bytes.len() as u32).to_ne_bytes())
            .map_err(|_| UNAVAILABLE)?;
        file.write_all(bytes).map_err(|_| UNAVAILABLE)
    };
    frame(body)?;
    if let Some(records) = normalized.as_deref() {
        frame(records)?;
    }
    file.rewind().map_err(|_| UNAVAILABLE)?;
    let mode = if normalized.is_some() {
        "compare"
    } else {
        "raw"
    };
    // The child receives only original browser bytes and an optional Rust
    // plan, never the socket endpoint, enrollment path, or write authority.
    let mut child = Command::new(python)
        .args(["-m", "ai_memory.native", "--isolated-normalize-only", mode])
        .stdin(Stdio::from(file))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| UNAVAILABLE)?;
    let stdout = child.stdout.take().expect("requested child stdout");
    let (sender, receiver) = mpsc::sync_channel(1);
    let deadline = request_deadline.min(Instant::now() + Duration::from_secs(10));
    let worker = thread::Builder::new().spawn(move || {
        let mut frame = Vec::new();
        let read = stdout
            .take(u64::from(MAX_DISCOVERY_BODY) + 5)
            .read_to_end(&mut frame);
        let _ = sender.send(read.map(|_| frame));
    });
    let received = worker.ok().and_then(|_| {
        receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    });
    let complete = received.is_some()
        && loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                _ if Instant::now() >= deadline => break false,
                Ok(None) => thread::sleep(Duration::from_millis(2)),
                Err(_) => break false,
            }
        };
    if !complete {
        let _ = child.kill();
        let _ = child.wait();
        return Err(UNAVAILABLE);
    }
    let frame = received.ok_or(UNAVAILABLE)?.map_err(|_| UNAVAILABLE)?;
    let (prefix, wire) = frame.split_at_checked(4).ok_or(UNAVAILABLE)?;
    let size = u32::from_ne_bytes(prefix.try_into().map_err(|_| UNAVAILABLE)?);
    if size == 0 || size > MAX_DISCOVERY_BODY || size as usize != wire.len() {
        return Err(UNAVAILABLE);
    }
    if wire == br#"{"error":"invalid_payload"}"# {
        return Err(INVALID);
    }
    let canonical: CanonicalRequest<'_> = serde_json::from_slice(wire).map_err(|_| UNAVAILABLE)?;
    if canonical.version != 1
        || canonical.archive_instance_id != binding.archive_instance_id
        || canonical.conversations.len() > 100
    {
        return Err(UNAVAILABLE);
    }
    send_capture(
        binding,
        wire,
        canonical.conversations.len(),
        request_deadline.min(Instant::now() + Duration::from_secs(10)),
    )
}

pub fn run(args: &[OsString], input: &mut impl io::Read) -> Failure<String> {
    let [
        mode,
        path,
        config_hash,
        binary_hash,
        python,
        archive,
        allowed,
        origin,
    ] = args
    else {
        return Err(UNAUTHORIZED);
    };
    let (
        Some(mode),
        Some(config_hash),
        Some(binary_hash),
        Some(archive),
        Some(allowed),
        Some(origin),
    ) = (
        mode.to_str(),
        config_hash.to_str(),
        binary_hash.to_str(),
        archive.to_str(),
        allowed.to_str(),
        origin.to_str(),
    )
    else {
        return Err(UNAUTHORIZED);
    };
    let canonical_origin = allowed
        .strip_prefix("chrome-extension://")
        .and_then(|s| s.strip_suffix('/'))
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| (b'a'..=b'p').contains(&b)));
    if !matches!(mode, "discover" | "paired")
        || !canonical_origin
        || allowed != origin
        || !hex(archive, 32)
        || !hex(config_hash, 64)
        || !hex(binary_hash, 64)
    {
        return Err(UNAUTHORIZED);
    }
    verify_executable_hash(binary_hash)?;
    let operation = isolated_requested(mode == "discover", allowed, origin, archive, input)
        .map_err(|error| error.code())?;
    if operation == IsolatedOperation::ArchiveChanged {
        return Err(CHANGED);
    }
    let path = Path::new(path);
    let binding = config(path, config_hash, archive, allowed)?;
    match operation {
        IsolatedOperation::ArchiveChanged => Err(CHANGED),
        IsolatedOperation::Capture(body) => {
            if let Some(records) = normalize_direct_dot_capture(&body)
                .or_else(|| normalize_direct_chatgpt_capture(&body))
                .or_else(|| normalize_direct_claude_capture(&body))
            {
                return direct_capture_write(&binding, records);
            }
            compatibility_capture(Path::new(python), &binding, &body)
        }
        IsolatedOperation::ReadIdentity | IsolatedOperation::InvalidPairedDiscover => {
            identity(&binding)?;
            if operation == IsolatedOperation::InvalidPairedDiscover {
                Err(INVALID)
            } else {
                Ok(super::success(archive))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_receipt_is_strict_and_only_known_errors_leave_the_host() {
        let id = "a".repeat(32);
        assert_eq!(
            reply(
                format!(r#"{{"version":1,"status":"ok","archive_instance_id":"{id}"}}"#).as_bytes(),
                &id
            ),
            Ok(())
        );
        assert_eq!(
            reply(br#"{"version":1,"error":"archive_changed"}"#, &id),
            Err(CHANGED)
        );
        for bad in [
            br#"{"version":1,"version":1,"error":"archive_changed"}"#.as_slice(),
            br#"{"version":1,"error":"archive_changed","private":"hidden"}"#,
            br#"{"version":1,"error":"private reason"}"#,
            br#"{"version":true,"error":"archive_changed"}"#,
        ] {
            assert_eq!(reply(bad, &id), Err(UNAVAILABLE));
        }
    }
    #[test]
    fn direct_capture_receipt_never_exposes_unverified_or_inconsistent_status() {
        let id = "a".repeat(32);
        let good = format!(
            r#"{{"version":1,"archive_instance_id":"{id}","receipt":{{"conversations":1,"created":0,"updated":0,"unchanged":1}}}}"#
        );
        assert_eq!(
            capture_reply(good.as_bytes(), &id, 1),
            Ok(r#"{"conversations":1,"created":0,"updated":0,"unchanged":1}"#.into()),
        );
        assert_eq!(
            capture_reply(good.as_bytes(), &"b".repeat(32), 1),
            Err(UNCONFIRMED)
        );
        assert_eq!(capture_reply(good.as_bytes(), &id, 2), Err(UNCONFIRMED));
        for bad in [
            good.replace(r#""updated":0"#, r#""updated":1"#),
            good.replace(r#""unchanged":1"#, r#""unchanged":true"#),
            good.replace(r#""created":0"#, r#""created":0,"created":0"#),
            good.replace(r#""created":0"#, r#""created":4294967295"#),
            format!("{good} extra"),
        ] {
            assert_eq!(capture_reply(bad.as_bytes(), &id, 1), Err(UNCONFIRMED));
        }
        assert_eq!(
            capture_reply(
                br#"{"version":1,"error":"requires_reconciliation"}"#,
                &id,
                1
            ),
            Err("requires_reconciliation")
        );
        assert_eq!(
            capture_reply(
                br#"{"version":1,"error":"a private upstream error"}"#,
                &id,
                1
            ),
            Err(UNCONFIRMED)
        );
        assert_eq!(
            capture_reply(br#"{"version":1,"error":"commit_unconfirmed"}"#, &id, 1),
            Err(UNCONFIRMED),
        );
    }
    #[test]
    fn exhausted_budget_before_socket_write_does_not_claim_an_ambiguous_attempt() {
        let (mut sender, _peer) = UnixStream::pair().unwrap();
        let mut attempted = false;
        let deadline = Instant::now() - Duration::from_millis(1);
        assert!(write_before(&mut sender, b"synthetic", deadline, &mut attempted).is_err());
        assert!(!attempted);
    }
}
