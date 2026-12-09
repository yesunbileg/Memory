//! Fenced archive owner for configured MCP. No new application mutation SQL,
//! transport, routing or scheduler. Link beside configured_provider and live_show.
use super::{
    configured_provider::{
        ArchiveOwner, Binding, BoundSnapshot, OwnerError, ProofSnapshot, Source,
    },
    live_show,
};
#[cfg(test)]
use memory_rust_catalog::render::{CompactClock, OracleFailure};
use memory_rust_catalog::{
    archive_status,
    local_archive_build::compact_clock::PinnedCompactClock,
    outbound_receipts::{HISTORICAL_POLICY, RAW_POLICY},
    render,
};
use rusqlite::{
    Connection, OpenFlags, Transaction, TransactionBehavior,
    hooks::{AuthAction, AuthContext, Authorization},
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashSet},
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

const BAD: &str = "configured_archive_unavailable";
const CHANGED: &str = "configured_binding_changed";
const MAX_SOURCES: usize = 64;
const MAX_ROWS: usize = 256;
const MAX_SNAPSHOT: usize = 64 * 1024;
const MAX_BODY: usize = 8192;
const MAX_PROOF_BYTES: usize = 2 * 1024 * 1024;

type ReadResult<T> = Result<T, &'static str>;

// Existing owner integrations, not new implementations. The inventory owner
// MUST use the fenced write transaction, apply the existing
// observation/journal policy or return an error, and never retry on uncertainty.
pub trait ExistingServices {
    fn observe_in_transaction(
        &mut self,
        tx: &Transaction<'_>,
        binding: &Binding,
        inventory: &[Value],
    ) -> Result<(), OwnerError>;
}

/// Historical oracle qualification, isolated from production dispatch.
#[cfg(test)]
pub trait Policy3Services {
    fn healthy(&self) -> bool;
    fn spans(&self, text: &str) -> Result<Vec<std::ops::Range<usize>>, OracleFailure>;
    fn finds_secret(&self, text: &str) -> Result<bool, OracleFailure>;
    fn compact_clock(&self, timestamp: Option<&str>) -> Result<Option<CompactClock>, OwnerError>;
}

pub struct RawRenderServices<I> {
    pub inventory: I,
}
impl<I> ExistingServices for RawRenderServices<I>
where
    I: for<'a> FnMut(&Transaction<'a>, &Binding, &[Value]) -> Result<(), OwnerError>,
{
    fn observe_in_transaction(
        &mut self,
        tx: &Transaction<'_>,
        binding: &Binding,
        inventory: &[Value],
    ) -> Result<(), OwnerError> {
        (self.inventory)(tx, binding, inventory)
    }
}

// Structural timestamp conversion only. Unknown grammar is never approximated.
fn raw_compact_heading(
    role: &str,
    platform: &str,
    kind: &str,
    timestamp: Option<&str>,
    pinned_clock: &std::cell::OnceCell<Option<PinnedCompactClock>>,
) -> Option<String> {
    let clock = match timestamp.filter(|value| !value.is_empty()) {
        None => None,
        Some(stamp) => pinned_clock
            .get_or_init(PinnedCompactClock::open)
            .as_ref()?
            .compact_clock(Some(stamp))?,
    };
    render::compact_raw_message_heading(role, platform, kind, clock).ok()
}

pub struct SqliteArchiveOwner<S> {
    path: PathBuf,
    // Resolved by the trusted installed configuration layer, never an MCP argument.
    default_storage: PathBuf,
    services: S,
    expected_inode: Option<(u64, u64)>,
    active: Option<Binding>,
    fence: Option<GenerationFence>,
    prove_revision_refusal: bool,
    revision_refused: bool,
}

enum SnapshotAdmission {
    Unbound,
    Bound(BoundSnapshot),
    RevisionMismatch,
}

impl<S> SqliteArchiveOwner<S> {
    pub fn new(path: PathBuf, default_storage: PathBuf, services: S) -> Self {
        Self {
            path,
            default_storage,
            services,
            expected_inode: None,
            active: None,
            fence: None,
            prove_revision_refusal: false,
            revision_refused: false,
        }
    }

    pub fn with_revision_refusal(mut self) -> Self {
        self.prove_revision_refusal = true;
        self
    }

    // Set only by a completed fenced initial read; never inferred from an
    // arbitrary unsupported status or from a provider claim.
    pub fn refused_revision(&self) -> bool {
        self.revision_refused
    }

    pub fn verify_result_generation(&mut self) -> Result<(), OwnerError> {
        if let Some(binding) = self.active.clone() {
            self.verify_binding(&binding)
        } else {
            self.fence
                .as_ref()
                .ok_or(OwnerError::Unavailable)?
                .verify(&self.path)
        }
    }

    fn admitted_read<T>(
        &self,
        project: impl FnOnce(&Transaction<'_>) -> ReadResult<T>,
    ) -> Result<T, OwnerError> {
        match fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(OwnerError::Missing),
            Err(_) => return Err(OwnerError::Unavailable),
            Ok(_) => {}
        }
        // Existing query-only SQLite owner. It pins a real read, checks v3,
        // owner/ancestry/sidecars, identities and intervening commits.
        let result = match self.expected_inode {
            Some(id) => live_show::inspect_cli_owner_at(&self.path, id, project),
            None => live_show::inspect_cli_owner(&self.path, true, project),
        };
        match result {
            Some(Ok(value)) => Ok(value),
            Some(Err(CHANGED | "live_show_archive_changed")) => Err(OwnerError::BindingChanged),
            _ => Err(OwnerError::Unavailable),
        }
    }

