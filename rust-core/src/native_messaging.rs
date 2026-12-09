//! Browser Native Messaging protocol & host manifest module (Phase 4).
//!
//! Replaces `src/ai_memory/native.py` framing, origin verification, host
//! manifest generation, and request routing without Python fallback.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Application inbound limit, matching ai_memory.ingest.MAX_BODY_BYTES.
pub const MAX_NATIVE_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Chrome/Chromium host-to-browser response limit.
pub const MAX_NATIVE_RESPONSE_BYTES: usize = 1024 * 1024;
pub const NATIVE_HOST_NAME: &str = "com.ai_memory.native";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeMessagingError {
    Io(String),
    OversizeMessage(usize),
    InvalidUtf8,
    InvalidJson(String),
    DeniedOrigin(String),
    InvalidRequest(&'static str),
}

impl std::fmt::Display for NativeMessagingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "native messaging I/O error: {msg}"),
            Self::OversizeMessage(len) => {
                write!(f, "native message has an invalid length: {len} bytes")
            }
            Self::InvalidUtf8 => write!(f, "native message is not valid UTF-8"),
            Self::InvalidJson(msg) => write!(f, "invalid native JSON payload: {msg}"),
            Self::DeniedOrigin(origin) => write!(f, "untrusted extension origin: {origin}"),
            Self::InvalidRequest(msg) => write!(f, "invalid native request: {msg}"),
        }
    }
}

impl std::error::Error for NativeMessagingError {}

/// Chromium/Chrome Native Messaging host manifest (`com.ai_memory.native.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeHostManifest {
    pub name: String,
    pub description: String,
    pub path: String,
    #[serde(rename = "type")]
    pub host_type: String,
    pub allowed_origins: Vec<String>,
}

impl NativeHostManifest {
    pub fn chromium(
        launcher_path: &str,
        extension_ids: &[&str],
    ) -> Result<Self, NativeMessagingError> {
        if launcher_path.is_empty() {
            return Err(NativeMessagingError::InvalidRequest("empty launcher path"));
        }
        let mut allowed_origins = Vec::with_capacity(extension_ids.len());
        for ext_id in extension_ids {
            if !is_valid_extension_id(ext_id) {
                return Err(NativeMessagingError::InvalidRequest("invalid extension id"));
            }
            allowed_origins.push(format!("chrome-extension://{ext_id}/"));
        }
        if allowed_origins.is_empty() {
            return Err(NativeMessagingError::InvalidRequest(
                "at least one extension id required",
            ));
        }
        Ok(Self {
            name: NATIVE_HOST_NAME.to_string(),
            description: "AI Memory Native Messaging Host".to_string(),
            path: launcher_path.to_string(),
            host_type: "stdio".to_string(),
            allowed_origins,
        })
    }
}

/// Validates a 32-character lowercase Chromium extension ID (`a`..=`p`).
pub fn is_valid_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// Validates that an incoming browser origin matches an allowlisted `chrome-extension://<id>/`.
pub fn validate_origin(
    origin: &str,
    allowed_extension_ids: &[&str],
) -> Result<(), NativeMessagingError> {
    let Some(rest) = origin.strip_prefix("chrome-extension://") else {
        return Err(NativeMessagingError::DeniedOrigin(origin.to_string()));
    };
    let Some(ext_id) = rest.strip_suffix('/') else {
        return Err(NativeMessagingError::DeniedOrigin(origin.to_string()));
    };
    if !is_valid_extension_id(ext_id) || !allowed_extension_ids.contains(&ext_id) {
        return Err(NativeMessagingError::DeniedOrigin(origin.to_string()));
    }
    Ok(())
}

