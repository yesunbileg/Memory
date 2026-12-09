//! Read bounded, correlated projections from a reviewed isolated writer endpoint.

use rustix::net::{
    AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
    sockopt::socket_peercred,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::Path,
    time::{Duration, Instant},
};

const MAX_RESPONSE: usize = 16 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 1024 * 1024;
// JSON string escaping can expand each byte by up to six; allow envelope overhead.
const MAX_METADATA_RESPONSE: usize = 6 * MAX_METADATA_BYTES + 4096;

const INVALID: &str = "isolated_writer_reply_invalid";
const UNAVAILABLE: &str = "isolated_writer_unavailable";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Projection {
    version: u8,
    archive_instance_id: String,
    projection: String,
    chat_id: Option<String>,
    payload: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refusal {
    version: u8,
    error: String,
}

#[derive(Clone, Copy)]
pub enum Kind<'a> {
    Status,
    Show(&'a str),
    ConversationMetadata(&'a str),
    McpLocalStatus,
}

impl<'a> Kind<'a> {
    fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Show(_) => "show",
            Self::ConversationMetadata(_) => "conversation_metadata",
            Self::McpLocalStatus => "mcp_local_status",
        }
    }

    fn chat(self) -> Option<&'a str> {
        if let Self::Show(chat) | Self::ConversationMetadata(chat) = self {
            Some(chat)
        } else {
            None
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    id: String,
    #[serde(rename = "external_id")]
    _external_id: String,
    #[serde(rename = "platform")]
    _platform: String,
    #[serde(rename = "account")]
    _account: String,
    title: Value,
    project: Value,
    #[serde(rename = "models")]
    _models: Vec<String>,
    created_at: Value,
    updated_at: Value,
    source_url: Value,
    #[serde(rename = "revision")]
    _revision: i64,
}

fn valid_metadata(payload: &str, id: &str) -> bool {
    payload.len() <= MAX_METADATA_BYTES
        && serde_json::from_str::<Metadata>(payload).is_ok_and(|metadata| {
            metadata.id == id
                && [
                    metadata.title,
                    metadata.project,
                    metadata.created_at,
                    metadata.updated_at,
                    metadata.source_url,
                ]
                .iter()
                .all(|v| v.is_null() || v.is_string())
        })
}

// serde's typed fields reject duplicate correlation keys; a generic JSON
// object would silently keep the last id or messages field.
#[derive(Deserialize)]
struct ShowCorrelation {
    id: String,
    #[serde(rename = "messages")]
    _messages: Vec<serde::de::IgnoredAny>,
}

fn checked_projection(
    bytes: &[u8],
    instance: &str,
    kind: Kind<'_>,
) -> Result<String, &'static str> {
    let chat = kind.chat();
    match serde_json::from_slice::<Projection>(bytes) {
        Ok(value)
            if value.version == 1
                && value.archive_instance_id == instance
                && value.projection == kind.name()
                && value.chat_id.as_deref() == chat
                && value.payload.ends_with('\n') =>
        {
            if let Kind::ConversationMetadata(id) = kind {
                return if valid_metadata(&value.payload, id) {
                    Ok(value.payload)
                } else {
                    Err(INVALID)
                };
            }
            if let Kind::Show(id) = kind {
                if !value.payload.trim_start().starts_with('{') {
                    return Err(INVALID);
                }
                let shape: ShowCorrelation =
                    serde_json::from_str(&value.payload).map_err(|_| INVALID)?;
                return if shape.id == id {
                    Ok(value.payload)
                } else {
                    Err(INVALID)
                };
            }
            let shape: Value = serde_json::from_str(&value.payload).map_err(|_| INVALID)?;
            if !shape.is_object()
                || match kind {
                    Kind::Show(_) => unreachable!("validated above"),
                    Kind::Status => !shape["conversations"].is_u64(),
                    Kind::ConversationMetadata(_) => unreachable!("validated above"),
                    Kind::McpLocalStatus => {
                        !shape["conversations"].is_u64()
                            || !shape["messages"].is_u64()
                            || shape["notebook_configured"].as_bool() != Some(false)
                            || !shape["pending_jobs"].is_u64()
                            || !shape["unassigned_messages"].is_u64()
                            || shape["sources"].as_u64() != Some(0)
                            || shape.get("google_docs").is_some()
                            || shape["last_verified_remote"]["eligible_sources"].as_u64() != Some(0)
                            || !shape["last_verified_remote"]["managed_sources"]
                                .as_array()
                                .is_some_and(Vec::is_empty)
                            || !matches!(
                                shape["sync_status"].as_str(),
                                Some("pending" | "no_sources")
                            )
                    }
                }
            {
                return Err(INVALID);
            }
            Ok(value.payload)
        }
        _ => {
            let refusal: Refusal = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
            if refusal.version != 1 {
                return Err(INVALID);
            }
            Err(match refusal.error.as_str() {
                "archive_changed" => "archive_changed",
                "chat_missing" => "chat_missing",
                "projection_too_large" => "projection_too_large",
                "projection_unsupported" => "projection_unsupported",
                "archive_busy" => "archive_busy",
                _ => UNAVAILABLE,
            })
        }
    }
}

