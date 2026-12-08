//! Services for a configured MCP ticket; never called on the framing reader.
use super::{
    typed_transport::configured_dispatch::{HandlerResult, PublicationGuard},
    configured_archive_owner::{PinnedRenderServices, SqliteArchiveOwner},
    configured_policy3_services::{self, LocalPolicy3Services, Policy3Cancellation},
    configured_provider::{self, Binding, OwnerError, ProviderAdapter, ProviderError},
};
use memory_rust_catalog::{
    mcp_configured_inventory,
    mcp_configured_sdk_transport::{RequestControl, SdkTransport, TransportError},
    render::MaskedText,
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
    oracle: Policy3Cancellation,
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
        question: &MaskedText,
        ids: &[String],
        custom: bool,
    ) -> Result<Value, ProviderError> {
        if !self.oracle.healthy() {
            return Err(ProviderError::OperationFailed);
        }
        self.control.check().map_err(provider_error)?;
        self.session
            .take()
            .ok_or(ProviderError::OperationFailed)?
            .ask(question.as_str(), ids, custom)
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
    call_inner(archive, default_storage, python, control, tool, arguments, false).map(|(result, _)| result)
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
    control.check()?;
    let inventory: Observer = observe;
    let (services, mut policy): (PinnedRenderServices<Observer, LocalPolicy3Services>, _) =
        configured_policy3_services::pinned_services(inventory, python)
            .map_err(|_| TransportError::Uncertain)?;
    let request = policy
        .begin_request_with(control.cancellation_probe())
        .map_err(|_| TransportError::Uncertain)?;
    let mut owner = SqliteArchiveOwner::new(archive, default_storage, services);
    let prove_revision_refusal = stdio_citation_refusal && tool == "memory_ask";
    if prove_revision_refusal {
        owner = owner.with_revision_refusal();
    }
    let mut sdk = InstalledSdk {
        python,
        control,
        oracle: request.cancellation(),
        session: None,
        listed: false,
    };
    let mut result = poll_ticket(
        control,
        configured_provider::call_configured(&mut owner, &mut sdk, tool, arguments),
    )?;
    request.finish().map_err(|_| TransportError::Uncertain)?;
    // Only the configured citation query changes its refusal envelope. The
    // owner proved an exact stale/ahead revision in a fenced initial read;
    // no SDK session was started and no partial sync status is manufactured.
    if prove_revision_refusal && owner.refused_revision()
        && result.as_ref().and_then(|v| v.pointer("/error/code")).and_then(Value::as_str) == Some("archive_error")
    {
        result = Some(serde_json::json!({"error": {
            "code": "unverified_sources",
            "message": "The answer could not be verified against the selected revisions and was withheld."
        }}));
    }
    let successful = result.as_ref().is_none_or(|value| value.get("error").is_none());
    if successful {
        owner
            .verify_result_generation()
            .map_err(|_| TransportError::Uncertain)?;
    }
    control.check()?;
    let publication: Option<PublicationGuard> = if stdio_citation_refusal && successful && result.is_some() {
        // Transfer the already-verified owner, not a newly opened connection.
        // No SDK or privacy worker survives request.finish(). The guard is
        // consumed exactly once by the public writer or dropped on refusal.
        let cancelled = control.cancellation_probe();
        Some(Box::new(move || {
            if cancelled() { return Err(TransportError::Uncertain); }
            owner.verify_result_generation().map_err(|_| TransportError::Uncertain)?;
            if cancelled() { return Err(TransportError::Uncertain); }
            Ok(())
        }))
    } else { None };
    Ok((result, publication))
}

// Check the exact configured scope before the typed handshake releases
// stdin. No worker starts here, and the operation repeats the fence.
pub(super) fn admits(archive: &Path, default_storage: &Path, python: &Path) -> bool {
    use super::configured_provider::ArchiveOwner;
    let observer: Observer = observe;
    let Ok((services, _)) = configured_policy3_services::pinned_services(observer, python) else {
        return false;
    };
    let mut owner = SqliteArchiveOwner::new(archive.to_owned(), default_storage.to_owned(), services);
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
        Ok(HandlerResult { value: super::tool_result(result), publication })
    })
}