    fn read<T>(
        &self,
        project: impl FnOnce(&Transaction<'_>) -> ReadResult<T>,
    ) -> Result<T, OwnerError> {
        let fence = self.fence.as_ref().ok_or(OwnerError::Unavailable)?;
        fence.verify(&self.path)?;
        let result = self.admitted_read(project);
        fence.verify(&self.path)?;
        result
    }

    fn read_admission(&self) -> Result<SnapshotAdmission, OwnerError> {
        let generation = self
            .fence
            .as_ref()
            .ok_or(OwnerError::Unavailable)?
            .generation
            .as_str();
        self.read(|tx| {
            let Some(binding) = binding_at(tx, &self.path, &self.default_storage, generation)?
            else {
                return Ok(SnapshotAdmission::Unbound);
            };
            let result = match local_status(tx) {
                Ok(status) => SnapshotAdmission::Bound(snapshot(tx, binding.clone(), &status)?),
                Err(archive_status::SCOPE_UNPORTED)
                    if self.prove_revision_refusal && exact_revision_refusal(tx)? =>
                {
                    SnapshotAdmission::RevisionMismatch
                }
                Err(reason) => return Err(reason),
            };
            if binding_at(tx, &self.path, &self.default_storage, generation)?.as_ref()
                != Some(&binding)
            {
                return Err(CHANGED);
            }
            Ok(result)
        })
    }

    fn read_snapshot(&self) -> Result<Option<BoundSnapshot>, OwnerError> {
        match self.read_admission()? {
            SnapshotAdmission::Unbound => Ok(None),
            SnapshotAdmission::Bound(snapshot) => Ok(Some(snapshot)),
            SnapshotAdmission::RevisionMismatch => Err(OwnerError::Unavailable),
        }
    }

    fn open_fence(&self) -> Result<GenerationFence, OwnerError> {
        // Open only inside the already admitted ordinary private WAL read.
        // This connection retains the SQLite lease, but no transaction across await.
        self.admitted_read(|_| GenerationFence::open(&self.path))
    }
    fn verify_binding(&self, expected: &Binding) -> Result<(), OwnerError> {
        if self.active.as_ref() != Some(expected) {
            return Err(OwnerError::BindingChanged);
        }
        let generation = self
            .fence
            .as_ref()
            .ok_or(OwnerError::BindingChanged)?
            .generation
            .as_str();
        self.read(|tx| {
            if binding_at(tx, &self.path, &self.default_storage, generation)?.as_ref()
                != Some(expected)
            {
                return Err(CHANGED);
            }
            Ok(())
        })
    }

    fn project_status(&self, notebook: Value) -> Result<Value, OwnerError> {
        let generation = self
            .fence
            .as_ref()
            .ok_or(OwnerError::BindingChanged)?
            .generation
            .as_str();
        self.read(|tx| {
            if binding_at(tx, &self.path, &self.default_storage, generation)?.as_ref()
                != self.active.as_ref()
            {
                return Err(CHANGED);
            }
            let mut status = local_status(tx)?;
            let mut actions = Vec::new();
            if notebook.get("configured").and_then(Value::as_bool) == Some(false) {
                actions.push("Configure the notebook with ai-memory init.".to_owned());
            }
            if notebook.get("error").is_some() {
                actions.push("Check connection and NotebookLM login, then retry.".to_owned());
            }
            if ["pending_jobs", "unassigned_messages"].iter().any(|k| {
                status
                    .get(*k)
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n > 0)
            }) {
                actions.push("Inspect local status and run sync.".to_owned());
            }
            for row in status
                .pointer("/last_verified_remote/managed_sources")
                .and_then(Value::as_array)
                .ok_or(BAD)?
            {
                if row.get("state").and_then(Value::as_str) == Some("missing") {
                    actions.push(format!(
                        "Review and run ai-memory republish {} to replace a missing source.",
                        row.get("segment_id").and_then(Value::as_str).ok_or(BAD)?
                    ));
                }
            }
            status["notebook"] = notebook;
            status["next_actions"] = json!(actions);
            Ok(status)
        })
    }
}

/// A configured archive can use the ordinary native stdio server only for
/// the exact empty eligible scope and a proven missing *explicit* storage
/// file. This owner has no ExistingServices implementation or SDK handle;
/// it cannot observe inventory, mask a query, or authorize any remote call.
pub(super) struct OfflineEmptyOwner {
    owner: SqliteArchiveOwner<()>,
    snapshot: BoundSnapshot,
}

impl OfflineEmptyOwner {
    pub(super) fn open(path: PathBuf, inode: (u64, u64)) -> Result<Self, OwnerError> {
        // Empty default is deliberately invalid to binding(): do not guess
        // the installed Python SDK's home or storage configuration.
        let mut owner = SqliteArchiveOwner::new(path, PathBuf::new(), ());
        owner.expected_inode = Some(inode);
        owner.fence = Some(owner.open_fence()?);
        let snapshot = owner.read_snapshot()?.ok_or(OwnerError::Unavailable)?;
        if snapshot.binding.storage_exists || !snapshot.sources.is_empty() {
            return Err(OwnerError::Unavailable);
        }
        // Match the configured server's trigger admission. Exclude existing
        // nonfiles as well; this slice proves actual absence, not an auth
        // inference from arbitrary path types. The fence is still original.
        owner.read(|tx| {
            let triggers: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')",
                    [],
                    |row| row.get(0),
                )
                .map_err(|_| BAD)?;
            if triggers
                || !matches!(fs::symlink_metadata(&snapshot.binding.storage_path),
                Err(e) if e.kind() == ErrorKind::NotFound)
            {
                return Err(BAD);
            }
            Ok(())
        })?;
        owner.active = Some(snapshot.binding.clone());
        owner.verify_result_generation()?;
        Ok(Self { owner, snapshot })
    }

    pub(super) fn result(
        &mut self,
        request: memory_rust_catalog::mcp_input::Request<'_>,
    ) -> Result<Value, OwnerError> {
        let result = super::configured_provider::offline_empty_result(
            &self.snapshot,
            request,
            |notebook| self.owner.project_status(notebook),
        )?;
        self.owner.verify_result_generation()?;
        Ok(result)
    }

    pub(super) fn verify(mut self) -> Result<(), OwnerError> {
        self.owner.verify_result_generation()
    }
}

