//! Tracked publication through a bound native provider. The caller owns the
//! archive lease, exact immutable outbound authorization, and durable registration.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::File,
    io::Read,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_INVENTORY: usize = 48 * 1024;
const MAX_SNAPSHOT: usize = 128 * 1024 * 1024;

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
    /// No provider mutation was started.
    NotStarted,
    Confirmed {
        source_id: String,
    },
    /// No replay permission, including when no source ID was visible.
    Unconfirmed {
        source_id: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeProviderError {
    UnsupportedProvider,
    InvalidRequest,
    ScopeChanged,
    InvalidReceipt,
    Unavailable,
}
impl std::fmt::Display for NativeProviderError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::UnsupportedProvider => "native tracked provider unavailable",
            Self::InvalidRequest => "invalid native tracked request",
            Self::ScopeChanged => "authenticated provider scope changed",
            Self::InvalidReceipt => "invalid native provider receipt",
            Self::Unavailable => "native tracked provider unavailable or timed out",
        })
    }
}
impl std::error::Error for NativeProviderError {}

/// The stable subject and notebook must be attested by the authenticated
/// transport, not inferred from a storage filename or caller-supplied address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderScope {
    pub account_subject: String,
    pub notebook_id: String,
}
impl ProviderScope {
    fn valid(&self) -> bool {
        !self.account_subject.trim().is_empty()
            && self.account_subject.len() <= 512
            && !self.account_subject.chars().any(char::is_control)
            && provider_id(&self.notebook_id)
    }
}

/// Metadata only: registration never receives the outbound snapshot.
pub struct Registration<'a> {
    pub request_id: &'a str,
    pub title: &'a str,
    pub sha256: &'a str,
    pub byte_length: usize,
}

pub struct BodyReceipt {
    pub source_id: String,
    pub sha256: String,
    pub byte_length: usize,
}

pub struct IndexedSnapshot {
    pub source_id: String,
    pub ready: bool,
    pub bytes: Vec<u8>,
}

/// One authenticated resident provider session. Every method must honor its
/// deadline, enforce the supplied scope atomically at the actual provider
/// operation, and never retry an ambiguous mutation. Implementations must
/// not release or transmit body bytes until upload_body is called.
pub trait TrackedUploadProvider {
    fn verified_scope(&mut self) -> Option<ProviderScope>;
    fn inventory(
        &mut self,
        scope: &ProviderScope,
        deadline: Instant,
    ) -> Result<Vec<Source>, NativeProviderError>;
    fn register(
        &mut self,
        scope: &ProviderScope,
        metadata: &Registration<'_>,
        deadline: Instant,
    ) -> Result<String, NativeProviderError>;
    fn upload_body(
        &mut self,
        scope: &ProviderScope,
        source_id: &str,
        snapshot: &[u8],
        deadline: Instant,
    ) -> Result<BodyReceipt, NativeProviderError>;
    fn indexed_snapshot(
        &mut self,
        scope: &ProviderScope,
        source_id: &str,
        deadline: Instant,
    ) -> Result<IndexedSnapshot, NativeProviderError>;
    fn close(self: Box<Self>, deadline: Instant) -> Result<(), NativeProviderError>;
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
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn storage(path: Option<&Path>) -> Result<Option<String>, NativeProviderError> {
    path.map(|path| {
        path.to_str()
            .filter(|s| path.is_absolute() && s.len() <= 4096 && !s.contains('\0'))
            .map(str::to_owned)
            .ok_or(NativeProviderError::InvalidRequest)
    })
    .transpose()
}
fn valid_snapshot(title: &str, snapshot: &[u8], sha: &str, deadline: Instant) -> bool {
    hex(sha, 64)
        && canonical_title(title, sha)
        && (1..=MAX_SNAPSHOT).contains(&snapshot.len())
        && digest(snapshot) == sha
        && Instant::now() < deadline
}

fn scope_matches(
    provider: &mut dyn TrackedUploadProvider,
    scope: &ProviderScope,
    deadline: Instant,
) -> bool {
    Instant::now() < deadline
        && provider.verified_scope().as_ref() == Some(scope)
        && Instant::now() < deadline
}

/// The legacy executable-path call has no attested native provider. It is a
/// fail-closed compatibility signature, not permission to launch that path.
pub fn upload_tracked(
    _legacy_path: &Path,
    _request: Upload<'_>,
    _deadline: Instant,
    _persist: impl FnOnce(&str) -> bool,
) -> Outcome {
    eprintln!("{}", NativeProviderError::UnsupportedProvider);
    Outcome::NotStarted
}

/// One native upload with the same durable registration-before-body rule.
pub fn upload_tracked_native(
    scope: ProviderScope,
    mut provider: Box<dyn TrackedUploadProvider>,
    request: Upload<'_>,
    deadline: Instant,
    persist: impl FnOnce(&str) -> bool,
) -> Outcome {
    if !scope.valid()
        || scope.notebook_id != request.notebook_id
        || !hex(request.request_id, 32)
        || storage(request.storage_path).is_err()
        || !valid_snapshot(request.title, request.snapshot, request.sha256, deadline)
        || !scope_matches(provider.as_mut(), &scope, deadline)
    {
        return Outcome::NotStarted;
    }
    let metadata = Registration {
        request_id: request.request_id,
        title: request.title,
        sha256: request.sha256,
        byte_length: request.snapshot.len(),
    };
    match transfer(
        provider.as_mut(),
        &scope,
        &metadata,
        request.snapshot,
        deadline,
        persist,
    ) {
        Ok((source_id, _)) => {
            if close_provider(provider, &scope, deadline) {
                Outcome::Confirmed { source_id }
            } else {
                Outcome::Unconfirmed {
                    source_id: Some(source_id),
                }
            }
        }
        Err(outcome) => outcome,
    }
}

fn transfer(
    provider: &mut dyn TrackedUploadProvider,
    scope: &ProviderScope,
    metadata: &Registration<'_>,
    snapshot: &[u8],
    deadline: Instant,
    persist: impl FnOnce(&str) -> bool,
) -> Result<(String, Duration), Outcome> {
    if !scope_matches(provider, scope, deadline) {
        return Err(Outcome::NotStarted);
    }
    let source_id = provider
        .register(scope, metadata, deadline)
        .ok()
        .filter(|id| provider_id(id))
        .ok_or(Outcome::Unconfirmed { source_id: None })?;
    let after = || Outcome::Unconfirmed {
        source_id: Some(source_id.clone()),
    };
    if !scope_matches(provider, scope, deadline)
        || !persist(&source_id)
        || !scope_matches(provider, scope, deadline)
    {
        return Err(after());
    }
    let granted = Instant::now();
    let receipt = provider
        .upload_body(scope, &source_id, snapshot, deadline)
        .map_err(|_| after())?;
    if !scope_matches(provider, scope, deadline)
        || receipt.source_id != source_id
        || receipt.sha256 != metadata.sha256
        || receipt.byte_length != snapshot.len()
    {
        return Err(after());
    }
    Ok((source_id, granted.elapsed()))
}

fn close_provider(
    mut provider: Box<dyn TrackedUploadProvider>,
    scope: &ProviderScope,
    deadline: Instant,
) -> bool {
    scope_matches(provider.as_mut(), scope, deadline)
        && provider.close(deadline).is_ok()
        && Instant::now() < deadline
}

/// A strict provider row offered to the authoritative publication gateway.
#[derive(Clone, Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub id: String,
    pub title: Option<String>,
    pub ready: bool,
    pub drive_document_id: Option<String>,
}

