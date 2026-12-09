//! Native qualification of historical Policy 3. Current Policy 4 bypasses this module.
use memory_rust_catalog::{
    local_archive_build::compact_clock::PinnedCompactClock,
    local_sync_prequeue::{Policy3, Receipt},
    privacy,
    render::{CompactClock, OracleFailure},
};
use sha2::{Digest, Sha256};
use std::{fs, ops::Range, os::unix::fs::MetadataExt, path::Path, time::Instant};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_SPANS: usize = 100_000;
const MAX_TIMESTAMP: usize = 4096;
const MAX_CALLS: usize = 65_536;
const MAX_SESSION: usize = 64 * 1024 * 1024;

fn hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Historical fixture type retained so archived ignored wire tests compile.
/// Native qualification never creates a child.
#[cfg(test)]
struct Peer(std::process::Child);
#[cfg(test)]
struct Resident {
    child: Peer,
}

pub(super) struct ResidentPolicy3 {
    #[cfg(test)]
    peer: Option<Resident>,
    deadline: Instant,
    calls: usize,
    total: usize,
    closed: bool,
    clock: Option<PinnedCompactClock>,
}

impl ResidentPolicy3 {
    pub(super) fn open(legacy_path: &Path, deadline: Instant) -> Result<Self, OracleFailure> {
        if !legacy_path.is_absolute() || Instant::now() >= deadline {
            return Err(OracleFailure);
        }
        let metadata = fs::metadata(legacy_path).map_err(|_| OracleFailure)?;
        let uid = rustix::process::geteuid().as_raw();
        if !metadata.is_file()
            || (metadata.uid() != 0 && metadata.uid() != uid)
            || metadata.mode() & 0o6022 != 0
            || metadata.mode() & 0o111 == 0
        {
            return Err(OracleFailure);
        }
        Ok(Self {
            #[cfg(test)]
            peer: None,
            deadline,
            calls: 0,
            total: 0,
            closed: false,
            clock: PinnedCompactClock::open(),
        })
    }

    fn admit(&mut self, len: usize) -> Result<(), OracleFailure> {
        if self.closed
            || Instant::now() >= self.deadline
            || self.calls >= MAX_CALLS
            || len > MAX_BYTES
            || self.total.checked_add(len).is_none_or(|n| n > MAX_SESSION)
        {
            return self.refuse();
        }
        self.calls += 1;
        self.total += len;
        Ok(())
    }

    fn refuse<T>(&mut self) -> Result<T, OracleFailure> {
        self.closed = true;
        Err(OracleFailure)
    }

    fn checked<T>(&mut self, value: Result<T, OracleFailure>) -> Result<T, OracleFailure> {
        if Instant::now() >= self.deadline || value.is_err() {
            return self.refuse();
        }
        value
    }
}

impl Policy3 for ResidentPolicy3 {
    fn spans(&mut self, text: &str) -> Result<Vec<Range<usize>>, OracleFailure> {
        self.admit(text.len())?;
        let Ok(masked) = privacy::redact_sensitive(text) else {
            return self.refuse();
        };
        if text.chars().count() != masked.chars().count() {
            return self.refuse();
        }
        let mut spans = Vec::new();
        let mut start = None;
        for (i, (old, new)) in text.chars().zip(masked.chars()).enumerate() {
            if old != new {
                if new != '*' || matches!(old, '\r' | '\n') {
                    return self.refuse();
                }
                start.get_or_insert(i);
            } else if let Some(left) = start.take() {
                spans.push(left..i);
            }
            if spans.len() > MAX_SPANS {
                return self.refuse();
            }
        }
        if let Some(left) = start {
            spans.push(left..text.chars().count());
        }
        if spans.len() > MAX_SPANS {
            return self.refuse();
        }
        self.checked(Ok(spans))
    }

    fn finds_secret(&mut self, text: &str) -> Result<bool, OracleFailure> {
        self.admit(text.len())?;
        self.checked(
            privacy::find_sensitive(text)
                .map(|labels| !labels.is_empty())
                .map_err(|_| OracleFailure),
        )
    }

    fn compact_clock(
        &mut self,
        stamp: Option<&str>,
    ) -> Result<Option<CompactClock>, OracleFailure> {
        if stamp.is_some_and(|s| s.len() > MAX_TIMESTAMP) {
            return self.refuse();
        }
        self.admit(stamp.map_or(0, str::len))?;
        let clock = self
            .clock
            .as_ref()
            .and_then(|clock| clock.compact_clock(stamp));
        self.checked(clock.ok_or(OracleFailure))
    }

    fn verify_outbound(&mut self, text: &str) -> Result<Receipt, OracleFailure> {
        self.admit(text.len())?;
        if text.is_empty() || privacy::verify_outbound_clean(text).is_err() {
            return self.refuse();
        }
        let receipt = Receipt {
            snapshot_sha256: hex(text.as_bytes()),
            byte_length: text.len(),
        };
        if Instant::now() >= self.deadline {
            return self.refuse();
        }
        self.closed = true;
        Ok(receipt)
    }
}

pub(super) fn verified(legacy_path: &Path, bytes: &[u8], sha256: &str, limit: Instant) -> bool {
    if !legacy_path.is_absolute()
        || !legacy_path.is_file()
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
    privacy::verify_outbound_clean(text).is_ok() && Instant::now() < limit
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
