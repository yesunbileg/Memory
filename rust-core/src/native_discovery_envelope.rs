//! Read-only admission for browser discovery, paired checks and capture preflight.
//!
//! A preflight result cannot authorize a write by itself. The caller still owns
//! archive admission, normalization, the write transaction and publication.

use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};

/// Keep the browser host's existing shared ingest/discovery wire limit.
pub const MAX_DISCOVERY_BODY: u32 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscoveryError {
    Unauthorized,
    BodyTooLarge,
    InvalidPayload,
    ArchiveUnavailable,
}

impl DiscoveryError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::BodyTooLarge => "body_too_large",
            Self::InvalidPayload => "invalid_payload",
            Self::ArchiveUnavailable => "archive_unavailable",
        }
    }
}

fn read_exact(input: &mut impl Read, bytes: &mut [u8]) -> Result<(), DiscoveryError> {
    input.read_exact(bytes).map_err(|error| match error.kind() {
        io::ErrorKind::UnexpectedEof => DiscoveryError::InvalidPayload,
        _ => DiscoveryError::ArchiveUnavailable,
    })
}

/// Consume exactly one little-endian 32-bit length and UTF-8 JSON frame.
/// Check origin before requesting any bytes. Keep the single-response framing
/// contract: bytes after the first frame are not read.
fn read_frame(
    allowed_origin: &str,
    origin: &str,
    input: &mut impl Read,
) -> Result<Vec<u8>, DiscoveryError> {
    if allowed_origin != origin {
        return Err(DiscoveryError::Unauthorized);
    }

    let mut size = [0; 4];
    read_exact(input, &mut size)?;
    let size = u32::from_le_bytes(size);
    if size > MAX_DISCOVERY_BODY {
        return Err(DiscoveryError::BodyTooLarge);
    }
    let mut body = vec![0; size as usize];
    read_exact(input, &mut body)?;

    Ok(body)
}

fn decode_packet(body: &[u8]) -> Result<serde_json::Value, DiscoveryError> {
    serde_json::from_slice(body).map_err(|_| DiscoveryError::InvalidPayload)
}

fn read_packet(
    allowed_origin: &str,
    origin: &str,
    input: &mut impl Read,
) -> Result<serde_json::Value, DiscoveryError> {
    decode_packet(&read_frame(allowed_origin, origin, input)?)
}