fn remaining(deadline: Instant) -> Result<Duration, &'static str> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or(UNAVAILABLE)
}

fn read_exact(
    socket: &mut UnixStream,
    mut buffer: &mut [u8],
    deadline: Instant,
) -> Result<(), &'static str> {
    while !buffer.is_empty() {
        socket
            .set_read_timeout(Some(remaining(deadline)?))
            .map_err(|_| UNAVAILABLE)?;
        let size = socket.read(buffer).map_err(|_| UNAVAILABLE)?;
        if size == 0 {
            return Err(UNAVAILABLE);
        }
        buffer = &mut buffer[size..];
    }
    Ok(())
}

pub fn request(
    endpoint: &Path,
    uid: u32,
    instance: &str,
    kind: Kind<'_>,
    budget: Duration,
) -> Result<String, &'static str> {
    let chat = kind.chat();
    let deadline = Instant::now() + budget;
    let current = rustix::process::geteuid().as_raw();
    let overflow = fs::read_to_string("/proc/sys/kernel/overflowuid")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .ok_or(UNAVAILABLE)?;
    if !endpoint.is_absolute()
        || uid == 0
        || uid == current
        || uid == overflow
        || instance.len() != 32
        || !instance
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || chat.is_some_and(|s| s.is_empty() || s.len() > 1024 || s.contains('\0'))
    {
        return Err("isolated_writer_unverified");
    }
    if !endpoint
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_socket() && meta.uid() == uid)
    {
        return Err("isolated_writer_unverified");
    }
    let address = SocketAddrUnix::new(endpoint).map_err(|_| UNAVAILABLE)?;
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(|_| UNAVAILABLE)?;
    // A saturated local backlog must not hang the user's command.
    connect(&fd, &address).map_err(|_| UNAVAILABLE)?;
    let peer = socket_peercred(&fd).map_err(|_| "isolated_writer_unverified")?;
    if peer.uid.as_raw() != uid || peer.pid.as_raw_nonzero().get() <= 0 {
        return Err("isolated_writer_unverified");
    }
    let socket = UnixStream::from(fd);
    socket.set_nonblocking(false).map_err(|_| UNAVAILABLE)?;
    exchange(socket, instance, kind, deadline)
}

// Called only after the public request has authenticated the endpoint.
#[cfg(test)]
pub(crate) fn test_exchange(
    socket: UnixStream,
    instance: &str,
    kind: Kind<'_>,
) -> Result<String, &'static str> {
    exchange(
        socket,
        instance,
        kind,
        Instant::now() + Duration::from_secs(5),
    )
}