/// Read a single 4-byte little-endian length-prefixed Native Messaging JSON frame.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<Value>, NativeMessagingError> {
    let mut len_buf = [0u8; 4];
    // Only EOF before the first byte is a clean end of stream.
    loop {
        match reader.read(&mut len_buf[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(NativeMessagingError::Io(err.to_string())),
        }
    }
    reader
        .read_exact(&mut len_buf[1..])
        .map_err(|err| NativeMessagingError::Io(err.to_string()))?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_NATIVE_MESSAGE_BYTES {
        return Err(NativeMessagingError::OversizeMessage(len));
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .map_err(|e| NativeMessagingError::Io(e.to_string()))?;
    let text = std::str::from_utf8(&payload).map_err(|_| NativeMessagingError::InvalidUtf8)?;
    let value: Value =
        serde_json::from_str(text).map_err(|e| NativeMessagingError::InvalidJson(e.to_string()))?;
    Ok(Some(value))
}

/// Write a single 4-byte little-endian length-prefixed Native Messaging JSON frame.
pub fn write_frame<W: Write>(writer: &mut W, payload: &Value) -> Result<(), NativeMessagingError> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|e| NativeMessagingError::InvalidJson(e.to_string()))?;
    if bytes.len() > MAX_NATIVE_RESPONSE_BYTES {
        return Err(NativeMessagingError::OversizeMessage(bytes.len()));
    }
    let len_u32 = u32::try_from(bytes.len())
        .map_err(|_| NativeMessagingError::OversizeMessage(bytes.len()))?;
    writer
        .write_all(&len_u32.to_le_bytes())
        .map_err(|e| NativeMessagingError::Io(e.to_string()))?;
    writer
        .write_all(&bytes)
        .map_err(|e| NativeMessagingError::Io(e.to_string()))?;
    writer
        .flush()
        .map_err(|e| NativeMessagingError::Io(e.to_string()))?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum NativeRequest {
    Discover,
    Check {
        archive_id: Option<String>,
    },
    Capture {
        provider: String,
        conversation_id: String,
        payload: Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl NativeResponse {
    pub fn success(data: Value) -> Self {
        Self {
            ok: true,
            error: None,
            data: Some(data),
        }
    }

    pub fn failure(err: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(err.into()),
            data: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip_native_framing() {
        let input = serde_json::json!({"op": "discover", "version": 1});
        let mut buf = Vec::new();
        write_frame(&mut buf, &input).expect("write frame");
        let mut cursor = Cursor::new(buf);
        let decoded = read_frame(&mut cursor).expect("read frame").expect("some");
        assert_eq!(decoded, input);
        assert!(read_frame(&mut cursor).expect("eof").is_none());
    }

    #[test]
    fn rejects_oversize_frame_header() {
        let too_big = (MAX_NATIVE_MESSAGE_BYTES as u32 + 1).to_le_bytes();
        let mut cursor = Cursor::new(too_big);
        let err = read_frame(&mut cursor).unwrap_err();
        assert!(matches!(err, NativeMessagingError::OversizeMessage(_)));
    }

    #[test]
    fn validates_chromium_extension_origin() {
        let valid_id = "abcdefghijklmnopabcdefghijklmnop";
        assert!(is_valid_extension_id(valid_id));
        assert!(validate_origin(&format!("chrome-extension://{valid_id}/"), &[valid_id]).is_ok());
        assert!(validate_origin("https://evil.example/", &[valid_id]).is_err());
        assert!(
            validate_origin(
                "chrome-extension://ponmlkjihgfedcbaponmlkjihgfedcba/",
                &[valid_id]
            )
            .is_err()
        );
    }

    #[test]
    fn builds_manifest() {
        let valid_id = "abcdefghijklmnopabcdefghijklmnop";
        let manifest = NativeHostManifest::chromium("/usr/local/bin/ai-memory", &[valid_id])
            .expect("manifest");
        assert_eq!(manifest.name, NATIVE_HOST_NAME);
        assert_eq!(manifest.host_type, "stdio");
        assert_eq!(
            manifest.allowed_origins,
            vec![format!("chrome-extension://{valid_id}/")]
        );
    }
}