// data_version is meaningful only on the SAME connection. It observes commits
// from other connections, even when settings return to their original values.
// Keep it across provider awaits AND successful calls; never sample a new
// baseline after an unexplained commit. Own inventory commits use this handle.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation(counter: &AtomicU64) -> ReadResult<u64> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.checked_add(1).ok_or(BAD)?;
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(previous) => return Ok(previous),
            Err(observed) => current = observed,
        }
    }
}
struct GenerationFence {
    connection: Connection,
    files: [(u64, u64, u32, u32); 4],
    version: i64,
    generation: String,
}

fn file_ids(path: &Path) -> ReadResult<[(u64, u64, u32, u32); 4]> {
    let entry = |path: &Path, directory: bool| -> ReadResult<_> {
        let m = fs::symlink_metadata(path).map_err(|_| CHANGED)?;
        if m.uid() == 65534
            || m.uid() != rustix::process::geteuid().as_raw()
            || m.mode() & 0o077 != 0
            || (if directory {
                !m.is_dir()
            } else {
                !m.is_file() || m.nlink() != 1
            })
        {
            return Err(CHANGED);
        }
        Ok((m.dev(), m.ino(), m.mode(), m.uid()))
    };
    let suffix = |tail: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(tail);
        PathBuf::from(name)
    };
    Ok([
        entry(path.parent().ok_or(CHANGED)?, true)?,
        entry(path, false)?,
        entry(&suffix("-wal"), false)?,
        entry(&suffix("-shm"), false)?,
    ])
}

fn data_version(connection: &Connection) -> ReadResult<i64> {
    connection
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .map_err(|_| BAD)
}

fn observation_authorization(ctx: AuthContext<'_>) -> Authorization {
    if ctx.accessor.is_some() {
        return Authorization::Deny;
    }
    let journal = |table: &str| {
        ctx.database_name == Some("main")
            && matches!(table, "source_receipts" | "sync_jobs" | "checkpoints")
    };
    match ctx.action {
        AuthAction::Select | AuthAction::Read { .. } | AuthAction::Function { .. } => {
            Authorization::Allow
        }
        AuthAction::Insert { table_name }
        | AuthAction::Delete { table_name }
        | AuthAction::Update { table_name, .. }
            if journal(table_name) =>
        {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

// Restore the hook before Transaction's rollback even if the trusted service
// unwinds. Prepared statements must not survive an authorization change.
struct ObservationAuthorization<'a>(&'a Connection);
impl Drop for ObservationAuthorization<'_> {
    fn drop(&mut self) {
        self.0
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        self.0.flush_prepared_statement_cache();
    }
}

impl GenerationFence {
    fn open(path: &Path) -> ReadResult<Self> {
        let files = file_ids(path)?;
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| BAD)?;
        connection
            .busy_timeout(Duration::from_millis(40))
            .map_err(|_| BAD)?;
        connection
            .execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
            .map_err(|_| BAD)?;
        let version = data_version(&connection)?;
        connection
            .query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
            .map_err(|_| BAD)?;
        if data_version(&connection)? != version || file_ids(path)? != files {
            return Err(CHANGED);
        }
        let serial = next_generation(&NEXT_GENERATION)?;
        Ok(Self {
            connection,
            files,
            version,
            generation: format!("{}:{serial}", std::process::id()),
        })
    }

    fn verify(&self, path: &Path) -> Result<(), OwnerError> {
        let query_only: bool = self
            .connection
            .pragma_query_value(None, "query_only", |r| r.get(0))
            .map_err(|_| OwnerError::Unavailable)?;
        if !query_only
            || !self.connection.is_autocommit()
            || file_ids(path).map_err(|_| OwnerError::BindingChanged)? != self.files
            || data_version(&self.connection).map_err(|_| OwnerError::Unavailable)? != self.version
        {
            return Err(OwnerError::BindingChanged);
        }
        Ok(())
    }

    // No new application mutation policy. Existing inventory code is passed
    // the same handle under BEGIN IMMEDIATE so its own commit does not change
    // data_version. External commits before lock acquisition are rejected.
    fn observe<S: ExistingServices>(
        &mut self,
        path: &Path,
        storage: &Path,
        expected: &Binding,
        inventory: &[Value],
        services: &mut S,
    ) -> Result<(), OwnerError> {
        self.verify(path)?;
        self.connection
            .execute_batch("PRAGMA query_only=OFF;")
            .map_err(|_| OwnerError::Unavailable)?;
        let result = (|| {
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| OwnerError::Unavailable)?;
            if data_version(&tx).map_err(|_| OwnerError::Unavailable)? != self.version
                || file_ids(path).map_err(|_| OwnerError::BindingChanged)? != self.files
                || binding_at(&tx, path, storage, &self.generation)
                    .map_err(|_| OwnerError::Unavailable)?
                    .as_ref()
                    != Some(expected)
            {
                return Err(OwnerError::BindingChanged);
            }
            memory_rust_catalog::valid_archive(&tx).map_err(|_| OwnerError::Unavailable)?;
            // The pinned observer's plain Markdown writes are only to these
            // three tables. Refuse custom triggers instead of allowing hidden
            // settings changes on the same connection. The adapter is trusted
            // code, not a SQL/provider endpoint, and must not issue txn control.
            let triggers: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger') OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')", [], |r| r.get(0)).map_err(|_| OwnerError::Unavailable)?;
            if triggers {
                return Err(OwnerError::Unavailable);
            }
            // Same-connection writes cannot hide settings ABA: allow only the
            // observer's audited mutation tables; deny txn control, DDL, PRAGMA,
            // ATTACH and all settings writes, including via views/triggers.
            tx.flush_prepared_statement_cache();
            let denied = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&denied);
            tx.authorizer(Some(move |ctx: AuthContext<'_>| {
                let result = observation_authorization(ctx);
                if result == Authorization::Deny {
                    flag.store(true, Ordering::Relaxed);
                }
                result
            }));
            let authorization = ObservationAuthorization(&tx);
            let observed = services.observe_in_transaction(&tx, expected, inventory);
            drop(authorization);
            if denied.load(Ordering::Relaxed) {
                return Err(OwnerError::Unavailable);
            }
            observed?;
            if tx.is_autocommit()
                || file_ids(path).map_err(|_| OwnerError::BindingChanged)? != self.files
                || binding_at(&tx, path, storage, &self.generation)
                    .map_err(|_| OwnerError::Unavailable)?
                    .as_ref()
                    != Some(expected)
            {
                return Err(OwnerError::BindingChanged);
            }
            tx.commit().map_err(|_| OwnerError::Unavailable)
        })();
        // Always restore read-only mode, even on a refused or failed callback.
        self.connection
            .execute_batch("PRAGMA query_only=ON;")
            .map_err(|_| OwnerError::Unavailable)?;
        result?;
        self.verify(path)
    }
}

