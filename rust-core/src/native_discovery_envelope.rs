//! Read-only admission for the browser Native Messaging discovery request.
//!
//! A successful parse authorizes only an archive-identity lookup, never ingest,
//! synchronization or registration. The caller still owns archive admission.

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

/// Consume exactly one native-endian 32-bit length and UTF-8 JSON frame.
/// Check origin before requesting any bytes. Keep the single-response framing
/// contract: bytes after the first frame are not read.
pub fn admit_discovery(
    allowed_origin: &str,
    origin: &str,
    input: &mut impl Read,
) -> Result<(), DiscoveryError> {
    if allowed_origin != origin {
        return Err(DiscoveryError::Unauthorized);
    }

    let mut size = [0; 4];
    read_exact(input, &mut size)?;
    let size = u32::from_ne_bytes(size);
    if size > MAX_DISCOVERY_BODY {
        return Err(DiscoveryError::BodyTooLarge);
    }
    let mut body = vec![0; size as usize];
    read_exact(input, &mut body)?;

    let packet: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| DiscoveryError::InvalidPayload)?;
    let object = packet.as_object().ok_or(DiscoveryError::InvalidPayload)?;
    if object.len() != 1 || object.get("op").and_then(serde_json::Value::as_str) != Some("discover")
    {
        return Err(DiscoveryError::InvalidPayload);
    }
    Ok(())
}

/// Emit a single native-messaging JSON frame on the provided output.
pub fn write_discovery_response(output: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let size = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "response length overflow"))?;
    output.write_all(&size.to_ne_bytes())?;
    output.write_all(body)
}
