//! Shared prompt-worker account witness. No publication authorization.
use rusqlite::Transaction;

pub const CLEANUP_COMPLETED_EXIT: u8 = 42;
pub const PUBLICATION_COMPLETED_EXIT: u8 = 43;
pub const PUBLICATION_UNCONFIRMED_EXIT: u8 = 44;
/// The new exact source is mapped and indexed, but replacement is not complete.
pub const PUBLICATION_CLEANUP_PENDING_EXIT: u8 = 45;
pub const CLEANUP_LAUNCHER_PROTOCOL: &[u8] = b"ai-memory-native-launcher-v4\n";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Packet {
    version: u64,
    path: String,
    dev: u64,
    ino: u64,
    instance: String,
    binding: String,
}

impl Packet {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > 4096 {
            return None;
        }
        let packet: Self = serde_json::from_slice(bytes).ok()?;
        let hex = |s: &str, n| {
            s.len() == n
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        (packet.version == 1
            && packet.dev != 0
            && packet.ino != 0
            && packet.path.chars().count() <= 1024
            && !packet.path.contains('\0')
            && std::path::Path::new(&packet.path).is_absolute()
            && hex(&packet.instance, 32)
            && hex(&packet.binding, 64))
        .then_some(packet)
    }
    pub fn path(&self) -> &std::path::Path {
        std::path::Path::new(&self.path)
    }
    pub fn identity(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }
    pub fn binding_digest(&self) -> &str {
        &self.binding
    }
    pub fn matches_tx(&self, tx: &Transaction<'_>) -> bool {
        let value: rusqlite::Result<String> = tx.query_row(
            "SELECT value FROM main.settings WHERE key='archive_instance_id'",
            [],
            |r| r.get(0),
        );
        value
            .ok()
            .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
            .as_deref()
            == Some(self.instance.as_str())
            && manual_binding(tx).ok().as_deref() == Some(self.binding.as_str())
    }
}

// Raw settings are only hashed here. A caller must still own the
// cooperative archive lock before using these settings for publication.
pub fn manual_binding(tx: &Transaction<'_>) -> Result<String, &'static str> {
    use sha2::{Digest, Sha256};
    const INVALID: &str = "manual_native_sync_scope_unavailable";
    let mut statement = tx
        .prepare(
            "SELECT key,value FROM main.settings WHERE key IN
         ('notebook_id','storage_path','notebook_identity','notebook_login_profile',
          'docs_web_session','tui_auto_sync','cold_archive_plan')
          ORDER BY key",
        )
        .map_err(|_| INVALID)?;
    let rows = statement
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|_| INVALID)?;
    let mut digest = Sha256::new();
    let mut bound = false;
    for item in rows {
        let (key, raw) = item.map_err(|_| INVALID)?;
        if raw.len() > 65_536 || raw.contains('\0') {
            return Err(INVALID);
        }
        let value: serde_json::Value = serde_json::from_str(&raw).map_err(|_| INVALID)?;
        if key == "notebook_id" {
            bound = value.as_str().is_some_and(|id| !id.trim().is_empty());
        }
        if matches!(
            key.as_str(),
            "docs_web_session" | "tui_auto_sync" | "cold_archive_plan"
        ) && !(value.is_null()
            || value == false
            || value == ""
            || value.as_object().is_some_and(|map| map.is_empty()))
        {
            return Err(INVALID);
        }
        digest.update(key.as_bytes());
        digest.update([0]);
        digest.update(raw.as_bytes());
        digest.update([0]);
    }
    if !bound {
        return Err(INVALID);
    }
    Ok(format!("{:x}", digest.finalize()))
}