fn setting(tx: &Transaction<'_>, key: &str) -> ReadResult<Value> {
    archive_status::optional_setting(tx, key)
        .map(|v| v.unwrap_or(Value::Null))
        .ok_or(BAD)
}
fn string(value: &Value) -> ReadResult<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(BAD),
    }
}
fn hex_id(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn resolve_storage(path: &Path) -> ReadResult<(PathBuf, bool)> {
    // The baseline resolves the path and tests is_file, not cookie mtimes.
    // Do not open credential contents. Limit this port to absolute paths
    // with an existing canonical parent; other spellings defer fail-closed.
    if !path.is_absolute() {
        return Err(BAD);
    }
    match path.canonicalize() {
        Ok(p) => {
            let exists = fs::metadata(&p).map_err(|_| BAD)?.is_file();
            Ok((p, exists))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if !matches!(fs::symlink_metadata(path), Err(e) if e.kind() == ErrorKind::NotFound) {
                return Err(BAD);
            }
            let parent = path.parent().ok_or(BAD)?.canonicalize().map_err(|_| BAD)?;
            Ok((parent.join(path.file_name().ok_or(BAD)?), false))
        }
        Err(_) => Err(BAD),
    }
}

pub(super) fn binding(
    tx: &Transaction<'_>,
    path: &Path,
    default_storage: &Path,
) -> ReadResult<Option<Binding>> {
    let notebook = setting(tx, "notebook_id")?;
    let notebook_id = match &notebook {
        Value::Null => return Ok(None),
        Value::String(s) if s.is_empty() => return Ok(None),
        Value::String(s)
            if s.len() <= 128
                && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') =>
        {
            s.clone()
        }
        _ => return Err(BAD),
    };
    let archive_instance = string(&setting(tx, "archive_instance_id")?)?
        .filter(|s| hex_id(s, 32))
        .ok_or(BAD)?;
    let marker = string(&setting(tx, "receipt_key")?)?
        .filter(|s| hex_id(s, 64))
        .ok_or(BAD)?;
    let db = fs::symlink_metadata(path).map_err(|_| BAD)?;
    let parent = fs::symlink_metadata(path.parent().ok_or(BAD)?).map_err(|_| BAD)?;
    // File/receipt identity is complemented by the retained connection epoch.
    let generation = format!(
        "{}:{}:{}:{}:{:x}",
        parent.dev(),
        parent.ino(),
        db.dev(),
        db.ino(),
        Sha256::digest(marker.as_bytes())
    );
    let storage = string(&setting(tx, "storage_path")?)?;
    let path = storage
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(Path::new)
        .unwrap_or(default_storage);
    let (storage_path, storage_exists) = resolve_storage(path)?;
    let identity = setting(tx, "notebook_identity")?;
    if !identity.is_null() && !identity.is_object() {
        return Err(BAD);
    }
    let field = |key: &str| string(identity.get(key).unwrap_or(&Value::Null));
    Ok(Some(Binding {
        archive_instance,
        binding_generation: generation,
        notebook_id,
        storage_path,
        storage_exists,
        account: field("account")?,
        checked_at: field("checked_at")?,
        login_profile: string(&setting(tx, "notebook_login_profile")?)?,
    }))
}

fn binding_at(
    tx: &Transaction<'_>,
    path: &Path,
    storage: &Path,
    generation: &str,
) -> ReadResult<Option<Binding>> {
    let mut value = binding(tx, path, storage)?;
    if let Some(b) = value.as_mut() {
        b.binding_generation.push(':');
        b.binding_generation.push_str(generation);
    }
    Ok(value)
}

fn local_status(tx: &Transaction<'_>) -> ReadResult<Value> {
    // Existing qualified status projector: no stale/Docs/unsupported shape
    // approximation. Its refusal must propagate, never invent sync health.
    let bytes = archive_status::cli_pretty(tx, true)?;
    let status: Value = serde_json::from_slice(&bytes).map_err(|_| BAD)?;
    if !status.is_object() {
        return Err(BAD);
    }
    Ok(status)
}

// Exact plain Markdown subset of publication.allowed_sources. The status
// projector already excludes unsupported Docs/stale scope; explicitly fence
// staged plans too, rather than silently ignoring them.
fn sources(tx: &Transaction<'_>) -> ReadResult<Vec<Source>> {
    attested_sources(tx, true)
}

fn attested_sources(tx: &Transaction<'_>, require_current: bool) -> ReadResult<Vec<Source>> {
    for key in ["docs_web_session", "cold_archive_plan"] {
        if archive_status::truthy(&setting(tx, key)?) {
            return Err(BAD);
        }
    }
    let mut stmt = tx.prepare("SELECT m.source_id,m.segment_id,m.revision,s.revision,r.sha256,s.content_hash
        FROM main.source_map m JOIN main.segments s ON s.id=m.segment_id
        JOIN main.source_receipts r ON r.source_id=m.source_id AND r.segment_id=m.segment_id AND r.revision=m.revision
        JOIN main.outbound_revisions o ON o.segment_id=m.segment_id AND o.revision=m.revision AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
        WHERE s.state!='retired' AND r.masking_policy IN (?1,?2) AND r.remote_state='ready'
        AND NOT EXISTS(SELECT 1 FROM main.sync_jobs h WHERE h.segment_id=s.id AND h.stage='missing')
        ORDER BY m.segment_id LIMIT 65").map_err(|_| BAD)?;
    let rows = stmt
        .query_map([HISTORICAL_POLICY, RAW_POLICY], |r| {
            Ok(Source {
                source_id: r.get(0)?,
                segment_id: r.get(1)?,
                source_revision: r.get(2)?,
                revision: r.get(3)?,
                sha256: r.get(4)?,
                content_hash: r.get(5)?,
            })
        })
        .map_err(|_| BAD)?;
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    let mut budget = MAX_PROOF_BYTES;
    for row in rows {
        let s = row.map_err(|_| BAD)?;
        if result.len() == MAX_SOURCES
            || s.source_id.is_empty()
            || s.source_id.len() > 128
            || !seen.insert(s.source_id.clone())
            || s.source_revision < 1
            || s.revision < 1
            || (require_current && s.source_revision != s.revision)
            || s.content_hash.is_empty()
            || !hex_id(&s.sha256, 64)
        {
            return Err(BAD);
        }
        let bytes = checked_outbound(tx, &s)?;
        budget = budget.checked_sub(bytes.len()).ok_or(BAD)?;
        result.push(s);
    }
    Ok(result)
}

// Narrow proof for one plain-Markdown attested mapping. This does not
// compute stale coverage or admit unsupported archives for provider access.
// The same receipt/outbound byte checks used by current sources must pass.
fn exact_revision_refusal(tx: &Transaction<'_>) -> ReadResult<bool> {
    let single: bool = tx.query_row(
        "SELECT (SELECT count(*) FROM main.source_map)=1 AND NOT EXISTS(
           SELECT 1 FROM main.sqlite_schema WHERE name IN ('google_docs_parts','google_docs_publications'))",
        [], |r| r.get(0),
    ).map_err(|_| BAD)?;
    if !single {
        return Ok(false);
    }
    let sources = attested_sources(tx, false)?;
    Ok(
        matches!(sources.as_slice(), [source] if source.source_revision != source.revision
        && source.segment_id.strip_prefix("SEG-").is_some_and(|digits|
            (3..=32).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()))),
    )
}