/// The discovery alias accepts only the exact one-field discovery request.
pub fn admit_discovery(
    allowed_origin: &str,
    origin: &str,
    input: &mut impl Read,
) -> Result<(), DiscoveryError> {
    let packet = read_packet(allowed_origin, origin, input)?;
    let object = packet.as_object().ok_or(DiscoveryError::InvalidPayload)?;
    if object.len() != 1 || object.get("op").and_then(serde_json::Value::as_str) != Some("discover")
    {
        return Err(DiscoveryError::InvalidPayload);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairedRead {
    ArchiveChanged,
    Check,
    UnsupportedOperation,
}

/// Validate request-side archive identity for the already-paired host. The
/// caller must check stored identity before deciding what to do with the
/// operation. This preserves Python's archive-changed precedence even for an
/// unsupported operation, without granting admission to a writer.
pub fn paired_check_requested(
    allowed_origin: &str,
    origin: &str,
    expected_archive_id: &str,
    input: &mut impl Read,
) -> Result<PairedRead, DiscoveryError> {
    let packet = read_packet(allowed_origin, origin, input)?;
    if packet
        .get("archive_instance_id")
        .and_then(serde_json::Value::as_str)
        != Some(expected_archive_id)
    {
        return Ok(PairedRead::ArchiveChanged);
    }
    if packet.get("op").and_then(serde_json::Value::as_str) == Some("check") {
        Ok(PairedRead::Check)
    } else {
        Ok(PairedRead::UnsupportedOperation)
    }
}

/// Hard limit used by the ordinary browser ingest envelope. Batches remain
/// normalized and validated by the writer before any storage transaction.
const MAX_CONVERSATIONS: usize = 100;

#[derive(Debug, Eq, PartialEq)]
pub enum CaptureRead {
    ArchiveChanged,
    InvalidCapture,
    Capture(String),
}

enum CaptureRequest {
    ArchiveChanged,
    InvalidCapture,
    Capture(serde_json::Value, String),
}

fn capture_request(
    allowed_origin: &str,
    origin: &str,
    expected_archive_id: &str,
    input: &mut impl Read,
) -> Result<CaptureRequest, DiscoveryError> {
    let body = read_frame(allowed_origin, origin, input)?;
    let packet = decode_packet(&body)?;
    if packet
        .get("archive_instance_id")
        .and_then(serde_json::Value::as_str)
        != Some(expected_archive_id)
    {
        return Ok(CaptureRequest::ArchiveChanged);
    }
    let adapter = packet.get("adapter").and_then(serde_json::Value::as_str);
    let source = packet.get("source").and_then(serde_json::Value::as_str);
    let conversations = packet
        .get("conversations")
        .and_then(serde_json::Value::as_array);
    let op = packet.get("op").and_then(serde_json::Value::as_str);
    let valid = !matches!(op, Some("check" | "discover"))
        && matches!(
            adapter,
            Some("chatgpt-web" | "dot-web" | "claude-web" | "gemini" | "gemini-web")
        )
        && source.is_some_and(|source| {
            (1..=128).contains(&source.len())
                && source
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                && ((adapter == Some("dot-web")) == (source == "dot-web"))
        })
        && conversations.is_some_and(|records| {
            records.len() <= MAX_CONVERSATIONS && records.iter().all(serde_json::Value::is_object)
        });
    Ok(if valid {
        CaptureRequest::Capture(packet, format!("{:x}", Sha256::digest(&body)))
    } else {
        CaptureRequest::InvalidCapture
    })
}

/// Parse the exact bytes of a bounded framed capture; do not return the transcript.
pub fn paired_capture_requested(
    allowed_origin: &str,
    origin: &str,
    expected_archive_id: &str,
    input: &mut impl Read,
) -> Result<CaptureRead, DiscoveryError> {
    Ok(
        match capture_request(allowed_origin, origin, expected_archive_id, input)? {
            CaptureRequest::ArchiveChanged => CaptureRead::ArchiveChanged,
            CaptureRequest::InvalidCapture => CaptureRead::InvalidCapture,
            CaptureRequest::Capture(_, digest) => CaptureRead::Capture(digest),
        },
    )
}

const ACCOUNT_NAMESPACE: &str = "browser-principal-v1:";
const DOT_NAMESPACE: &str = "dot:";

pub type AccountProjection = Vec<(usize, Option<String>)>;

#[derive(Debug, Eq, PartialEq)]
pub enum AccountPlanRead {
    ArchiveChanged,
    InvalidCapture,
    Capture {
        digest: String,
        accounts: AccountProjection,
    },
}

// JSON follows Python's bool semantics for the supported capture value types.
fn truthy(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

fn dot_room_id(value: &str) -> bool {
    let Some((prefix, suffix)) = value.split_once('~') else {
        return false;
    };
    [(prefix, 64), (suffix, 32)].into_iter().all(|(part, len)| {
        part.len() == len
            && part
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    })
}

pub(crate) fn capture_accounts(packet: &serde_json::Value) -> Option<AccountProjection> {
    use serde_json::Value;
    let adapter = packet["adapter"].as_str()?;
    let mut accounts = Vec::new();
    for raw in packet["conversations"].as_array()? {
        let metadata = raw.get("metadata");
        if metadata.is_some_and(|value| !value.is_object()) {
            return None;
        }
        let field = |name: &str| metadata.and_then(|meta| meta.get(name));
        let external_id = raw.get("externalId").and_then(Value::as_str);
        if adapter == "dot-web" {
            let room = external_id?.strip_prefix(DOT_NAMESPACE)?;
            if !dot_room_id(room)
                || field("url").and_then(Value::as_str)
                    != Some(format!("https://chatgpt.com/dots/{room}").as_str())
                || field("capturePrincipal").is_none()
            {
                return None;
            }
        } else if adapter == "chatgpt-web"
            && external_id.is_some_and(|id| id.starts_with(DOT_NAMESPACE))
        {
            return None;
        }

        let (slot, value) = [
            field("accountId"),
            field("orgId"),
            raw.get("account"),
            packet.get("account"),
            packet.get("source"),
        ]
        .into_iter()
        .enumerate()
        .find_map(|(slot, candidate)| {
            candidate
                .filter(|value| truthy(value))
                .map(|value| (slot, value))
        })?;
        let account = value
            .as_str()
            .filter(|value| value.chars().count() <= 1024)?;
        let principal = if let Some(value) = field("capturePrincipal") {
            let account_field = match adapter {
                "chatgpt-web" | "dot-web" => "accountId",
                "claude-web" => "orgId",
                _ => return None,
            };
            let values = value.as_array().filter(|items| items.len() == 2)?;
            if !values.iter().all(|item| {
                item.as_str().is_some_and(|value| {
                    (1..=256).contains(&value.len())
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                })
            }) || Some(&values[1]) != field(account_field)
                || values[1].as_str() != Some(account)
            {
                return None;
            }
            Some(format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(value).ok()?)
            ))
        } else {
            if account.starts_with(ACCOUNT_NAMESPACE) {
                return None;
            }
            None
        };
        accounts.push((slot, principal));
    }
    Some(accounts)
}

/// Select the verified account slot and optional principal digest for each
/// record. No raw account names or transcript content are returned.
pub fn paired_account_plan_requested(
    allowed_origin: &str,
    origin: &str,
    expected_archive_id: &str,
    input: &mut impl Read,
) -> Result<AccountPlanRead, DiscoveryError> {
    Ok(
        match capture_request(allowed_origin, origin, expected_archive_id, input)? {
            CaptureRequest::ArchiveChanged => AccountPlanRead::ArchiveChanged,
            CaptureRequest::InvalidCapture => AccountPlanRead::InvalidCapture,
            CaptureRequest::Capture(packet, digest) => match capture_accounts(&packet) {
                Some(accounts) => AccountPlanRead::Capture { digest, accounts },
                None => AccountPlanRead::InvalidCapture,
            },
        },
    )
}

/// One operation accepted by an explicitly enrolled browser launcher.
#[derive(Debug, Eq, PartialEq)]
pub enum IsolatedOperation {
    ReadIdentity,
    ArchiveChanged,
    InvalidPairedDiscover,
    Capture(Vec<u8>),
}

pub fn isolated_requested(
    discover: bool,
    allowed: &str,
    origin: &str,
    expected_id: &str,
    input: &mut impl Read,
) -> Result<IsolatedOperation, DiscoveryError> {
    let body = read_frame(allowed, origin, input)?;
    let packet = decode_packet(&body)?;
    let op = packet.get("op").and_then(serde_json::Value::as_str);
    if discover {
        return if packet.as_object().is_some_and(|item| item.len() == 1) && op == Some("discover") {
            Ok(IsolatedOperation::ReadIdentity)
        } else {
            Err(DiscoveryError::InvalidPayload)
        };
    }
    if packet
        .get("archive_instance_id")
        .and_then(serde_json::Value::as_str)
        != Some(expected_id)
    {
        return Ok(IsolatedOperation::ArchiveChanged);
    }
    Ok(match op {
        Some("check") => IsolatedOperation::ReadIdentity,
        Some("discover") => IsolatedOperation::InvalidPairedDiscover,
        _ => IsolatedOperation::Capture(body),
    })
}

/// Emit a single native-messaging JSON frame on the provided output.
pub fn write_discovery_response(output: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let size = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "response length overflow"))?;
    output.write_all(&size.to_le_bytes())?;
    output.write_all(body)
}

