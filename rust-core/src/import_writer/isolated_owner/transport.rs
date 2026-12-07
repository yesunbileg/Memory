//! Local, bounded, one-request transport. Only the accepted peer's kernel
//! UID can access the service; payloads never supply identity or a DB path.

use super::{DetachedImportError, IsolatedOwner, MAX_PACKET, Paths, valid_identity};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{SocketAddr, UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const VERSION: u32 = 1;
const MAX_RESPONSE: usize = 16 * 1024 * 1024;
const IO_LIMIT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Packet {
    version: u32,
    archive_instance_id: String,
    conversations: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Lookup {
    Identity {
        version: u32,
    },
    Check {
        version: u32,
        archive_instance_id: String,
    },
    Status {
        version: u32,
        archive_instance_id: String,
    },
    McpLocalStatus {
        version: u32,
        archive_instance_id: String,
    },
    Show {
        version: u32,
        archive_instance_id: String,
        chat_id: String,
    },
    ConversationMetadata {
        version: u32,
        archive_instance_id: String,
        chat_id: String,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Request {
    Capture(Packet),
    Lookup(Lookup),
}

impl Request {
    fn valid(&self) -> bool {
        match self {
            Self::Capture(packet) => packet.version == VERSION && packet.conversations.len() <= 100,
            Self::Lookup(Lookup::Identity { version }) => *version == VERSION,
            Self::Lookup(Lookup::Check {
                version,
                archive_instance_id,
            }) => *version == VERSION && valid_identity(archive_instance_id),
            Self::Lookup(
                Lookup::Status {
                    version,
                    archive_instance_id,
                }
                | Lookup::McpLocalStatus {
                    version,
                    archive_instance_id,
                },
            ) => *version == VERSION && valid_identity(archive_instance_id),
            Self::Lookup(
                Lookup::Show {
                    version,
                    archive_instance_id,
                    chat_id,
                }
                | Lookup::ConversationMetadata {
                    version,
                    archive_instance_id,
                    chat_id,
                },
            ) => {
                *version == VERSION
                    && valid_identity(archive_instance_id)
                    && !chat_id.is_empty()
                    && chat_id.len() <= 1024
                    && !chat_id.contains('\0')
            }
        }
    }
}

pub struct BrowserWriterListener {
    listener: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
}

impl BrowserWriterListener {
    /// Bind only a new socket in a dedicated, safely provisioned service
    /// directory (0711/0755). No stale socket is removed or replaced.
    /// Node mode 0666 permits reaching the kernel credential check, not writing
    /// the archive. Clients independently verify the service UID.
    pub fn bind(owner: &IsolatedOwner, path: &Path) -> io::Result<Self> {
        validate_location(&owner.paths.root, owner.paths.uid, path)?;
        let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "invalid socket location");
        let listener = UnixListener::bind(path)?;
        let meta = fs::symlink_metadata(path)?;
        if !meta.file_type().is_socket() || meta.uid() != owner.paths.uid {
            return Err(denied());
        }
        let binding = Self {
            listener,
            path: path.into(),
            identity: (meta.dev(), meta.ino()),
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o666))?;
        Ok(binding)
    }

    /// Accept and handle one request. A malformed request or disconnect must
    /// not take down the listener. Do not automatically retry the request:
    /// a broken response after COMMIT cannot establish whether it applied.
    pub fn serve_once(&self, owner: &mut IsolatedOwner) -> io::Result<()> {
        let (stream, _) = self.listener.accept()?;
        serve_peer(owner, stream);
        Ok(())
    }
}

pub(super) fn validate_location(archive: &Path, uid: u32, path: &Path) -> io::Result<()> {
    let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "invalid socket location");
    let dir = path.parent().ok_or_else(denied)?;
    Paths::check_ancestors(dir, uid).map_err(|_| denied())?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir()
        || meta.uid() != uid
        || !matches!(meta.mode() & 0o7777, 0o711 | 0o755)
        || dir.canonicalize()? != dir
        || dir.starts_with(archive)
        || path.file_name().is_none()
    {
        return Err(denied());
    }

    SocketAddr::from_pathname(path)?;
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
    }
}