fn snapshot(tx: &Transaction<'_>, binding: Binding, status: &Value) -> ReadResult<BoundSnapshot> {
    let sources = sources(tx)?;
    if status
        .pointer("/last_verified_remote/eligible_sources")
        .and_then(Value::as_u64)
        != Some(sources.len() as u64)
    {
        return Err(BAD);
    }
    let sync = status
        .get("sync_status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "pending" | "no_sources" | "up_to_date"))
        .ok_or(BAD)?;
    let use_configured_prompt = setting(tx, "memory_custom_prompt_verified")?.as_str()
        == Some(binding.notebook_id.as_str());
    Ok(BoundSnapshot {
        binding,
        sources,
        sync_status: sync.to_owned(),
        use_configured_prompt,
    })
}

fn same_source(a: &Source, b: &Source) -> bool {
    a.source_id == b.source_id
        && a.segment_id == b.segment_id
        && a.source_revision == b.source_revision
        && a.sha256 == b.sha256
}
fn python_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}
fn python_lines(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c| {
        matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    })
}
fn heading(
    cid: &str,
    seq: i64,
    role: &str,
    kind: &str,
    timestamp: Option<&str>,
) -> ReadResult<String> {
    // Match Python title() for canonical ASCII archive roles only; refuse
    // novel spellings rather than construct an incorrect structural witness.
    let role = match role {
        "user" => "User",
        "assistant" => "Assistant",
        "system" => "System",
        "tool" => "Tool",
        "developer" => "Developer",
        _ => return Err(BAD),
    };
    if seq < 0 {
        return Err(BAD);
    }
    let kind = match kind {
        "progress" => " · Progress",
        "thinking_summary" => " · Thinking Summary",
        _ => "",
    };
    let stamp = timestamp.filter(|s| !s.is_empty()).unwrap_or("Unknown");
    Ok(format!("### {cid} · {seq:04} · {role}{kind} · {stamp}"))
}
fn checked_outbound(tx: &Transaction<'_>, s: &Source) -> ReadResult<Vec<u8>> {
    let bytes: Vec<u8> = tx.query_row("SELECT CASE WHEN length(snapshot)<=?3 THEN snapshot END FROM main.outbound_revisions WHERE segment_id=?1 AND revision=?2",rusqlite::params![s.segment_id,s.source_revision,MAX_SNAPSHOT as i64],|r|r.get(0)).map_err(|_| BAD)?;
    if format!("{:x}", Sha256::digest(&bytes)) != s.sha256 || std::str::from_utf8(&bytes).is_err() {
        return Err(BAD);
    }
    Ok(bytes)
}
fn proof(tx: &Transaction<'_>, s: &Source) -> ReadResult<Value> {
    let bytes = checked_outbound(tx, s)?;
    let compact = bytes.starts_with(b"---\nschema: 2\n");
    let mut stmt = tx.prepare("SELECT m.id,m.conversation_id,m.sequence,m.role,m.kind,m.timestamp,CASE WHEN length(CAST(m.text AS BLOB))<=8192 THEN m.text END,c.platform FROM main.messages m JOIN main.segment_messages sm ON sm.message_id=m.id JOIN main.conversations c ON c.id=m.conversation_id WHERE sm.segment_id=?1 ORDER BY sm.position LIMIT 257").map_err(|_|BAD)?;
    let mut cursor = stmt.query([&s.segment_id]).map_err(|_| BAD)?;
    let mut rows = Vec::new();
    let mut quoted = BTreeSet::new();
    let mut budget = MAX_PROOF_BYTES;
    let pinned_clock = std::cell::OnceCell::new();
    while let Some(r) = cursor.next().map_err(|_| BAD)? {
        if rows.len() == MAX_ROWS {
            return Err(BAD);
        }
        let mid: String = r.get(0).map_err(|_| BAD)?;
        let cid: String = r.get(1).map_err(|_| BAD)?;
        let seq: i64 = r.get(2).map_err(|_| BAD)?;
        let role: String = r.get(3).map_err(|_| BAD)?;
        let kind: String = r.get(4).map_err(|_| BAD)?;
        let stamp: Option<String> = r.get(5).map_err(|_| BAD)?;
        let body: String = r.get(6).map_err(|_| BAD)?;
        let platform: String = r.get(7).map_err(|_| BAD)?;
        if !hex_id(&mid, 64) || body.len() > MAX_BODY {
            return Err(BAD);
        }
        let head = heading(&cid, seq, &role, &kind, stamp.as_deref())?;
        if head.len() > 512 || python_lines(&head).count() != 1 {
            return Err(BAD);
        }
        for line in python_lines(&body).filter(|l| l.starts_with("### ")) {
            if line.len() > 512 || quoted.len() >= 1024 {
                return Err(BAD);
            }
            quoted.insert(line.to_owned());
        }
        // A missing structural clock is not permission to invent a heading.
        // Keep the exact source proof, but do not certify a compact passage.
        let compact_head = if compact {
            raw_compact_heading(&role, &platform, &kind, stamp.as_deref(), &pinned_clock)
        } else {
            Some(String::new())
        };
        let candidate = body
            .split(python_space)
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        budget = budget
            .checked_sub(
                candidate.len()
                    + body.len()
                    + head.len()
                    + compact_head.as_ref().map_or(0, String::len),
            )
            .ok_or(BAD)?;
        rows.push(json!({"position":rows.len(),"heading":head,"conversation_id":cid,"message_id":mid,"passage":{"candidate_body":candidate,"raw_body":body,"compact_heading":compact_head}}));
    }
    let membership: i64 = tx
        .query_row(
            "SELECT count(*) FROM main.segment_messages WHERE segment_id=?1",
            [&s.segment_id],
            |r| r.get(0),
        )
        .map_err(|_| BAD)?;
    if membership != rows.len() as i64 {
        return Err(BAD);
    }
    let hex: String = bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join("");
    Ok(
        json!({"rows":rows,"quoted_headings":quoted,"outbound":{"revision":s.source_revision,"hex":hex}}),
    )
}