/// Encode a service request, not a browser LE frame. This does not confer
/// writer authority; the caller must authenticate the enrolled service first.
pub fn isolated_capture_wire(
    archive: &str,
    records: &[serde_json::Value],
) -> Result<Vec<u8>, DiscoveryError> {
    if archive.len() != 32
        || !archive
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || records.len() > 100
    {
        return Err(DiscoveryError::InvalidPayload);
    }
    let wire = serde_json::to_vec(
        &serde_json::json!({"version":1,"archive_instance_id":archive,"conversations":records}),
    )
    .map_err(|_| DiscoveryError::InvalidPayload)?;
    if wire.len() > MAX_DISCOVERY_BODY as usize {
        return Err(DiscoveryError::InvalidPayload);
    }
    Ok(wire)
}
#[cfg(unix)]
mod isolated_wire {
    use super::MAX_DISCOVERY_BODY;
    use std::{
        io::{self, Read, Write},
        net::Shutdown,
        os::unix::net::UnixStream,
        time::Instant,
    };
    const MAX_REPLY: u32 = 4096;
    const UNAVAILABLE: &str = "archive_unavailable";
    const UNCONFIRMED: &str = "capture_has_no_browser_ack";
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

    pub fn read_isolated_service_reply(
        peer: &UnixStream,
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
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

    pub fn write_isolated_before(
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

    /// Exchange exactly one already-authorized service packet. A lost reply
    /// after the first write attempt is unconfirmed. Never retry.
    pub fn exchange_isolated_capture(
        mut peer: UnixStream,
        wire: &[u8],
        deadline: Instant,
    ) -> Result<Vec<u8>, &'static str> {
        if wire.is_empty() || wire.len() > MAX_DISCOVERY_BODY as usize {
            return Err(UNAVAILABLE);
        }
        let size = (wire.len() as u32).to_be_bytes();
        let mut attempted = false;
        let transmitted = write_isolated_before(&mut peer, &size, deadline, &mut attempted)
            .and_then(|()| write_isolated_before(&mut peer, wire, deadline, &mut attempted));
        transmitted.map_err(|_| if attempted { UNCONFIRMED } else { UNAVAILABLE })?;
        peer.shutdown(Shutdown::Write).map_err(|_| UNCONFIRMED)?;
        read_isolated_service_reply(&peer, deadline).map_err(|_| UNCONFIRMED)
    }
}
#[cfg(unix)]
#[doc(hidden)]
pub use isolated_wire::{
    exchange_isolated_capture, read_isolated_service_reply, write_isolated_before,
};
