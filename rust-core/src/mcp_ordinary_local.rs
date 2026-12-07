//! Local-only implementation of the normal MCP tool contract. The session must
//! never turn into a compatibility (or provider) command after reading stdin.

use crate::{
    CatalogResult, live_show::inspect_cli_owner_identity, local_call, protected_status,
    typed_transport as typed,
    mcp_local_scheduler::{Admission as Slot, Cancellation, LocalScheduler},
};
use memory_rust_catalog::archive_status::optional_setting;
use rusqlite::Transaction;
use rustix::fs::{Mode, OFlags, open};
use serde_json::{Map, Value, json, value::RawValue};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufRead, Write},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    process::ExitCode,
    sync::{Arc, Mutex},
    thread,
};

pub(super) const SCOPE_CHANGED: &str = "native_mcp_scope_changed";

/// This is an observation of local archive configuration, not proof of a
/// live provider/account binding or permission to start a compatibility SDK.
enum Admission {
    Local(Value),
    Configured,
    Uncertain,
}

pub(super) enum AdmissionRefusal {
    Configured,
    Uncertain,
}

impl AdmissionRefusal {
    pub(super) fn diagnostic(&self) -> &'static str {
        match self {
            Self::Configured => "native_mcp_configured",
            Self::Uncertain => SCOPE_CHANGED,
        }
    }
}

fn text_setting(value: Option<&Value>) -> CatalogResult<Option<&str>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.chars().any(char::is_control) => {
            Ok((!text.is_empty()).then_some(text.as_str()))
        }
        _ => Err(SCOPE_CHANGED),
    }
}

fn classify(tx: &Transaction<'_>) -> CatalogResult<Admission> {
    let read = |key| optional_setting(tx, key).ok_or(SCOPE_CHANGED);
    let notebook = read("notebook_id")?;
    let storage = read("storage_path")?;
    let profile = read("notebook_login_profile")?;
    let identity = read("notebook_identity")?;
    let notebook = text_setting(notebook.as_ref())?;
    let storage = text_setting(storage.as_ref())?;
    let profile = text_setting(profile.as_ref())?;
    let has_identity = match identity {
        None | Some(Value::Null) => false,
        Some(Value::Object(identity)) => {
            text_setting(identity.get("account"))?;
            text_setting(identity.get("checked_at"))?;
            true
        }
        _ => return Err(SCOPE_CHANGED),
    };
    if let Some(name) = notebook {
        return if name.trim().is_empty() {
            Err(SCOPE_CHANGED)
        } else {
            Ok(Admission::Configured)
        };
    }
    // Explicit storage or a remembered login may activate the compatibility
    // provider even before a notebook ID is picked. Never classify that as
    // local-only merely because notebook_id is absent.
    if storage.is_some() || profile.is_some() || has_identity {
        return Ok(Admission::Configured);
    }
    protected_status(tx).map(Admission::Local)
}

// Snapshot of the public contract from the locked SDK (1.30.0), generated
// only from create_initialization_options() and _tools(), with no archive
// or provider. The installed acceptance fixture checks for drift.
const CONTRACT: &str = include_str!("mcp_ordinary_local_contract.json");

pub(super) struct Session {
    path: PathBuf,
    id: (u64, u64),
    // Keep the chosen inode from being recycled, even across calls.
    // Open with O_PATH, without reading or writing the archive here.
    _inode_guard: File,
    contract: Value,
}

impl Session {
    pub(super) fn open(path: PathBuf) -> Result<Self, AdmissionRefusal> {
        let session = Self::pin(path).map_err(|_| AdmissionRefusal::Uncertain)?;
        match session.admission() {
            Admission::Local(_) => Ok(session),
            Admission::Configured => Err(AdmissionRefusal::Configured),
            Admission::Uncertain => Err(AdmissionRefusal::Uncertain),
        }
    }

    fn pin(path: PathBuf) -> CatalogResult<Self> {
        let contract = serde_json::from_str(CONTRACT).map_err(|_| SCOPE_CHANGED)?;
        let inode_guard = File::from(
            open(
                &path,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| SCOPE_CHANGED)?,
        );
        let stat = inode_guard.metadata().map_err(|_| SCOPE_CHANGED)?;
        if !stat.is_file() {
            return Err(SCOPE_CHANGED);
        }
        Ok(Self {
            path,
            id: (stat.dev(), stat.ino()),
            _inode_guard: inode_guard,
            contract,
        })
    }

    pub(super) fn status(&self) -> CatalogResult<Value> {
        // Fresh guarded read each call, including every retrieval refusal.
        // Never reuse an old local-only status when a writer changes binding.
        // The owner guard also covers a cold WAL-mode archive: SQLite may
        // create transient companions via its query-only owner, but the data
        // projection uses a separately opened read-only transaction. Never
        // reuse a cached binding or change routes after a possible handoff.
        match self.admission() {
            Admission::Local(status) => Ok(status),
            Admission::Configured | Admission::Uncertain => Err(SCOPE_CHANGED),
        }
    }

