//! One private pinned-SDK transport child. The caller owns the archive lease,
//! exact immutable outbound authorization and durable registration transaction.
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const MAX_LINE: usize = 8192;
const MAX_INVENTORY: usize = 48 * 1024;
const MAX_SNAPSHOT: usize = 128 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(5);

pub struct Upload<'a> {
    pub request_id: &'a str,
    pub notebook_id: &'a str,
    pub storage_path: Option<&'a Path>,
    pub title: &'a str,
    pub snapshot: &'a [u8],
    pub sha256: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Local preflight or spawn failed before any SDK request.
    NotStarted,
    /// One grant and an exact matching SDK final identity were observed.
    Confirmed { source_id: String },
    /// No replay permission, even when no source ID was visible.
    Unconfirmed { source_id: Option<String> },
}

fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}

fn provider_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn canonical_title(value: &str, sha: &str) -> bool {
    let Some((segment, revision)) = value
        .strip_prefix("SEG-")
        .and_then(|title| title.split_once("-r"))
        .and_then(|(segment, rest)| {
            rest.strip_suffix(&format!("-{}.md", &sha[..16]))
                .map(|revision| (segment, revision))
        })
    else {
        return false;
    };
    let digits = |s: &str| (1..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    digits(segment) && digits(revision) && !revision.starts_with('0')
}

// The caller selects the packaged interpreter, not archive settings or PATH.
// Preserve the venv spelling (executing its canonical target loses venv state).
fn trusted_interpreter(python: &Path) -> bool {
    let uid = rustix::process::geteuid().as_raw();
    let protected = |path: &Path| {
        path.ancestors().all(|dir| {
            dir.symlink_metadata().is_ok_and(|m| {
                m.is_dir()
                    && (m.uid() == 0 || m.uid() == uid)
                    && (m.mode() & 0o022 == 0 || m.mode() & 0o1000 != 0)
            })
        })
    };
    if !python.is_absolute()
        || !python
            .parent()
            .is_some_and(|dir| dir.canonicalize().as_deref().ok() == Some(dir) && protected(dir))
    {
        return false;
    }
    python.canonicalize().is_ok_and(|actual| {
        actual.parent().is_some_and(protected)
            && actual.metadata().is_ok_and(|m| {
                m.is_file()
                    && (m.uid() == uid || m.uid() == 0)
                    && m.mode() & 0o6022 == 0
                    && m.mode() & 0o111 != 0
            })
    })
}

struct Sidecar(Child);

impl Drop for Sidecar {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn nap(deadline: Instant) -> io::Result<()> {
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Err(io::ErrorKind::TimedOut.into());
    };
    thread::sleep(remaining.min(POLL));
    Ok(())
}

fn send(pipe: &mut ChildStdin, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match pipe.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => nap(deadline)?,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_byte(pipe: &mut ChildStdout, deadline: Instant) -> io::Result<Option<u8>> {
    loop {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut byte = [0];
        match pipe.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => nap(deadline)?,
            Err(e) => return Err(e),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    kind: String,
    request_id: String,
    source_id: Option<String>,
}

fn line(pipe: &mut ChildStdout, deadline: Instant, limit: usize) -> Option<Vec<u8>> {
    let mut line = Vec::with_capacity(256);
    loop {
        let byte = read_byte(pipe, deadline).ok()??;
        if byte == b'\n' {
            return Some(line);
        }
        if line.len() == limit - 1 {
            return None;
        }
        line.push(byte);
    }
}

fn reply(pipe: &mut ChildStdout, id: &str, deadline: Instant) -> Option<Reply> {
    let line = line(pipe, deadline, MAX_LINE)?;
    let frame = serde_json::from_slice::<Reply>(&line).ok()?;
    if frame.request_id != id
        || frame
            .source_id
            .as_deref()
            .is_some_and(|id| !provider_id(id))
    {
        return None;
    }
    Some(frame)
}

/// Run exactly one upload using the installed SDK. The grant closure is called
/// at most once and must return true only for the exact committed registration
/// of the currently admitted immutable snapshot. It must itself be bounded.
/// The sidecar joins the existing native worker process group for cancellation.
pub fn upload_tracked(
    python: &Path,
    request: Upload<'_>,
    deadline: Instant,
    persist: impl FnOnce(&str) -> bool,
) -> Outcome {
    let storage = match request.storage_path {
        Some(path) => match path.to_str() {
            Some(s) if path.is_absolute() && s.len() <= 4096 && !s.contains('\0') => Some(s),
            _ => return Outcome::NotStarted,
        },
        None => None,
    };
    if !hex(request.request_id, 32)
        || !hex(request.sha256, 64)
        || !provider_id(request.notebook_id)
        || !canonical_title(request.title, request.sha256)
        || !(1..=MAX_SNAPSHOT).contains(&request.snapshot.len())
        || format!("{:x}", Sha256::digest(request.snapshot)) != request.sha256
        || !trusted_interpreter(python)
        || Instant::now() >= deadline
    {
        return Outcome::NotStarted;
    }
    let header = json!({
        "kind":"upload", "request_id":request.request_id, "notebook_id":request.notebook_id,
        "storage_path":storage, "title":request.title, "sha256":request.sha256,
        "size":request.snapshot.len(),
    })
    .to_string()
        + "\n";
    if header.len() > MAX_LINE {
        return Outcome::NotStarted;
    }
    let Ok(child) = Command::new(python)
        .args(["-I", "-m", "ai_memory.rust_sync_sdk_upload"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Outcome::NotStarted;
    };

    let Some(session) = Pipes::take(Sidecar(child)) else {
        return Outcome::Unconfirmed { source_id: None };
    };
    session.transfer(
        request.request_id,
        header,
        request.snapshot,
        deadline,
        persist,
    )
}

struct Pipes {
    input: ChildStdin,
    output: ChildStdout,
    child: Sidecar,
}

impl Pipes {
    fn take(mut child: Sidecar) -> Option<Self> {
        let input = child.0.stdin.take()?;
        let output = child.0.stdout.take()?;
        fcntl_setfl(&input, fcntl_getfl(&input).ok()? | OFlags::NONBLOCK).ok()?;
        fcntl_setfl(&output, fcntl_getfl(&output).ok()? | OFlags::NONBLOCK).ok()?;
        Some(Self {
            input,
            output,
            child,
        })
    }

    fn transfer(
        self,
        id: &str,
        header: String,
        snapshot: &[u8],
        deadline: Instant,
        persist: impl FnOnce(&str) -> bool,
    ) -> Outcome {
        let Self {
            input: mut tx,
            output: mut rx,
            child: mut sidecar,
        } = self;
        let mut observed = None;
        let confirmed = (|| -> Option<String> {
            send(&mut tx, header.as_bytes(), deadline).ok()?;
            send(&mut tx, snapshot, deadline).ok()?;
            let registered = reply(&mut rx, id, deadline)?;
            if registered.kind != "registration" {
                return None;
            }
            let source = registered.source_id?;
            observed = Some(source.clone());
            if Instant::now() >= deadline || !persist(&source) {
                return None;
            }
            let grant = json!({
                "kind":"registration_committed","request_id":id,"source_id":source,
            })
            .to_string()
                + "\n";
            send(&mut tx, grant.as_bytes(), deadline).ok()?;
            drop(tx);
            let final_reply = reply(&mut rx, id, deadline)?;
            if final_reply.kind != "complete"
                || final_reply.source_id.as_deref() != Some(&source)
                || read_byte(&mut rx, deadline).ok()?.is_some()
            {
                return None;
            }
            loop {
                if let Some(exit) = sidecar.0.try_wait().ok()? {
                    return exit.success().then_some(source);
                }
                nap(deadline).ok()?;
            }
        })();
        match confirmed {
            Some(source_id) => Outcome::Confirmed { source_id },
            None => Outcome::Unconfirmed {
                source_id: observed,
            },
        }
    }
}

/// A strict provider row offered to the authoritative publication gateway, not
/// a portable proof that another SDK session saw the same authenticated account.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub id: String,
    pub title: Option<String>,
    pub ready: bool,
    pub drive_document_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryReply {
    kind: String,
    request_id: String,
    inventory_sha256: String,
    source_id: Option<String>,
    sources: Box<RawValue>,
}

/// In-process receipt for exactly one live process/session. It cannot be
/// minted or rehydrated from a provider ID, account address or JSON digest.
pub struct InventoryWitness(Arc<()>);

pub struct ResidentUpload {
    context: ResidentContext,
    pipe: Pipes,
    sources: Vec<Source>,
    inventory_sha256: String,
    witness: Arc<()>,
    relisted: bool,
}

struct ResidentContext {
    request_id: String,
    notebook_id: String,
    storage: Option<String>,
}

impl ResidentUpload {
    /// Starts precisely one strict inventory using the future installed
    /// resident SDK entry. The package entrypoint is deliberately not routed
    /// by the ordinary launcher until its archive-side approval is integrated.
    pub fn open(
        python: &Path,
        notebook_id: &str,
        storage_path: Option<&Path>,
        deadline: Instant,
    ) -> Option<Self> {
        if !provider_id(notebook_id) || !trusted_interpreter(python) || Instant::now() >= deadline {
            return None;
        }
        let storage = match storage_path {
            Some(path) => {
                let path = path.to_str()?;
                if !path.starts_with('/') || path.len() > 4096 || path.contains('\0') {
                    return None;
                }
                Some(path.to_owned())
            }
            None => None,
        };
        let mut nonce = [0u8; 16];
        File::open("/dev/urandom")
            .ok()?
            .read_exact(&mut nonce)
            .ok()?;
        let request_id = nonce.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let child = Command::new(python)
            .args(["-I", "-m", "ai_memory.rust_sync_sdk_upload", "--resident"])
            .env(
                "AI_MEMORY_PRIVATE_WORKER_PARENT",
                std::process::id().to_string(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut pipe = Pipes::take(Sidecar(child))?;
        let greeting = json!({
            "kind":"inventory", "request_id":request_id,
            "notebook_id":notebook_id, "storage_path":storage,
        })
        .to_string()
            + "\n";
        if greeting.len() > MAX_LINE {
            return None;
        }
        send(&mut pipe.input, greeting.as_bytes(), deadline).ok()?;
        let packet = line(&mut pipe.output, deadline, MAX_INVENTORY)?;
        let inventory: InventoryReply = serde_json::from_slice(&packet).ok()?;
        if inventory.kind != "inventory_complete"
            || inventory.request_id != request_id
            || inventory.source_id.is_some()
            || !hex(&inventory.inventory_sha256, 64)
            || format!("{:x}", Sha256::digest(inventory.sources.get().as_bytes()))
                != inventory.inventory_sha256
        {
            return None;
        }
        let sources: Vec<Source> = serde_json::from_str(inventory.sources.get()).ok()?;
        let valid = sources
            .iter()
            .map(|s| s.id.as_str())
            .all(|id| provider_id(id));
        let distinct = sources.iter().map(|s| &s.id).collect::<HashSet<_>>().len();
        if sources.len() > 100 || distinct != sources.len() || !valid {
            return None;
        }
        Some(Self {
            context: ResidentContext {
                request_id,
                notebook_id: notebook_id.to_owned(),
                storage,
            },
            pipe,
            sources,
            inventory_sha256: inventory.inventory_sha256,
            witness: Arc::new(()),
            relisted: false,
        })
    }

    pub(crate) fn session_nonce(&self) -> &str {
        &self.context.request_id
    }

    /// One additional strict pre-claim observation, on the exact same
    /// connected SDK. Replacing the opaque witness invalidates approval
    /// against the older view even when the returned inventory bytes match.
    pub fn relist(mut self, deadline: Instant) -> Option<Self> {
        if self.relisted {
            return None;
        }
        let id = &self.context.request_id;
        let request = json!({
            "kind":"relist", "request_id":id, "inventory_sha256":self.inventory_sha256,
        })
        .to_string()
            + "\n";
        send(&mut self.pipe.input, request.as_bytes(), deadline).ok()?;
        let packet = line(&mut self.pipe.output, deadline, MAX_INVENTORY)?;
        let frame: InventoryReply = serde_json::from_slice(&packet).ok()?;
        if frame.kind != "inventory_relisted"
            || frame.request_id != *id
            || frame.source_id.is_some()
            || !hex(&frame.inventory_sha256, 64)
            || format!("{:x}", Sha256::digest(frame.sources.get().as_bytes()))
                != frame.inventory_sha256
        {
            return None;
        }
        let sources: Vec<Source> = serde_json::from_str(frame.sources.get()).ok()?;
        let distinct = sources.iter().map(|s| &s.id).collect::<HashSet<_>>().len();
        if sources.len() > 100
            || distinct != sources.len()
            || !sources.iter().all(|s| provider_id(&s.id))
        {
            return None;
        }
        self.sources = sources;
        self.inventory_sha256 = frame.inventory_sha256;
        self.witness = Arc::new(());
        self.relisted = true;
        Some(self)
    }

    /// Close a known read-only session before invoking a compatibility owner.
    /// A missing close receipt is not authority to start another owner.
    pub fn decline(self, deadline: Instant) -> bool {
        let id = self.context.request_id;
        let Pipes {
            input: mut tx,
            output: mut rx,
            mut child,
        } = self.pipe;
        let request = json!({"kind":"decline", "request_id":id}).to_string() + "\n";
        if send(&mut tx, request.as_bytes(), deadline).is_err() {
            return false;
        }
        drop(tx);
        if !reply(&mut rx, &id, deadline)
            .is_some_and(|frame| frame.kind == "declined" && frame.source_id.is_none())
            || !matches!(read_byte(&mut rx, deadline), Ok(None))
        {
            return false;
        }
        loop {
            match child.0.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if nap(deadline).is_ok() => (),
                _ => return false,
            }
        }
    }

    /// Valid only for the private live pipes opened with this exact context.
    #[doc(hidden)]
    pub fn matches_inventory(
        &self,
        witness: &InventoryWitness,
        notebook_id: &str,
        storage_path: Option<&str>,
        source_ids: &[String],
    ) -> bool {
        Arc::ptr_eq(&self.witness, &witness.0)
            && self.context.notebook_id == notebook_id
            && self.context.storage.as_deref() == storage_path
            && self
                .sources
                .iter()
                .map(|source| source.id.as_str())
                .eq(source_ids.iter().map(String::as_str))
    }

    pub fn inventory(&self) -> (&[Source], InventoryWitness) {
        (&self.sources, InventoryWitness(self.witness.clone()))
    }

    /// The exact current lease, complete outbound masking authority, claim
    /// transaction and durable registration remain the caller's responsibility.
    /// There is no method to re-open a failed resident handle or retry a body.
    pub fn upload(
        self,
        witness: InventoryWitness,
        title: &str,
        snapshot: &[u8],
        sha256: &str,
        deadline: Instant,
        persist: impl FnOnce(&str) -> bool,
    ) -> Outcome {
        if !Arc::ptr_eq(&self.witness, &witness.0)
            || snapshot.is_empty()
            || snapshot.len() > MAX_SNAPSHOT
            || !hex(sha256, 64)
            || !canonical_title(title, sha256)
            || format!("{:x}", Sha256::digest(snapshot)) != sha256
            || Instant::now() >= deadline
        {
            return Outcome::NotStarted;
        }
        let header = json!({
            "kind":"upload", "request_id":self.context.request_id, "notebook_id":self.context.notebook_id,
            "storage_path":self.context.storage, "title":title, "sha256":sha256,
            "size":snapshot.len(), "inventory_sha256":self.inventory_sha256,
        }).to_string() + "\n";
        if header.len() > MAX_LINE {
            return Outcome::NotStarted;
        }
        self.pipe.transfer(
            &self.context.request_id,
            header,
            snapshot,
            deadline,
            persist,
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct IndexedProof {
    pub session_nonce: String,
    pub source_id: String,
    pub indexed_sha256: String,
}

#[derive(PartialEq, Eq)]
enum ReadPhase {
    Body,
    Indexed,
    Cleanup,
}

pub struct ResidentReady {
    id: String,
    notebook_id: String,
    storage: Option<String>,
    source_id: String,
    sha256: String,
    grant_to_ack: Duration,
    pipe: Option<Pipes>,
    state: ReadPhase,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexedReply {
    kind: String,
    request_id: String,
    source_id: String,
    indexed_sha256: String,
}

impl ResidentUpload {
    /// Return the same connected SDK child, paused after its exact body ACK.
    /// No readiness request is issued until the archive owner calls prove.
    pub fn upload_for_readiness(
        mut self,
        witness: InventoryWitness,
        title: &str,
        snapshot: &[u8],
        sha256: &str,
        deadline: Instant,
        persist: impl FnOnce(&str) -> bool,
    ) -> Result<ResidentReady, Outcome> {
        if !Arc::ptr_eq(&self.witness, &witness.0)
            || !(1..=MAX_SNAPSHOT).contains(&snapshot.len())
            || !hex(sha256, 64)
            || !canonical_title(title, sha256)
            || format!("{:x}", Sha256::digest(snapshot)) != sha256
            || Instant::now() >= deadline
        {
            return Err(Outcome::NotStarted);
        }
        let id = self.context.request_id;
        let header = json!({
            "kind":"upload", "request_id":id, "notebook_id":self.context.notebook_id,
            "storage_path":self.context.storage, "title":title, "sha256":sha256,
            "size":snapshot.len(), "inventory_sha256":self.inventory_sha256,
            "retain_ready":true,
        })
        .to_string()
            + "\n";
        if header.len() > MAX_LINE {
            return Err(Outcome::NotStarted);
        }
        let before = || Outcome::Unconfirmed { source_id: None };
        send(&mut self.pipe.input, header.as_bytes(), deadline).map_err(|_| before())?;
        send(&mut self.pipe.input, snapshot, deadline).map_err(|_| before())?;
        let registration = reply(&mut self.pipe.output, &id, deadline).ok_or_else(before)?;
        if registration.kind != "registration" {
            return Err(before());
        }
        let source_id = registration.source_id.ok_or_else(before)?;
        let after = || Outcome::Unconfirmed {
            source_id: Some(source_id.clone()),
        };
        if Instant::now() >= deadline || !persist(&source_id) {
            return Err(after());
        }
        let grant = json!({
            "kind":"registration_committed","request_id":id,"source_id":source_id,
        })
        .to_string()
            + "\n";
        let granted = Instant::now();
        send(&mut self.pipe.input, grant.as_bytes(), deadline).map_err(|_| after())?;
        let frame = reply(&mut self.pipe.output, &id, deadline).ok_or_else(after)?;
        if frame.kind != "complete" || frame.source_id.as_deref() != Some(&source_id) {
            return Err(after());
        }
        Ok(ResidentReady {
            id,
            notebook_id: self.context.notebook_id,
            storage: self.context.storage,
            source_id,
            sha256: sha256.to_owned(),
            grant_to_ack: granted.elapsed(),
            pipe: Some(self.pipe),
            state: ReadPhase::Body,
        })
    }
}

impl ResidentReady {
    /// Historical elapsed time from sending the durable grant to exact SDK ACK.
    /// No partial transfer or instantaneous speed is observable here.
    pub fn grant_to_ack(&self) -> Duration {
        self.grant_to_ack
    }

    pub(crate) fn session_nonce(&self) -> &str {
        &self.id
    }

    pub(crate) fn notebook_id(&self) -> &str {
        &self.notebook_id
    }

    pub(crate) fn storage_path(&self) -> Option<&str> {
        self.storage.as_deref()
    }

    pub(crate) fn acknowledged_sha256(&self) -> &str {
        &self.sha256
    }

    pub fn source_id(&self) -> &str {
        &self.source_id
    }

    /// The archive owner calls this only after settling the exact body
    /// acknowledgement and reserving the local readiness transition.
    /// Failure poisons this handle. It never starts a fresh provider session.
    pub fn prove(&mut self, deadline: Instant) -> Option<IndexedProof> {
        if self.state != ReadPhase::Body {
            return None;
        }
        let mut pipe = self.pipe.take()?;
        let request = json!({
            "kind":"prove_indexed", "request_id":self.id, "source_id":self.source_id,
            "sha256":self.sha256,
        })
        .to_string()
            + "\n";
        send(&mut pipe.input, request.as_bytes(), deadline).ok()?;
        let frame = line(&mut pipe.output, deadline, MAX_LINE)?;
        let indexed: IndexedReply = serde_json::from_slice(&frame).ok()?;
        if indexed.kind != "indexed"
            || indexed.request_id != self.id
            || indexed.source_id != self.source_id
            || indexed.indexed_sha256 != self.sha256
        {
            return None;
        }
        self.state = ReadPhase::Indexed;
        self.pipe = Some(pipe);
        Some(IndexedProof {
            session_nonce: indexed.request_id,
            source_id: indexed.source_id,
            indexed_sha256: indexed.indexed_sha256,
        })
    }

    /// Post-link read-only observation for the exact newly mapped source.
    pub fn cleanup_inventory(&mut self, deadline: Instant) -> Option<Vec<Source>> {
        if self.state != ReadPhase::Indexed {
            return None;
        }
        let mut pipe = self.pipe.take()?;
        let request = json!({
            "kind":"cleanup_inventory", "request_id":self.id, "source_id":self.source_id,
        })
        .to_string()
            + "\n";
        send(&mut pipe.input, request.as_bytes(), deadline).ok()?;
        let frame = line(&mut pipe.output, deadline, MAX_INVENTORY)?;
        let inventory: InventoryReply = serde_json::from_slice(&frame).ok()?;
        if inventory.kind != "cleanup_inventory"
            || inventory.request_id != self.id
            || inventory.source_id.as_deref() != Some(&self.source_id)
            || format!("{:x}", Sha256::digest(inventory.sources.get().as_bytes()))
                != inventory.inventory_sha256
        {
            return None;
        }
        let sources: Vec<Source> = serde_json::from_str(inventory.sources.get()).ok()?;
        let distinct = sources.iter().map(|s| &s.id).collect::<HashSet<_>>().len();
        if sources.len() > 50
            || distinct != sources.len()
            || !sources.iter().all(|s| provider_id(&s.id))
        {
            return None;
        }
        self.state = ReadPhase::Cleanup;
        self.pipe = Some(pipe);
        Some(sources)
    }

    pub fn close(mut self, deadline: Instant) -> bool {
        if self.state != ReadPhase::Cleanup {
            return false;
        }
        let Some(Pipes {
            input: mut tx,
            output: mut rx,
            mut child,
        }) = self.pipe.take()
        else {
            return false;
        };
        let request = json!({"kind":"close", "request_id":self.id, "source_id":self.source_id})
            .to_string()
            + "\n";
        if send(&mut tx, request.as_bytes(), deadline).is_err() {
            return false;
        }
        drop(tx);
        if !reply(&mut rx, &self.id, deadline).is_some_and(|frame| {
            frame.kind == "closed" && frame.source_id.as_deref() == Some(&self.source_id)
        }) || !matches!(read_byte(&mut rx, deadline), Ok(None))
        {
            return false;
        }
        loop {
            match child.0.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if nap(deadline).is_ok() => (),
                _ => return false,
            }
        }
    }
}