fn list(
    provider: &mut dyn TrackedUploadProvider,
    scope: &ProviderScope,
    deadline: Instant,
    max_rows: usize,
) -> Result<Vec<Source>, NativeProviderError> {
    if !scope_matches(provider, scope, deadline) {
        return Err(NativeProviderError::ScopeChanged);
    }
    let rows = provider.inventory(scope, deadline)?;
    if !scope_matches(provider, scope, deadline) {
        return Err(NativeProviderError::ScopeChanged);
    }
    let distinct = rows.iter().map(|s| &s.id).collect::<HashSet<_>>().len();
    if rows.len() > max_rows
        || distinct != rows.len()
        || !rows.iter().all(|s| provider_id(&s.id))
        || serde_json::to_vec(&rows).map_or(true, |bytes| bytes.len() >= MAX_INVENTORY)
    {
        return Err(NativeProviderError::InvalidReceipt);
    }
    Ok(rows)
}

/// In-process inventory authority tied to one resident session and observation.
pub struct InventoryWitness(Arc<()>);

pub struct ResidentUpload {
    request_id: String,
    scope: ProviderScope,
    storage: Option<String>,
    provider: Box<dyn TrackedUploadProvider>,
    sources: Vec<Source>,
    witness: Arc<()>,
    relisted: bool,
}

impl ResidentUpload {
    /// No native provider can be established from an executable path.
    pub fn open(
        _legacy_path: &Path,
        _notebook_id: &str,
        _storage_path: Option<&Path>,
        _deadline: Instant,
    ) -> Option<Self> {
        eprintln!("{}", NativeProviderError::UnsupportedProvider);
        None
    }

