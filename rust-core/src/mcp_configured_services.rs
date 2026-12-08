//! Services for a configured MCP ticket; never called on the framing reader.
use super::{
    configured_archive_owner::{RawRenderServices, SqliteArchiveOwner},
    configured_provider::{self, Binding, OwnerError, ProviderAdapter, ProviderError},
    typed_transport::configured_dispatch::{HandlerResult, PublicationGuard},
};
use memory_rust_catalog::{
    mcp_configured_inventory,
    mcp_configured_sdk_transport::{RequestControl, SdkTransport, TransportError},
    privacy::RawOutboundPayload,
};
use rusqlite::Transaction;
use serde_json::Value;
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    time::{Duration, SystemTime},
};

type Observer = for<'a> fn(&Transaction<'a>, &Binding, &[Value]) -> Result<(), OwnerError>;

fn observe(tx: &Transaction<'_>, _: &Binding, inventory: &[Value]) -> Result<(), OwnerError> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| OwnerError::Unavailable)?
        .as_secs_f64();
    mcp_configured_inventory::observe_inventory(tx, &Value::Array(inventory.to_vec()), now)
        .map(|_| ())
        .map_err(|_| OwnerError::Unavailable)
}

fn provider_error(e: TransportError) -> ProviderError {
    match e.code() {
        "auth_required" => ProviderError::AuthRequired,
        "rate_limited" => ProviderError::RateLimited,
        "remote_missing" => ProviderError::RemoteMissing,
        "processing_failed" => ProviderError::ProcessingFailed,
        "not_ready" => ProviderError::NotReady,
        "timeout" => ProviderError::Timeout,
        "network_error" => ProviderError::NetworkError,
        "notebooklm_error" => ProviderError::NotebookError,
        _ => ProviderError::OperationFailed,
    }
}

struct InstalledSdk<'a> {
    python: &'a Path,
    control: &'a RequestControl,
    session: Option<SdkTransport>,
    listed: bool,
}

impl ProviderAdapter for InstalledSdk<'_> {
    async fn select(&mut self, binding: &Binding) -> Result<(), ProviderError> {
        if self.session.is_some() || self.listed {
            return Err(ProviderError::OperationFailed);
        }
        self.control.check().map_err(provider_error)?;
        if !binding.storage_exists {
            return Err(ProviderError::AuthRequired);
        }
        let file = binding
            .storage_path
            .to_str()
            .ok_or(ProviderError::OperationFailed)?;
        self.session = Some(
            SdkTransport::open_cancellable(
                self.python,
                &binding.notebook_id,
                Some(file),
                self.control,
            )
            .map_err(provider_error)?,
        );
        Ok(())
    }

    async fn list_sources(&mut self) -> Result<Vec<Value>, ProviderError> {
        let mut session = self.session.take().ok_or(ProviderError::OperationFailed)?;
        let Value::Array(sources) = session.inventory().map_err(provider_error)? else {
            return Err(ProviderError::NotebookError);
        };
        self.listed = true;
        self.session = Some(session);
        Ok(sources)
    }

    async fn ask(
        &mut self,
        question: &RawOutboundPayload<'_>,
        ids: &[String],
        custom: bool,
    ) -> Result<Value, ProviderError> {
        self.control.check().map_err(provider_error)?;
        self.session
            .take()
            .ok_or(ProviderError::OperationFailed)?
            .ask(question.content, ids, custom)
            .map_err(provider_error)
    }

    fn invalidate(&mut self) {
        self.session.take();
    }

    async fn close(&mut self) -> Result<(), ProviderError> {
        self.session
            .take()
            .map_or(Ok(()), |mut sdk| sdk.finish().map_err(provider_error))
    }
}