impl<S: ExistingServices> ArchiveOwner for SqliteArchiveOwner<S> {
    fn snapshot(&mut self) -> Result<Option<BoundSnapshot>, OwnerError> {
        self.active = None;
        self.revision_refused = false;
        if let Some(fence) = &self.fence {
            if let Err(reason) = fence.verify(&self.path) {
                self.fence = None;
                return Err(reason); // invalidate old provider before any new epoch
            }
        } else {
            self.fence = Some(self.open_fence()?);
        }
        match self.read_admission()? {
            SnapshotAdmission::Unbound => Ok(None),
            SnapshotAdmission::Bound(snapshot) => {
                self.active = Some(snapshot.binding.clone());
                Ok(Some(snapshot))
            }
            SnapshotAdmission::RevisionMismatch => {
                self.revision_refused = true;
                Err(OwnerError::Unavailable)
            }
        }
    }
    fn observe_inventory(
        &mut self,
        expected: &Binding,
        inventory: &[Value],
    ) -> Result<BoundSnapshot, OwnerError> {
        let pre = self.read_snapshot()?.ok_or(OwnerError::BindingChanged)?;
        if &pre.binding != expected || self.active.as_ref() != Some(expected) {
            return Err(OwnerError::BindingChanged);
        }
        let result = self.fence.as_mut().ok_or(OwnerError::Unavailable)?.observe(
            &self.path,
            &self.default_storage,
            expected,
            inventory,
            &mut self.services,
        );
        if let Err(reason) = result {
            // Unknown commit or failed fence must never permit session reuse.
            self.fence = None;
            self.active = None;
            return Err(reason);
        }
        let post = self.read_snapshot()?.ok_or(OwnerError::BindingChanged)?;
        if &post.binding != expected {
            return Err(OwnerError::BindingChanged);
        }
        Ok(post)
    }
    fn check_generation(&mut self, expected: &Binding) -> Result<(), OwnerError> {
        self.verify_binding(expected)
    }
    fn citation_snapshot(
        &mut self,
        expected: &Binding,
        selected: &[Source],
    ) -> Result<ProofSnapshot, OwnerError> {
        let generation = self
            .fence
            .as_ref()
            .ok_or(OwnerError::BindingChanged)?
            .generation
            .as_str();
        self.read(|tx| {
            let b =
                binding_at(tx, &self.path, &self.default_storage, generation)?.ok_or(CHANGED)?;
            if &b != expected || self.active.as_ref() != Some(expected) {
                return Err(CHANGED);
            }
            let current = snapshot(tx, b, &local_status(tx)?)?;
            let mut segments = Map::new();
            let mut budget = MAX_PROOF_BYTES;
            for s in selected {
                if !current.sources.iter().any(|now| same_source(s, now)) {
                    return Err(CHANGED);
                }
                if segments.contains_key(&s.segment_id) {
                    continue;
                }
                let p = proof(tx, s)?;
                budget = budget
                    .checked_sub(serde_json::to_vec(&p).map_err(|_| BAD)?.len())
                    .ok_or(BAD)?;
                segments.insert(s.segment_id.clone(), p);
            }
            // Binding fields include resolved storage existence, which can
            // change independently of SQLite; verify again before returning.
            if binding_at(tx, &self.path, &self.default_storage, generation)?.as_ref()
                != Some(expected)
            {
                return Err(CHANGED);
            }
            Ok(ProofSnapshot { current, segments })
        })
    }
    fn status_payload(&mut self, notebook: Value) -> Result<Value, OwnerError> {
        self.project_status(notebook)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generation_serial_does_not_wrap() {
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(next_generation(&counter), Ok(u64::MAX - 1));
        assert_eq!(next_generation(&counter), Err(BAD));
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
    }

    #[test]
    fn data_version_detects_committed_aba_and_ignores_same_handle_commit() {
        use std::os::unix::fs::DirBuilderExt;
        let serial = next_generation(&NEXT_GENERATION).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "mcp-generation-test-{}-{serial}",
            std::process::id()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("synthetic.sqlite");
        let a = Connection::open(&path).unwrap();
        a.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE settings(k,v); INSERT INTO settings VALUES('notebook','A'); CREATE TABLE source_receipts(v); INSERT INTO source_receipts VALUES(1);").unwrap();
        let b = Connection::open(&path).unwrap();
        let before = data_version(&a).unwrap();
        a.execute_batch("BEGIN IMMEDIATE; UPDATE source_receipts SET v=2; COMMIT;")
            .unwrap();
        assert_eq!(data_version(&a).unwrap(), before);
        b.execute_batch("UPDATE settings SET v='B'; UPDATE settings SET v='A';")
            .unwrap();
        assert_eq!(
            a.query_row("SELECT v FROM settings", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "A"
        );
        assert_ne!(data_version(&a).unwrap(), before);
        drop(b);
        drop(a);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn observer_authorizer_denies_settings_aba_and_transaction_control() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE settings(v); INSERT INTO settings VALUES('A'); CREATE TABLE source_receipts(v); INSERT INTO source_receipts VALUES(1); BEGIN IMMEDIATE;").unwrap();
        conn.authorizer(Some(observation_authorization));
        assert!(conn.execute("UPDATE source_receipts SET v=2", []).is_ok());
        assert!(conn.execute("UPDATE settings SET v='B'", []).is_err());
        assert!(conn.execute_batch("COMMIT;").is_err());
        assert!(conn.execute_batch("CREATE TABLE forbidden(v);").is_err());
        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        conn.execute_batch("ROLLBACK;").unwrap();
        assert_eq!(
            conn.query_row("SELECT v FROM source_receipts", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
    #[test]
    fn structural_heading_and_quoted_line_policy() {
        assert_eq!(
            heading(
                "CH-0000000000000000",
                2,
                "assistant",
                "thinking_summary",
                None
            )
            .unwrap(),
            "### CH-0000000000000000 · 0002 · Assistant · Thinking Summary · Unknown"
        );
        assert!(heading("x", 1, "unrecognized", "text", None).is_err());
        assert_eq!(
            python_lines("a\u{85}### quoted\u{2028}b").collect::<Vec<_>>(),
            vec!["a", "### quoted", "b"]
        );
    }
    #[test]
    fn raw_policy4_receipt_and_passage_are_byte_exact() {
        let mut db = Connection::open_in_memory().expect("fixture");
        db.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT);
            CREATE TABLE segments(id TEXT,state TEXT,revision INTEGER,content_hash TEXT);
            CREATE TABLE source_map(source_id TEXT,segment_id TEXT,revision INTEGER);
            CREATE TABLE source_receipts(source_id TEXT,segment_id TEXT,revision INTEGER,masking_policy INTEGER,sha256 TEXT,remote_state TEXT);
            CREATE TABLE outbound_revisions(segment_id TEXT,revision INTEGER,masking_policy INTEGER,sha256 TEXT,snapshot BLOB);
            CREATE TABLE sync_jobs(segment_id TEXT,stage TEXT);
            CREATE TABLE conversations(id TEXT,platform TEXT);
            CREATE TABLE messages(id TEXT,conversation_id TEXT,sequence INTEGER,role TEXT,kind TEXT,timestamp TEXT,text TEXT);
            CREATE TABLE segment_messages(segment_id TEXT,message_id TEXT,position INTEGER);
            INSERT INTO segments VALUES('SEG-001','sealed',1,'synthetic');
            INSERT INTO source_map VALUES('synthetic-source','SEG-001',1);
            INSERT INTO conversations VALUES('CX-0123456789ABCDEF','chatgpt');").expect("schema");
        let raw = "  synthetic password = fixture-only 🧪é́\r\nEND ж  ";
        let mid = "c".repeat(64);
        let heading = "### CX-0123456789ABCDEF · 0001 · User · Unknown";
        let snapshot = format!("{heading}\n\n{raw}\n\n---\n");
        let sha = format!("{:x}", Sha256::digest(snapshot.as_bytes()));
        db.execute(
            "INSERT INTO messages VALUES(?1,'CX-0123456789ABCDEF',1,'user','text',NULL,?2)",
            rusqlite::params![mid, raw],
        )
        .expect("message");
        db.execute(
            "INSERT INTO segment_messages VALUES('SEG-001',?1,0)",
            [&mid],
        )
        .expect("membership");
        db.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-001',1,4,?1,?2)",
            rusqlite::params![sha, snapshot.as_bytes()],
        )
        .expect("raw bytes");
        db.execute(
            "INSERT INTO source_receipts VALUES('synthetic-source','SEG-001',1,4,?1,'ready')",
            [&sha],
        )
        .expect("raw receipt");
        let tx = db.transaction().expect("read");
        let owned = sources(&tx).expect("attested policy-4 scope");
        assert_eq!(owned.len(), 1);
        let packet = proof(&tx, &owned[0]).expect("raw proof");
        assert_eq!(
            packet["rows"][0]["passage"]["raw_body"]
                .as_str()
                .expect("raw body")
                .as_bytes(),
            raw.as_bytes()
        );
        assert!(packet["rows"][0]["passage"].get("masked_body").is_none());
        // For compact snapshots an unsupported clock must not manufacture a
        // matching message heading. The already-attested source remains usable.
        let compact =
            format!("---\nschema: 2\nmasking_policy: 4\n---\n\n### User | 01-01 12:00\n\n{raw}\n");
        let compact_sha = format!("{:x}", Sha256::digest(compact.as_bytes()));
        tx.execute(
            "UPDATE messages SET timestamp='synthetic-unsupported-clock'",
            [],
        )
        .expect("clock fixture");
        tx.execute(
            "UPDATE outbound_revisions SET snapshot=?1,sha256=?2",
            rusqlite::params![compact.as_bytes(), compact_sha],
        )
        .expect("compact fixture");
        tx.execute("UPDATE source_receipts SET sha256=?1", [&compact_sha])
            .expect("compact receipt");
        let compact_owned = sources(&tx).expect("attested compact scope");
        let compact_proof = proof(&tx, &compact_owned[0]).expect("compact proof");
        assert!(compact_proof["rows"][0]["passage"]["compact_heading"].is_null());
        let scope = json!({"synthetic-source":{"segment_id":"SEG-001","source_revision":1,"revision":1,"sha256":compact_sha,"content_hash":"synthetic"}});
        let result = super::super::citation_candidate::project(&json!({
            "sync_status":"up_to_date","frozen":scope,"current":scope,
            "segments":{"SEG-001":compact_proof},"provider":{"answer":"synthetic answer",
            "references":[{"source_id":"synthetic-source","citation_number":1,"cited_text":raw}]}
        }))
        .expect("source-level result");
        assert_eq!(result["answer"], "synthetic answer");
        assert_eq!(result["sources"][0]["source_id"], "synthetic-source");
        assert!(result["sources"][0].get("message_ids").is_none());
        // An invalid snapshot digest must still refuse even if its policy is 4.
        tx.execute("UPDATE outbound_revisions SET snapshot=X'00'", [])
            .expect("tamper fixture");
        assert!(checked_outbound(&tx, &compact_owned[0]).is_err());
        assert!(sources(&tx).is_err());
    }
    #[test]
    fn publication_fence_checks_uncited_revision() {
        let source = |rev, sha: &str| Source {
            source_id: "s".into(),
            segment_id: "SEG-001".into(),
            source_revision: rev,
            revision: rev,
            sha256: sha.into(),
            content_hash: "current".into(),
        };
        assert!(same_source(&source(1, "a"), &source(1, "a")));
        assert!(!same_source(&source(1, "a"), &source(2, "a")));
        assert!(!same_source(&source(1, "a"), &source(1, "b")));
    }
    #[test]
    fn strict_binding_marker_shape() {
        assert!(hex_id(&"a".repeat(32), 32));
        assert!(!hex_id(&"A".repeat(32), 32));
        assert!(!hex_id("a", 32));
    }
}