pub(super) fn serve_peer(owner: &mut IsolatedOwner, stream: UnixStream) {
    // No frames are read for unauthorized clients.
    if owner.authenticate_peer(&stream).is_ok() {
        let _ = serve_authenticated(stream, owner);
    }
}

impl Drop for BrowserWriterListener {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && (m.dev(), m.ino()) == self.identity)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid request")
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "request deadline exceeded"))
}

fn fill(stream: &mut UnixStream, mut dest: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !dest.is_empty() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let n = match stream.read(dest) {
            Ok(0) => return Err(invalid()),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        dest = &mut dest[n..];
    }
    Ok(())
}

fn request(stream: &mut UnixStream, deadline: Instant) -> io::Result<Request> {
    let mut header = [0; 4];
    fill(stream, &mut header, deadline)?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_PACKET {
        return Err(invalid());
    }
    let mut data = vec![0; len];
    fill(stream, &mut data, deadline)?;
    stream.set_read_timeout(Some(remaining(deadline)?))?;
    // The client half-closes after the frame; extra bytes are not an
    // alternative command or something we should silently ignore.
    if stream.read(&mut [0_u8; 1])? != 0 {
        return Err(invalid());
    }
    let request: Request = serde_json::from_slice(&data).map_err(|_| invalid())?;
    if !request.valid() {
        return Err(invalid());
    }
    Ok(request)
}

#[derive(Default)]
struct BoundedReply(Vec<u8>);

impl Write for BoundedReply {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.len() > MAX_RESPONSE - self.0.len() {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        self.0.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn send(stream: &mut UnixStream, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        let written = match stream.write(bytes) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        bytes = &bytes[written..];
    }
    Ok(())
}

fn respond(stream: &mut UnixStream, response: Value) -> io::Result<()> {
    let mut bounded = BoundedReply::default();
    let payload = if serde_json::to_writer(&mut bounded, &response).is_ok() {
        bounded.0
    } else {
        serde_json::to_vec(&json!({"version":VERSION, "error":"projection_too_large"}))
            .map_err(|_| invalid())?
    };
    let deadline = Instant::now() + IO_LIMIT;
    send(stream, &(payload.len() as u32).to_be_bytes(), deadline)?;
    send(stream, &payload, deadline)
}

fn project(
    archive: &str,
    projection: &str,
    chat_id: Option<&str>,
    output: super::Result<crate::CatalogResult<Vec<u8>>>,
) -> Value {
    match output {
        Ok(Ok(bytes)) => match String::from_utf8(bytes) {
            Ok(payload) => {
                let mut reply = json!({
                    "version": VERSION, "archive_instance_id": archive,
                    "projection": projection,
                    "payload": payload,
                });
                if let Some(id) = chat_id {
                    reply["chat_id"] = json!(id);
                }
                reply
            }
            Err(_) => json!({"version":VERSION, "error":"projection_unsupported"}),
        },
        Ok(Err(code)) => json!({"version":VERSION, "error":match code {
            "archive_changed" | "chat_missing" => code,
            "show_too_large" => "projection_too_large",
            _ => "projection_unsupported",
        }}),
        Err(error) => json!({"version":VERSION, "error":error_name(error)}),
    }
}

fn error_name(error: DetachedImportError) -> &'static str {
    match error {
        DetachedImportError::OwnerRequired => "writer_fence_changed",
        DetachedImportError::CommitUnconfirmed => "commit_unconfirmed",
        DetachedImportError::Busy => "archive_busy",
        DetachedImportError::Storage => "archive_unavailable",
        DetachedImportError::UnsupportedArchive => "unsupported_archive",
        DetachedImportError::UnsupportedState => "unsupported_state",
        DetachedImportError::InvalidInput(_) => "invalid_request",
        DetachedImportError::RequiresReconciliation => "requires_reconciliation",
    }
}