    /// The caller must supply an authenticated native adapter. This entry is
    /// also fakeable without any external process or network.
    pub fn open_native(
        scope: ProviderScope,
        storage_path: Option<&Path>,
        mut provider: Box<dyn TrackedUploadProvider>,
        deadline: Instant,
    ) -> Result<Self, NativeProviderError> {
        if !scope.valid() || Instant::now() >= deadline {
            return Err(NativeProviderError::InvalidRequest);
        }
        let storage = storage(storage_path)?;
        let mut nonce = [0u8; 16];
        File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut nonce))
            .map_err(|_| NativeProviderError::Unavailable)?;
        let request_id = nonce.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let sources = list(provider.as_mut(), &scope, deadline, 100)?;
        Ok(Self {
            request_id,
            scope,
            storage,
            provider,
            sources,
            witness: Arc::new(()),
            relisted: false,
        })
    }

    pub(crate) fn session_nonce(&self) -> &str {
        &self.request_id
    }

    pub fn relist(mut self, deadline: Instant) -> Option<Self> {
        if self.relisted {
            return None;
        }
        self.sources = list(self.provider.as_mut(), &self.scope, deadline, 100).ok()?;
        self.witness = Arc::new(());
        self.relisted = true;
        Some(self)
    }

    pub fn decline(self, deadline: Instant) -> bool {
        close_provider(self.provider, &self.scope, deadline)
    }

    #[doc(hidden)]
    pub fn matches_inventory(
        &self,
        witness: &InventoryWitness,
        notebook_id: &str,
        storage_path: Option<&str>,
        source_ids: &[String],
    ) -> bool {
        Arc::ptr_eq(&self.witness, &witness.0)
            && self.scope.notebook_id == notebook_id
            && self.storage.as_deref() == storage_path
            && self
                .sources
                .iter()
                .map(|source| source.id.as_str())
                .eq(source_ids.iter().map(String::as_str))
    }

    pub fn inventory(&self) -> (&[Source], InventoryWitness) {
        (&self.sources, InventoryWitness(self.witness.clone()))
    }

    pub fn upload(
        mut self,
        witness: InventoryWitness,
        title: &str,
        snapshot: &[u8],
        sha256: &str,
        deadline: Instant,
        persist: impl FnOnce(&str) -> bool,
    ) -> Outcome {
        if !Arc::ptr_eq(&self.witness, &witness.0)
            || !valid_snapshot(title, snapshot, sha256, deadline)
        {
            return Outcome::NotStarted;
        }
        let metadata = Registration {
            request_id: &self.request_id,
            title,
            sha256,
            byte_length: snapshot.len(),
        };
        match transfer(
            self.provider.as_mut(),
            &self.scope,
            &metadata,
            snapshot,
            deadline,
            persist,
        ) {
            Ok((source_id, _)) => {
                if close_provider(self.provider, &self.scope, deadline) {
                    Outcome::Confirmed { source_id }
                } else {
                    Outcome::Unconfirmed {
                        source_id: Some(source_id),
                    }
                }
            }
            Err(outcome) => outcome,
        }
    }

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
            || !valid_snapshot(title, snapshot, sha256, deadline)
        {
            return Err(Outcome::NotStarted);
        }
        let metadata = Registration {
            request_id: &self.request_id,
            title,
            sha256,
            byte_length: snapshot.len(),
        };
        let (source_id, grant_to_ack) = transfer(
            self.provider.as_mut(),
            &self.scope,
            &metadata,
            snapshot,
            deadline,
            persist,
        )?;
        Ok(ResidentReady {
            id: self.request_id,
            scope: self.scope,
            storage: self.storage,
            source_id,
            sha256: sha256.to_owned(),
            snapshot: snapshot.to_vec(),
            grant_to_ack,
            provider: Some(self.provider),
            state: ReadPhase::Body,
        })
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
    scope: ProviderScope,
    storage: Option<String>,
    source_id: String,
    sha256: String,
    snapshot: Vec<u8>,
    grant_to_ack: Duration,
    provider: Option<Box<dyn TrackedUploadProvider>>,
    state: ReadPhase,
}

impl ResidentReady {
    pub fn grant_to_ack(&self) -> Duration {
        self.grant_to_ack
    }
    pub(crate) fn session_nonce(&self) -> &str {
        &self.id
    }
    pub(crate) fn notebook_id(&self) -> &str {
        &self.scope.notebook_id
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

    /// Exact readback on the same authenticated session. Failure consumes
    /// the handle, so neither a new attempt nor a cleanup can follow.
    pub fn prove(&mut self, deadline: Instant) -> Option<IndexedProof> {
        if self.state != ReadPhase::Body {
            return None;
        }
        let mut provider = self.provider.take()?;
        if !scope_matches(provider.as_mut(), &self.scope, deadline) {
            return None;
        }
        let result = provider
            .indexed_snapshot(&self.scope, &self.source_id, deadline)
            .ok()?;
        if !scope_matches(provider.as_mut(), &self.scope, deadline)
            || !result.ready
            || result.source_id != self.source_id
            || result.bytes != self.snapshot
            || digest(&result.bytes) != self.sha256
        {
            return None;
        }
        self.snapshot.clear();
        self.state = ReadPhase::Indexed;
        self.provider = Some(provider);
        Some(IndexedProof {
            session_nonce: self.id.clone(),
            source_id: self.source_id.clone(),
            indexed_sha256: self.sha256.clone(),
        })
    }

    pub fn cleanup_inventory(&mut self, deadline: Instant) -> Option<Vec<Source>> {
        if self.state != ReadPhase::Indexed {
            return None;
        }
        let mut provider = self.provider.take()?;
        let rows = list(provider.as_mut(), &self.scope, deadline, 50).ok()?;
        self.state = ReadPhase::Cleanup;
        self.provider = Some(provider);
        Some(rows)
    }

    pub fn close(mut self, deadline: Instant) -> bool {
        if self.state != ReadPhase::Cleanup {
            return false;
        }
        self.provider
            .take()
            .is_some_and(|provider| close_provider(provider, &self.scope, deadline))
    }
}