    fn admission(&self) -> Admission {
        inspect_cli_owner_identity(&self.path, self.id, classify).unwrap_or(Admission::Uncertain)
    }

    fn initialize(&self, wanted: &str) -> Value {
        let mut reply = self.contract["initialize"].clone();
        if typed::VERSIONS.contains(&wanted) {
            reply["protocolVersion"] = Value::String(wanted.into());
        }
        reply
    }

    fn tools(&self) -> Value {
        self.contract["tools"].clone()
    }
}

pub(super) fn serve(session: Session) -> ExitCode {
    match serve_parallel(session, io::BufReader::new(io::stdin()), io::stdout()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("transport_failed");
            ExitCode::FAILURE
        }
    }
}

type Scheduler = LocalScheduler<typed::PublicId, Map<String, Value>, Option<Value>>;

fn run_call(session: &Session, tool: &Map<String, Value>) -> Option<Value> {
    local_call(
        tool,
        || session.status(),
        SCOPE_CHANGED,
        "This native local session cannot use the current archive or binding.",
        true,
    ).ok()
}

fn send<W: Write>(output: &Mutex<W>, value: &impl serde::Serialize) -> io::Result<()> {
    let mut writer = output.lock().map_err(|_| io::Error::other("native MCP writer poisoned"))?;
    typed::send(&mut *writer, value)
}

fn serve_parallel<I, W>(session: Session, input: I, output: W) -> io::Result<()>
where
    I: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    const WORKERS: usize = 2;
    const CAPACITY: usize = 8;
    let scheduler = Arc::new(Scheduler::new(WORKERS, CAPACITY));
    let output = Arc::new(Mutex::new(output));
    let session = Arc::new(session);
    let mut workers = Vec::with_capacity(WORKERS);
    for _ in 0..WORKERS {
        let pool = Arc::clone(&scheduler);
        let archive = Arc::clone(&session);
        match thread::Builder::new().name("memory-mcp-local-worker".into()).spawn(move || {
            pool.run_worker(|tool, _token| run_call(&archive, &tool));
        }) {
            Ok(worker) => workers.push(worker),
            Err(error) => {
                scheduler.abort();
                for worker in workers { let _ = worker.join(); }
                return Err(error);
            }
        }
    }
    let pool = Arc::clone(&scheduler);
    let writer = Arc::clone(&output);
    let reader = match thread::Builder::new().name("memory-mcp-local-reader".into()).spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            serve_io(&session, input, &writer, &pool)
        })).unwrap_or_else(|_| Err(io::Error::other("native MCP reader panicked")));
        if result.is_ok() { pool.finish_input(); } else { pool.abort(); }
        result
    }) {
        Ok(reader) => reader,
        Err(error) => {
            scheduler.abort();
            for worker in workers { let _ = worker.join(); }
            return Err(error);
        }
    };
    while let Some(delivery) = scheduler.wait_ready() {
        let response = match delivery.result {
            Ok(Some(value)) => typed::result(&delivery.id, value),
            Ok(None) => typed::invalid(&delivery.id),
            Err(_) => typed::public_error(&delivery.id, -32603, "Internal Server Error"),
        };
        if let Err(error) = send(&output, &response) {
            scheduler.abort();
            // The entry point is exiting; stdin may remain blocked.
            drop(reader);
            for worker in workers { let _ = worker.join(); }
            return Err(error);
        }
        let _ = scheduler.finish_delivery(&delivery.id);
    }
    let result = reader.join().map_err(|_| io::Error::other("native MCP reader panicked"))?;
    for worker in workers {
        worker.join().map_err(|_| io::Error::other("native MCP worker panicked"))?;
    }
    result
}