fn exchange(
    mut socket: UnixStream,
    instance: &str,
    kind: Kind<'_>,
    deadline: Instant,
) -> Result<String, &'static str> {
    let chat = kind.chat();
    socket
        .set_write_timeout(Some(remaining(deadline)?))
        .map_err(|_| UNAVAILABLE)?;
    let mut request = json!({"version":1,"archive_instance_id":instance,"op":kind.name()});
    if let Some(id) = chat {
        request["chat_id"] = id.into();
    }
    let payload = serde_json::to_vec(&request).map_err(|_| UNAVAILABLE)?;
    let size: u32 = payload.len().try_into().map_err(|_| UNAVAILABLE)?;
    let mut packet = size.to_be_bytes().to_vec();
    packet.extend_from_slice(&payload);
    socket.write_all(&packet).map_err(|_| UNAVAILABLE)?;
    socket.shutdown(Shutdown::Write).map_err(|_| UNAVAILABLE)?;
    let mut prefix = [0; 4];
    read_exact(&mut socket, &mut prefix, deadline)?;
    let size = u32::from_be_bytes(prefix) as usize;
    let limit = if matches!(kind, Kind::ConversationMetadata(_)) {
        MAX_METADATA_RESPONSE
    } else {
        MAX_RESPONSE
    };
    if !(1..=limit).contains(&size) {
        return Err(INVALID);
    }
    let mut bytes = vec![0; size];
    read_exact(&mut socket, &mut bytes, deadline)?;
    socket
        .set_read_timeout(Some(remaining(deadline)?))
        .map_err(|_| UNAVAILABLE)?;
    if socket.read(&mut [0]).map_err(|_| UNAVAILABLE)? != 0 {
        return Err(INVALID);
    }
    checked_projection(&bytes, instance, kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_requires_a_separately_tagged_unbound_projection() {
        let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut payload = json!({
            "messages":0, "conversations":0, "notebook_configured":false,
            "pending_jobs":0, "unassigned_messages":0, "sources":0,
            "last_verified_remote":{"eligible_sources":0,"managed_sources":[]},
            "sync_status":"no_sources"
        });
        let envelope = |operation, result: &Value| {
            serde_json::to_vec(&json!({
                "version":1, "archive_instance_id":id,
                "projection":operation, "payload":format!("{result}\n")
            }))
            .unwrap()
        };
        assert!(
            checked_projection(&envelope("status", &payload), id, Kind::McpLocalStatus).is_err()
        );
        assert!(
            checked_projection(
                &envelope("mcp_local_status", &payload),
                id,
                Kind::McpLocalStatus
            )
            .is_ok()
        );
        payload["notebook_configured"] = json!(true);
        assert!(
            checked_projection(
                &envelope("mcp_local_status", &payload),
                id,
                Kind::McpLocalStatus
            )
            .is_err()
        );
    }

    #[test]
    fn verifies_correlation_before_releasing_transcript() {
        let key = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let transcript = "{\"id\":\"synthetic\",\"messages\":[]}\n";
        let envelope = json!({
            "version":1, "archive_instance_id":key, "chat_id":"synthetic",
            "projection":"show", "payload":transcript
        });
        let bytes = serde_json::to_vec(&envelope).unwrap();
        assert!(checked_projection(&bytes, key, Kind::Show("foreign")).is_err());
        assert!(checked_projection(&bytes, key, Kind::Status).is_err());
        assert_eq!(
            checked_projection(&bytes, key, Kind::Show("synthetic")).unwrap(),
            transcript
        );
    }
    #[test]
    fn show_rejects_ambiguous_identity_and_messages() {
        let instance = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for payload in [
            "{\"id\":\"foreign\",\"id\":\"chat\",\"messages\":[]}\n",
            "{\"id\":\"chat\",\"messages\":null,\"messages\":[]}\n",
            "[\"chat\",[]]\n",
        ] {
            let bytes = serde_json::to_vec(&json!({
                "version":1, "archive_instance_id":instance, "projection":"show",
                "chat_id":"chat", "payload":payload
            }))
            .unwrap();
            assert_eq!(
                checked_projection(&bytes, instance, Kind::Show("chat")),
                Err(INVALID)
            );
        }
    }
    #[test]
    fn metadata_reply_requires_exact_shape_and_correlation() {
        let instance = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let kind = Kind::ConversationMetadata("chat");
        let body = json!({"id":"chat","external_id":"native","platform":"chatgpt","account":"synthetic","title":"Монгол","project":null,"models":["model"],"created_at":null,"updated_at":null,"source_url":null,"revision":1});
        let envelope = |payload: &str| json!({"version":1,"archive_instance_id":instance,"projection":"conversation_metadata","chat_id":"chat","payload":payload});
        let payload = format!("{body}\n");
        let good = envelope(&payload);
        let check = |v: &Value| checked_projection(&serde_json::to_vec(v).unwrap(), instance, kind);
        assert_eq!(check(&good), Ok(payload.clone()));
        for (key, value) in [
            (
                "archive_instance_id",
                json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            ),
            ("chat_id", json!("foreign")),
            ("projection", json!("show")),
            ("version", json!(2)),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert_eq!(check(&bad), Err(INVALID));
        }
        for key in ["id", "title", "project", "models", "revision"] {
            let mut bad = body.clone();
            bad.as_object_mut().unwrap().remove(key);
            assert_eq!(check(&envelope(&format!("{bad}\n"))), Err(INVALID));
        }
        for (key, value) in [
            ("id", json!("foreign")),
            ("messages", json!([])),
            ("snapshot_conflicts", json!([])),
            ("models", json!([7])),
            ("title", json!(7)),
            ("revision", json!("1")),
        ] {
            let mut bad = body.clone();
            bad[key] = value;
            assert_eq!(check(&envelope(&format!("{bad}\n"))), Err(INVALID));
        }
        let duplicate =
            payload.replacen("\"id\":\"chat\"", "\"id\":\"foreign\",\"id\":\"chat\"", 1);
        assert_eq!(check(&envelope(&duplicate)), Err(INVALID));
        let mut huge = body.clone();
        huge["title"] = json!("x".repeat(MAX_METADATA_BYTES));
        assert_eq!(check(&envelope(&format!("{huge}\n"))), Err(INVALID));
        assert_eq!(check(&envelope(payload.trim_end())), Err(INVALID));
        assert_eq!(
            check(&json!({"version":1,"error":"chat_missing"})),
            Err("chat_missing")
        );
        assert_eq!(
            check(&json!({"version":1,"error":"unsupported_state"})),
            Err(UNAVAILABLE)
        );
    }

    #[test]
    fn metadata_framed_exchange_replays_and_rejects_trailing_or_oversized_frames() {
        let instance = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let payload = format!(
            "{}\n",
            json!({"id":"chat","external_id":"native","platform":"chatgpt","account":"synthetic","title":null,"project":null,"models":[],"created_at":null,"updated_at":null,"source_url":null,"revision":1})
        );
        let body=serde_json::to_vec(&json!({"version":1,"archive_instance_id":instance,"projection":"conversation_metadata","chat_id":"chat","payload":payload})).unwrap();
        for mode in ["valid", "valid", "trailing", "oversize", "truncated"] {
            let (client, mut peer) = UnixStream::pair().unwrap();
            let response = body.clone();
            let worker = std::thread::spawn(move || {
                let mut bytes = Vec::new();
                peer.read_to_end(&mut bytes).unwrap();
                let n = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
                assert_eq!(bytes.len(), n + 4);
                assert_eq!(
                    serde_json::from_slice::<Value>(&bytes[4..]).unwrap(),
                    json!({"version":1,"archive_instance_id":instance,"op":"conversation_metadata","chat_id":"chat"})
                );
                let size = if mode == "oversize" {
                    MAX_METADATA_RESPONSE + 1
                } else {
                    response.len()
                };
                peer.write_all(&(size as u32).to_be_bytes()).unwrap();
                if mode != "oversize" {
                    let n = if mode == "truncated" {
                        response.len() - 1
                    } else {
                        response.len()
                    };
                    peer.write_all(&response[..n]).unwrap();
                    if mode == "trailing" {
                        peer.write_all(b"x").unwrap();
                    }
                }
            });
            let actual = exchange(
                client,
                instance,
                Kind::ConversationMetadata("chat"),
                Instant::now() + Duration::from_secs(2),
            );
            worker.join().unwrap();
            match mode {
                "valid" => assert_eq!(actual, Ok(payload.clone())),
                "truncated" => assert_eq!(actual, Err(UNAVAILABLE)),
                _ => assert_eq!(actual, Err(INVALID)),
            }
        }
    }
}