struct TicketWake(std::thread::Thread);
impl Wake for TicketWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn poll_ticket<T>(
    control: &RequestControl,
    run: impl Future<Output = T>,
) -> Result<T, TransportError> {
    let waker = Waker::from(Arc::new(TicketWake(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut run = std::pin::pin!(run);
    loop {
        control.check()?;
        match run.as_mut().poll(&mut context) {
            Poll::Ready(value) => return control.check().map(|_| value),
            Poll::Pending => std::thread::park_timeout(Duration::from_millis(10)),
        }
    }
}

pub(super) fn call(
    archive: PathBuf,
    default_storage: PathBuf,
    python: &Path,
    control: &RequestControl,
    tool: &str,
    arguments: &Value,
) -> Result<Option<Value>, TransportError> {
    call_inner(
        archive,
        default_storage,
        python,
        control,
        tool,
        arguments,
        false,
    )
    .map(|(result, _)| result)
}

fn call_inner(
    archive: PathBuf,
    default_storage: PathBuf,
    python: &Path,
    control: &RequestControl,
    tool: &str,
    arguments: &Value,
    stdio_citation_refusal: bool,
) -> Result<(Option<Value>, Option<PublicationGuard>), TransportError> {
    call_inner_with_adapter(
        archive,
        default_storage,
        control,
        tool,
        arguments,
        stdio_citation_refusal,
        || InstalledSdk {
            python,
            control,
            session: None,
            listed: false,
        },
    )
}

// The trusted startup owner supplies the adapter. Public JSON-RPC arguments
// cannot choose it. Native adapters share the very same archive/privacy,
// cancellation and publication fences as the installed SDK compatibility path.
fn call_inner_with_adapter<A: ProviderAdapter>(
    archive: PathBuf,
    default_storage: PathBuf,
    control: &RequestControl,
    tool: &str,
    arguments: &Value,
    stdio_citation_refusal: bool,
    make_adapter: impl FnOnce() -> A,
) -> Result<(Option<Value>, Option<PublicationGuard>), TransportError> {
    control.check()?;
    let inventory: Observer = observe;
    let services = RawRenderServices { inventory };
    let mut owner = SqliteArchiveOwner::new(archive, default_storage, services);
    let prove_revision_refusal = stdio_citation_refusal && tool == "memory_ask";
    if prove_revision_refusal {
        owner = owner.with_revision_refusal();
    }
    let mut adapter = make_adapter();
    let mut result = poll_ticket(
        control,
        configured_provider::call_configured(&mut owner, &mut adapter, tool, arguments),
    )?;
    // Only the configured citation query changes its refusal envelope. The
    // owner proved an exact stale/ahead revision in a fenced initial read;
    // no SDK session was started and no partial sync status is manufactured.
    if prove_revision_refusal
        && owner.refused_revision()
        && result
            .as_ref()
            .and_then(|v| v.pointer("/error/code"))
            .and_then(Value::as_str)
            == Some("archive_error")
    {
        result = Some(serde_json::json!({"error": {
            "code": "unverified_sources",
            "message": "The answer could not be verified against the selected revisions and was withheld."
        }}));
    }
    let successful = result
        .as_ref()
        .is_none_or(|value| value.get("error").is_none());
    if successful {
        owner
            .verify_result_generation()
            .map_err(|_| TransportError::Uncertain)?;
    }
    control.check()?;
    let publication: Option<PublicationGuard> =
        if stdio_citation_refusal && successful && result.is_some() {
            // Transfer the already-verified owner, not a newly opened connection.
            // No SDK session survives adapter completion. The guard is
            // consumed exactly once by the public writer or dropped on refusal.
            let cancelled = control.cancellation_probe();
            Some(Box::new(move || {
                if cancelled() {
                    return Err(TransportError::Uncertain);
                }
                owner
                    .verify_result_generation()
                    .map_err(|_| TransportError::Uncertain)?;
                if cancelled() {
                    return Err(TransportError::Uncertain);
                }
                Ok(())
            }))
        } else {
            None
        };
    Ok((result, publication))
}

// Check the exact configured scope before the typed handshake releases
// stdin. No worker starts here, and the operation repeats the fence.
pub(super) fn admits(archive: &Path, default_storage: &Path, _python: &Path) -> bool {
    use super::configured_provider::ArchiveOwner;
    let observer: Observer = observe;
    let services = RawRenderServices {
        inventory: observer,
    };
    let mut owner =
        SqliteArchiveOwner::new(archive.to_owned(), default_storage.to_owned(), services);
    matches!(owner.snapshot(), Ok(Some(_)))
}

// Installed admission can connect this to the exact-ID typed dispatcher.
// The legacy protocol cannot replay a request once this callback runs.
pub(super) fn handler(
    archive: PathBuf,
    default_storage: PathBuf,
    trusted_python: PathBuf,
) -> Arc<super::typed_transport::configured_dispatch::Handler> {
    Arc::new(move |control, tool, arguments| {
        let (result, publication) = call_inner(
            archive.clone(),
            default_storage.clone(),
            &trusted_python,
            control,
            tool,
            &Value::Object(arguments),
            true,
        )?;
        let result = result.ok_or(TransportError::Uncertain)?;
        Ok(HandlerResult {
            value: super::tool_result(result),
            publication,
        })
    })
}

// Native provider injection is a trusted Rust startup capability, not an
// MCP argument or environment-selected provider. No Python path exists here.
pub(super) fn native_handler<A, F>(
    archive: PathBuf,
    storage: PathBuf,
    make_adapter: F,
) -> Arc<super::typed_transport::configured_dispatch::Handler>
where
    A: ProviderAdapter + 'static,
    F: Fn() -> A + Send + Sync + 'static,
{
    Arc::new(move |control, tool, arguments| {
        let (result, publication) = call_inner_with_adapter(
            archive.clone(),
            storage.clone(),
            control,
            tool,
            &Value::Object(arguments),
            true,
            &make_adapter,
        )?;
        let value = result.ok_or(TransportError::Uncertain)?;
        Ok(HandlerResult {
            value: super::tool_result(value),
            publication,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use memory_rust_catalog::mcp_configured_sdk_transport::{ChildCleanup, RequestTicket};
    use serde_json::json;
    use std::{
        fs,
        os::unix::fs::DirBuilderExt,
        process::Command,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    struct Fake {
        calls: Arc<AtomicUsize>,
        hold: bool,
        entered: Option<PathBuf>,
        quote: Option<&'static str>,
    }
    impl ProviderAdapter for Fake {
        async fn select(&mut self, binding: &Binding) -> Result<(), ProviderError> {
            assert_eq!(binding.notebook_id, "synthetic-e02");
            Ok(())
        }
        async fn list_sources(&mut self) -> Result<Vec<Value>, ProviderError> {
            Ok(vec![json!({"id":"synthetic-source","ready":true})])
        }
        async fn ask(
            &mut self,
            question: &RawOutboundPayload<'_>,
            ids: &[String],
            _: bool,
        ) -> Result<Value, ProviderError> {
            assert_eq!(
                question.content.as_bytes(),
                "password = synthetic-value".as_bytes()
            );
            assert_eq!(ids, ["synthetic-source"]);
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.hold {
                if let Some(path) = &self.entered {
                    fs::write(path, "entered").expect("fake marker");
                }
                std::future::pending::<()>().await;
            }
            Ok(
                json!({"answer":"synthetic response","references":[{"source_id":"synthetic-source","citation_number":1,"cited_text":self.quote.unwrap_or("### CX-0123456789ABCDEF · 0001 · User · Unknown")}]}),
            )
        }
        fn invalidate(&mut self) {
            self.calls.fetch_add(10, Ordering::SeqCst);
        }
        async fn close(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    #[test]
    fn bound_fake_adapter_runs_ticket_without_sdk_child_and_matches_python() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("checkout");
        let python = std::env::var_os("MEMORY_PARITY_PYTHON")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let venv = root.join(".venv/bin/python");
                if venv.is_file() {
                    venv
                } else {
                    "python3".into()
                }
            });
        let dir = Directory(
            std::env::temp_dir().join(format!("memory-mcp-native-fake-{}", std::process::id())),
        );
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir.0)
            .expect("fixture dir");
        let archive = dir.0.join("archive.sqlite");
        let storage = dir.0.join("fake-storage");
        let script = r#"
import asyncio,json,sys,hashlib
from pathlib import Path
from ai_memory.gateway import MemoryApplication, create_server, _tools
from ai_memory.store import Store
home=Path(sys.argv[1])
p,s=home/'archive.sqlite',home/'fake-storage'
s.write_text('{}')
cid='CX-0123456789ABCDEF'; mid='c'*64; seg='SEG-001'; sid='synthetic-source'
heading=f'### {cid} · 0001 · User · Unknown'
def make_fixture(p, policy, body):
    snapshot=f'{heading}\n\n{body}\n\n---\n'.encode()
    digest=hashlib.sha256(snapshot).hexdigest()
    with Store(p) as store:
        store.archive_instance_id()
        store.set_setting('notebook_id','synthetic-e02')
        store.set_setting('storage_path',str(s))
        db=store.connection
        db.execute("INSERT INTO conversations(id,external_id,platform,account,models) VALUES(?,?,?,?,?)",(cid,'synthetic','chatgpt','synthetic','[]'))
        db.execute("INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash) VALUES(?,?,?,?,?,?,?,?)",(mid,cid,'native',1,'user','text',body,'synthetic-hash'))
        db.execute("INSERT INTO segments(id,state,revision,created_at,content_hash,word_count) VALUES(?,?,?,?,?,?)",(seg,'sealed',1,'2026-01-01','synthetic-hash',3))
        db.execute("INSERT INTO segment_messages VALUES(?,?,?)",(seg,mid,0))
        db.execute("INSERT INTO source_map VALUES(?,?,?)",(seg,sid,1))
        db.execute("INSERT INTO outbound_revisions VALUES(?,?,?,?,?)",(seg,1,policy,digest,snapshot))
        db.execute("INSERT INTO source_receipts VALUES(?,?,?,?,?,?,?)",(sid,seg,1,policy,digest,1.0,'ready'))
        db.execute("INSERT INTO registered_sources VALUES(?)",(sid,))
        db.commit()
make_fixture(p, 3, 'synthetic citation evidence')
make_fixture(home/'raw.sqlite', 4, 'synthetic password = fixture-only 🧪é́\r\nEND ж')
class Fake:
    async def list_sources(self): return [{'id':sid,'ready':True}]
    async def ask(self,q,source_ids=None):
        assert q=='password = synthetic-value' and source_ids==[sid]
        return {'answer':'synthetic response','references':[{'source_id':sid,'citation_number':1,'cited_text':heading}]}
    async def close(self): pass
async def oracle():
    app=MemoryApplication(p,Fake())
    server=create_server(p,Fake())
    init=server.create_initialization_options()
    from mcp.types import InitializeResult, LATEST_PROTOCOL_VERSION
    return {'ask':await app.call('memory_ask',{'question':'password = synthetic-value'}),
            'status':await app.call('memory_status',{}),
            'tools':{'tools':[t.model_dump(by_alias=True,exclude_none=True) for t in _tools()]},
            'initialize':InitializeResult(protocolVersion=LATEST_PROTOCOL_VERSION,
                capabilities=init.capabilities, serverInfo={'name':init.server_name,'version':init.server_version},
                instructions=init.instructions).model_dump(by_alias=True,exclude_none=True)}
print(json.dumps(asyncio.run(oracle())))
"#;
        let output = Command::new(python)
            .current_dir(root)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONPATH", root.join("src"))
            .env("HOME", &dir.0)
            .env("XDG_CONFIG_HOME", dir.0.join("config"))
            .env("XDG_DATA_HOME", dir.0.join("data"))
            .env("XDG_CACHE_HOME", dir.0.join("cache"))
            .args(["-c", script])
            .arg(&dir.0)
            .output()
            .expect("Python oracle");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected: Value = serde_json::from_slice(&output.stdout).expect("oracle");
        let _lease = rusqlite::Connection::open(&archive).expect("fixture lease");
        _lease
            .query_row("SELECT count(*) FROM settings", [], |r| r.get::<_, i64>(0))
            .expect("WAL lease");
        let calls = Arc::new(AtomicUsize::new(0));
        for hold in [false, true] {
            let count = calls.clone();
            let archive = archive.clone();
            let storage = storage.clone();
            let mut ticket = RequestTicket::spawn(Duration::from_secs(5), move |control| {
                call_inner_with_adapter(
                    archive,
                    storage,
                    control,
                    "memory_ask",
                    &json!({"question":"password = synthetic-value"}),
                    true,
                    || Fake {
                        calls: count,
                        hold,
                        entered: None,
                        quote: None,
                    },
                )
                .and_then(|(value, guard)| {
                    if let Some(guard) = guard {
                        guard()?;
                    }
                    Ok(value)
                })
            })
            .expect("ticket");
            let start = std::time::Instant::now();
            if hold {
                while calls.load(Ordering::SeqCst) < 2 {
                    assert!(start.elapsed() < Duration::from_secs(4));
                    std::thread::sleep(Duration::from_millis(10));
                }
                ticket.cancel();
                while calls.load(Ordering::SeqCst) < 12 {
                    assert!(start.elapsed() < Duration::from_secs(4));
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(matches!(
                    ticket.try_result(),
                    Some(Err(TransportError::Uncertain))
                ));
                assert_eq!(calls.load(Ordering::SeqCst), 12);
            } else {
                let actual = loop {
                    if let Some(result) = ticket.try_result() {
                        break result.expect("bound call").expect("payload");
                    }
                    assert!(start.elapsed() < Duration::from_secs(6));
                    std::thread::sleep(Duration::from_millis(10));
                };
                assert_eq!(actual, expected["ask"]);
                assert_eq!(actual["answer"], "synthetic response");
                assert_eq!(actual["sources"][0]["message_ids"], json!(["c".repeat(64)]));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
            assert_eq!(ticket.child_cleanup(), ChildCleanup::NotStarted);
        }
        check_native_public_stdio(&dir.0, &expected);

        // A separate synthetic policy-4 publication, never an UPDATE of an old
        // receipt. The legacy database and its original receipt remain intact.
        let raw_archive = dir.0.join("raw.sqlite");
        let raw_lease = rusqlite::Connection::open(&raw_archive).expect("raw fixture lease");
        raw_lease
            .query_row("SELECT count(*) FROM settings", [], |r| r.get::<_, i64>(0))
            .expect("raw WAL lease");
        let raw_quote = "synthetic password = fixture-only 🧪é́\r\nEND ж";
        let raw_calls = Arc::new(AtomicUsize::new(0));
        let count = raw_calls.clone();
        let mut ticket = RequestTicket::spawn(Duration::from_secs(5), move |control| {
            call_inner_with_adapter(
                raw_archive,
                storage,
                control,
                "memory_ask",
                &json!({"question":"password = synthetic-value"}),
                true,
                || Fake {
                    calls: count,
                    hold: false,
                    entered: None,
                    quote: Some(raw_quote),
                },
            )
            .and_then(|(value, guard)| {
                if let Some(guard) = guard {
                    guard()?;
                }
                Ok(value)
            })
        })
        .expect("raw ticket");
        let start = std::time::Instant::now();
        let actual = loop {
            if let Some(result) = ticket.try_result() {
                break result.expect("raw call").expect("payload");
            }
            assert!(start.elapsed() < Duration::from_secs(6));
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut raw_expected = expected["ask"].clone();
        raw_expected["sources"][0]["cited_text"] = json!(raw_quote);
        assert_eq!(actual, raw_expected);
        assert_eq!(raw_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ticket.child_cleanup(), ChildCleanup::NotStarted);
        for (db, policy) in [(&_lease, 3_i64), (&raw_lease, 4_i64)] {
            let pair: (i64,i64) = db.query_row(
                "SELECT r.masking_policy,o.masking_policy FROM source_receipts r JOIN outbound_revisions o USING(segment_id,revision)",
                [], |r| Ok((r.get(0)?,r.get(1)?))).expect("receipt policies");
            assert_eq!(pair, (policy, policy));
        }
    }
    #[test]
    #[ignore = "spawned only by the synthetic public stdio parity test"]
    fn native_stdio_fixture_child() {
        let home =
            PathBuf::from(std::env::var_os("MEMORY_MCP_SYNTHETIC_HOME").expect("fixture only"));
        let calls = Arc::new(AtomicUsize::new(0));
        let marker = home.join("entered");
        let handler = native_handler(
            home.join("archive.sqlite"),
            home.join("fake-storage"),
            move || Fake {
                hold: calls.load(Ordering::SeqCst) == 1,
                calls: calls.clone(),
                entered: Some(marker.clone()),
                quote: None,
            },
        );
        super::super::typed_transport::run_native(handler).expect("native stdio");
    }

    fn check_native_public_stdio(home: &Path, expected: &Value) {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Child, Stdio};
        struct Guard(Child);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Guard(
            Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--ignored",
                    "--exact",
                    "configured_services::tests::native_stdio_fixture_child",
                    "--nocapture",
                ])
                .env_clear()
                .env("MEMORY_MCP_SYNTHETIC_HOME", home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("fixture child"),
        );
        let mut input = child.0.stdin.take().expect("input");
        let output = child.0.stdout.take().expect("output");
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else {
                    break;
                };
                if let Ok(packet) = serde_json::from_str::<Value>(&line) {
                    if tx.send(packet).is_err() {
                        break;
                    }
                }
            }
        });
        let mut send = |packet: Value| {
            writeln!(input, "{}", packet).expect("send");
            input.flush().expect("flush");
        };
        let receive = || {
            rx.recv_timeout(Duration::from_secs(5))
                .expect("public response")
        };
        send(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}),
        );
        assert_eq!(receive()["result"], expected["initialize"]);
        send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
        assert_eq!(receive()["result"], expected["tools"]);
        let call = |id: i64, tool: &str, args: Value| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":args}});
        send(call(3, "memory_status", json!({})));
        let status = receive();
        assert_eq!(status["id"], 3);
        // Each independent inventory observation captures its own wall-clock time.
        // Compare every other field exactly and require valid observed timestamps.
        let normalize_status = |mut value: Value| {
            let rows = value
                .pointer_mut("/last_verified_remote/managed_sources")
                .and_then(Value::as_array_mut)
                .expect("managed sources");
            for row in rows {
                let observed = row
                    .get("verified_at")
                    .and_then(Value::as_f64)
                    .expect("verified observation timestamp");
                assert!(observed.is_finite() && observed > 1.0);
                row["verified_at"] = json!(0);
            }
            value
        };
        assert_eq!(
            normalize_status(status["result"]["structuredContent"].clone()),
            normalize_status(expected["status"].clone())
        );
        send(call(
            4,
            "memory_ask",
            json!({"question":"password = synthetic-value"}),
        ));
        let answer = receive();
        assert_eq!(answer["id"], 4);
        assert_eq!(answer["result"]["structuredContent"], expected["ask"]);
        send(call(
            5,
            "memory_ask",
            json!({"question":"password = synthetic-value"}),
        ));
        let start = std::time::Instant::now();
        while !home.join("entered").is_file() {
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "fake never entered"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":5}}));
        let cancelled = receive();
        assert_eq!(cancelled["id"], 5);
        assert_eq!(cancelled["error"]["message"], "Request cancelled");
        send(json!({"jsonrpc":"2.0","id":6,"method":"ping"}));
        assert_eq!(receive()["id"], 6);
        drop(send);
        drop(input);
        assert!(child.0.wait().expect("child exit").success());
        reader.join().expect("reader");
        assert!(rx.try_recv().is_err(), "unexpected second response");
    }
}