fn serve_io(
    session: &Session,
    mut input: impl BufRead,
    output: &Mutex<impl Write>,
    scheduler: &Scheduler,
) -> io::Result<()> {
    let mut bytes = Vec::new();
    let mut initialized = false;
    loop {
        match typed::line(&mut input, &mut bytes) {
            Ok(false) => return Ok(()),
            Ok(true) => (),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                send(output, &typed::malformed())?;
                if bytes.ends_with(b"\n") || typed::resync(&mut input)? {
                    continue;
                }
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        let Ok(packet) = serde_json::from_slice::<HashMap<String, &RawValue>>(&bytes) else {
            send(output, &typed::malformed())?;
            continue;
        };
        let field = |key| {
            packet
                .get(key)
                .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
        };
        let params = packet.get("params").map_or("null", |raw| raw.get());
        let Some(method) = field("method") else {
            send(output, &typed::malformed())?;
            continue;
        };
        let Ok(id) = typed::public_id(packet.get("id")) else {
            send(output, &typed::malformed())?;
            continue;
        };
        if field("jsonrpc").as_deref() != Some("2.0")
            || !(params == "null" || params.starts_with('{'))
        {
            send(output, &typed::malformed())?;
            continue;
        }
        let Some(id) = id.as_ref() else {
            if method == "notifications/initialized" && typed::control_params(params, false) {
                initialized = true;
            }
            if method == "notifications/cancelled" && typed::control_params(params, false) {
                let target = typed::fields(params)
                    .and_then(|fields| {
                        if fields.get("reason").is_some_and(|raw| {
                            raw.get() != "null" && serde_json::from_str::<String>(raw.get()).is_err()
                        }) {
                            return None;
                        }
                        typed::public_id(fields.get("requestId")).ok().flatten()
                    });
                if let Some(target) = target {
                    if !matches!(scheduler.cancel(&target), Cancellation::Ignored) {
                        send(output, &typed::public_error(&target, 0, "Request cancelled"))?;
                    }
                }
            }
            continue;
        };
        if scheduler.contains(id) {
            send(output, &typed::malformed())?;
            continue;
        }
        let response = match method.as_str() {
            "initialize" if typed::control_params(params, false) => {
                let parsed = typed::fields(params).expect("known envelope");
                let version = parsed
                    .get("protocolVersion")
                    .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
                let capabilities = parsed
                    .get("capabilities")
                    .is_some_and(|raw| raw.get().starts_with('{'));
                let client = parsed
                    .get("clientInfo")
                    .and_then(|raw| typed::fields(raw.get()));
                if let Some(wanted) = version.filter(|_| {
                    capabilities
                        && client.is_some_and(|client| {
                            ["name", "version"].iter().all(|key| {
                                client.get(*key).is_some_and(|raw| {
                                    serde_json::from_str::<String>(raw.get()).is_ok()
                                })
                            })
                        })
                }) {
                    initialized = true;
                    typed::result(id, session.initialize(&wanted))
                } else {
                    typed::invalid(id)
                }
            }
            "ping" if typed::control_params(params, false) => typed::result(id, json!({})),
            "tools/list" if initialized && typed::control_params(params, true) => {
                typed::result(id, session.tools())
            }
            "tools/call" if initialized => match typed::call_params(params) {
                Ok(Some((name, arguments))) => {
                    let tool = Map::from_iter([
                        ("name".into(), Value::String(name)),
                        ("arguments".into(), Value::Object(arguments)),
                    ]);
                    match scheduler.admit(id.clone(), tool) {
                        Slot::Accepted => continue,
                        Slot::Full => typed::public_error(id, -32000, "Too many pending requests"),
                        Slot::Duplicate => {
                            send(output, &typed::malformed())?;
                            continue;
                        }
                        Slot::Closed => {
                            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "scheduler closed"));
                        }
                    }
                }
                Ok(None) => typed::invalid(id),
                Err(_) => {
                    send(output, &typed::malformed())?;
                    continue;
                }
            },
            method if typed::native_unsupported_list(method, &session.contract["initialize"]) => {
                if initialized && typed::control_params(params, true) {
                    typed::unsupported(id)
                } else {
                    typed::invalid(id)
                }
            }
            // Other extension methods do not gain authority or access to
            // a compatibility process. Full SDK schema parity is not claimed.
            method
                if initialized
                    && !matches!(method, "initialize" | "ping" | "tools/list" | "tools/call")
                    && typed::control_params(params, false) =>
            {
                typed::unsupported(id)
            }
            _ => typed::invalid(id),
        };
        send(output, &response)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::geteuid;
    use std::{fs, os::unix::fs::DirBuilderExt, time::SystemTime};

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn configured_commit_during_initial_local_admission_invalidates_witness() {
        // The owner guard intentionally refuses privileged processes. This
        // test is verified by the unprivileged Linux acceptance environment.
        if geteuid().is_root() {
            return;
        }
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("native-mcp-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let scratch = Scratch(path.canonicalize().unwrap());
        let archive = scratch.0.join("fixture.sqlite");
        assert!(
            memory_rust_catalog::init_archive::create_empty(&archive, None, None)
                .unwrap()
                .is_some()
        );
        let witness = Session::pin(archive.clone()).unwrap();
        let writer = rusqlite::Connection::open(&archive).unwrap();
        let _ = writer
            .query_row("SELECT 1 FROM sqlite_schema LIMIT 1", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap();
        let mut committed = false;
        let admission = inspect_cli_owner_identity(&archive, witness.id, |tx| {
            let before = classify(tx)?;
            assert!(matches!(before, Admission::Local(_)));
            writer
                .execute(
                    "INSERT INTO settings(key,value) VALUES('notebook_id',?1)",
                    [r#""fixture-binding""#],
                )
                .unwrap();
            committed = true;
            // Ordinary SQLite isolation still exposes the old values within
            // this read snapshot. Returning this answer would be stale.
            assert!(matches!(classify(tx)?, Admission::Local(_)));
            Ok(before)
        });
        assert!(committed, "test did not reach the concurrent-commit hook");
        assert!(admission.is_err(), "stale local classification escaped");
        assert!(matches!(witness.admission(), Admission::Configured));
    }
}