pub(super) fn serve_authenticated(
    mut stream: UnixStream,
    owner: &mut IsolatedOwner,
) -> io::Result<()> {
    let response = match request(&mut stream, Instant::now() + IO_LIMIT) {
        Ok(Request::Capture(packet)) => {
            match owner.commit_browser(&packet.archive_instance_id, &packet.conversations) {
                Ok(receipt) => json!({
                    "version": VERSION,
                    "archive_instance_id": packet.archive_instance_id,
                    "receipt": {
                        "conversations": receipt.conversations,
                        "created": receipt.created,
                        "updated": receipt.updated,
                        "unchanged": receipt.unchanged,
                    },
                }),
                Err(error) => json!({"version":VERSION,"error":error_name(error)}),
            }
        }
        Ok(Request::Lookup(Lookup::Status {
            archive_instance_id,
            ..
        })) => project(
            &archive_instance_id,
            "status",
            None,
            owner.read_projection(&archive_instance_id, None),
        ),
        Ok(Request::Lookup(Lookup::McpLocalStatus {
            archive_instance_id,
            ..
        })) => project(
            &archive_instance_id,
            "mcp_local_status",
            None,
            owner.read_mcp_local_status(&archive_instance_id),
        ),
        Ok(Request::Lookup(Lookup::Show {
            archive_instance_id,
            chat_id,
            ..
        })) => project(
            &archive_instance_id,
            "show",
            Some(&chat_id),
            owner.read_projection(&archive_instance_id, Some(&chat_id)),
        ),
        Ok(Request::Lookup(Lookup::ConversationMetadata {
            archive_instance_id,
            chat_id,
            ..
        })) => project(
            &archive_instance_id,
            "conversation_metadata",
            Some(&chat_id),
            owner.read_conversation_metadata(&archive_instance_id, &chat_id),
        ),
        Ok(Request::Lookup(lookup @ (Lookup::Identity { .. } | Lookup::Check { .. }))) => {
            let expected = if let Lookup::Check {
                archive_instance_id,
                ..
            } = lookup
            {
                Some(archive_instance_id)
            } else {
                None
            };
            match owner.describe_archive() {
                Ok(identity) if expected.as_ref().is_none_or(|id| id == &identity) => {
                    json!({"version": VERSION, "status": "ok", "archive_instance_id": identity})
                }
                Ok(_) => json!({"version": VERSION, "error": "archive_changed"}),
                Err(error) => json!({"version":VERSION,"error":error_name(error)}),
            }
        }
        Err(_) => json!({"version":VERSION, "error":"invalid_request"}),
    };
    respond(&mut stream, response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_over_limit_is_a_complete_content_free_error() {
        use std::io::Read;
        let (mut server, mut client) = UnixStream::pair().unwrap();
        // A string of this exact length is already over the bound when
        // encoded as JSON. Check that no partial user bytes reached peer.
        let impossible = Value::String("x".repeat(MAX_RESPONSE));
        respond(&mut server, impossible).unwrap();
        let mut len = [0_u8; 4];
        client.read_exact(&mut len).unwrap();
        let bytes = u32::from_be_bytes(len) as usize;
        assert!(bytes < 100);
        let mut body = vec![0_u8; bytes];
        client.read_exact(&mut body).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"version":1,"error":"projection_too_large"})
        );
    }
}

#[cfg(test)]
#[path = "bound_append_guest.rs"]
mod bound_append_guest;

#[cfg(test)]
#[path = "bound_edit_guest.rs"]
mod bound_edit_guest;

#[cfg(test)]
#[path = "bound_tie_guest.rs"]
mod bound_tie_guest;

#[cfg(test)]
#[path = "bound_binding_guest.rs"]
mod bound_binding_guest;

#[cfg(test)]
#[path = "bound_pipeline_guest.rs"]
mod bound_pipeline_guest;

#[cfg(test)]
#[path = "bound_receipt_guest.rs"]
mod bound_receipt_guest;

#[cfg(test)]
#[path = "bound_host_guest.rs"]
mod bound_host_guest;

#[cfg(test)]
#[path = "bound_exact_receipt_guest.rs"]
mod bound_exact_receipt_guest;
