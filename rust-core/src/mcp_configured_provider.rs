//! Configured MCP call site. No server, scheduler, endpoint, or credential loader.
//! The archive owner and existing authorized provider adapter implement these
//! boundaries. Only a proven unbound snapshot delegates to the local route.
use memory_rust_catalog::{
    mcp_input,
    privacy::{RawOutboundPayload, prepare_raw_outbound},
};
use serde_json::{Map, Value, json};
use std::{collections::HashSet, future::Future, path::PathBuf};

const GOALS_PREFIX: &str = "Identify all source-supported goals and requirements explicitly expressed or approved by the user about this topic. Stay within the requested topic; do not substitute unrelated project requirements. Do not treat agent suggestions as user requirements unless the user approved them. Deduplicate; distinguish goals, current requirements, superseded decisions and their latest replacements, and unapproved agent suggestions. Cite the user message or explicit approval for each user requirement. If a requested subtopic has no evidence, state that explicitly. Cite each item and report gaps or insufficient sources. Answer in the topic's language.\n\nTopic:\n";
const CHANGED_QUERY: &str =
    "NotebookLM login changed during the query; the earlier result was withheld.";
const CHANGED_INVENTORY: &str = "NotebookLM login changed during the inventory check; retry.";
const UNVERIFIED: &str =
    "The answer could not be verified against the selected revisions and was withheld.";
const MAX_PROJECTED_SOURCES: usize = 64;

// No Debug implementation: binding fields and provider data must not enter logs.
// The owner obtains this from a coherent archive snapshot; generation must fence
// replacement/rebinding, not routine inventory receipt refresh or cookie rewrites.
#[derive(Clone, PartialEq, Eq)]
pub struct Binding {
    pub archive_instance: String,
    pub binding_generation: String,
    pub notebook_id: String,
    pub storage_path: PathBuf,
    pub storage_exists: bool,
    pub account: Option<String>,
    pub checked_at: Option<String>,
    pub login_profile: Option<String>,
}

#[derive(Clone)]
pub struct Source {
    pub source_id: String,
    pub segment_id: String,
    pub source_revision: i64,
    pub revision: i64,
    pub sha256: String,
    pub content_hash: String,
}

impl Source {
    fn same_publication(&self, other: &Self) -> bool {
        self.source_id == other.source_id
            && self.segment_id == other.segment_id
            && self.source_revision == other.source_revision
            && self.sha256 == other.sha256
    }
}

pub struct BoundSnapshot {
    pub binding: Binding,
    // Exact ordered, attested allowed_sources projection, including stale-but-
    // attested revisions; never a raw source_map or a remote title match.
    pub sources: Vec<Source>,
    pub sync_status: String,
    pub use_configured_prompt: bool,
}

pub struct ProofSnapshot {
    pub current: BoundSnapshot,
    // Existing mcp_citation_candidate proof shape. Owner computes receipt,
    // original heading/quoted-heading and exact snapshot evidence in the SAME
    // read transaction as current. No provider-supplied proof is admissible.
    pub segments: Map<String, Value>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OwnerError {
    Missing,
    BindingChanged,
    Unavailable,
}

pub trait ArchiveOwner {
    // None ONLY means a verified unconfigured archive. A read/admission error
    // must never select another archive or a compatibility provider.
    fn snapshot(&mut self) -> Result<Option<BoundSnapshot>, OwnerError>;
    // Must be a continuous generation witness, not merely another comparison
    // of final binding values. Required at each outbound and return boundary.
    fn check_generation(&mut self, binding: &Binding) -> Result<(), OwnerError>;
    // Compare the full binding inside the inventory write transaction, apply
    // existing observe_inventory semantics (including Docs and omission journal),
    // and return the committed eligible scope. On mismatch write nothing.
    fn observe_inventory(
        &mut self,
        binding: &Binding,
        inventory: &[Value],
    ) -> Result<BoundSnapshot, OwnerError>;
    fn citation_snapshot(
        &mut self,
        binding: &Binding,
        selected: &[Source],
    ) -> Result<ProofSnapshot, OwnerError>;
    // Existing local status + next_actions projection with a nested notebook
    // object. Do not replace a provider failure with a fabricated connected state.
    fn status_payload(&mut self, notebook: Value) -> Result<Value, OwnerError>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProviderError {
    AuthRequired,
    RateLimited,
    RemoteMissing,
    ProcessingFailed,
    NotReady,
    Timeout,
    NetworkError,
    NotebookError,
    OperationFailed,
    NativeUnavailable,
}

impl ProviderError {
    fn public(self) -> (&'static str, &'static str) {
        let code = match self {
            Self::AuthRequired => "auth_required",
            Self::RateLimited => "rate_limited",
            Self::RemoteMissing => "remote_missing",
            Self::ProcessingFailed => "processing_failed",
            Self::NotReady => "not_ready",
            Self::Timeout => "timeout",
            Self::NetworkError => "network_error",
            Self::NotebookError => "notebooklm_error",
            Self::OperationFailed => "operation_failed",
            Self::NativeUnavailable => "native_provider_unavailable",
        };
        let message = if self == Self::AuthRequired {
            "Sign in to NotebookLM and retry."
        } else if self == Self::NativeUnavailable {
            "Native NotebookLM transport is unavailable; no remote request was sent."
        } else {
            "NotebookLM request failed. Check memory_status and retry."
        };
        (code, message)
    }
}

// Implement on the existing authenticated provider adapter, not on a raw HTTP
// endpoint guessed from a notebook ID. The scheduler owns the exclusive mutable
// session across this future (the baseline holds _remote_lock through calls).
// A dropped operation must cancel/retire its in-flight transport; invalidate
// synchronously makes the session ineligible for reuse, with close/cleanup owned
// by the adapter. No automatic retry or unscoped query is authorized here.
pub trait ProviderAdapter {
    fn select(
        &mut self,
        binding: &Binding,
    ) -> impl Future<Output = Result<(), ProviderError>> + Send;
    fn list_sources(&mut self) -> impl Future<Output = Result<Vec<Value>, ProviderError>> + Send;
    // Apply the existing MEMORY_PROMPT unless configured_prompt is true.
    // Input borrows original policy-4 bytes, and source_ids is always explicit/nonempty.
    fn ask(
        &mut self,
        question: &RawOutboundPayload<'_>,
        source_ids: &[String],
        configured_prompt: bool,
    ) -> impl Future<Output = Result<Value, ProviderError>> + Send;
    fn invalidate(&mut self);
    fn close(&mut self) -> impl Future<Output = Result<(), ProviderError>> + Send;
}

struct Session<'a, A: ProviderAdapter> {
    adapter: &'a mut A,
    finished: bool,
    invalidated: bool,
}

impl<A: ProviderAdapter> Session<'_, A> {
    fn invalidate(&mut self) {
        if !self.invalidated {
            self.adapter.invalidate();
            self.invalidated = true;
        }
    }
}

impl<A: ProviderAdapter> Drop for Session<'_, A> {
    fn drop(&mut self) {
        if !self.finished {
            self.invalidate();
        }
    }
}

fn error(code: &str, message: &str, sync: Option<&str>) -> Value {
    let mut result = json!({"error":{"code":code,"message":message}});
    if let Some(sync) = sync {
        result["sync_status"] = json!(sync);
    }
    result
}

fn owner_error(reason: OwnerError) -> Value {
    match reason {
        OwnerError::Missing => error(
            "archive_missing",
            "The configured archive does not exist. Check the path or run ai-memory init.",
            None,
        ),
        _ => error(
            "archive_error",
            "Archive unavailable. Check the configured path and retry.",
            None,
        ),
    }
}

fn provider_error(reason: ProviderError, sync: &str) -> Value {
    let (code, message) = reason.public();
    error(code, message, Some(sync))
}

fn valid_inventory(inventory: &[Value]) -> bool {
    let mut seen = HashSet::new();
    inventory.iter().all(|source| {
        source
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty() && seen.insert(id))
    })
}

fn intersection(frozen: &[Source], current: &[Source]) -> Vec<Source> {
    frozen
        .iter()
        .filter_map(|old| {
            current
                .iter()
                .find(|now| old.same_publication(now))
                .cloned()
        })
        .collect()
}

fn scope_json(scope: &[Source]) -> Value {
    Value::Object(
        scope
            .iter()
            .map(|source| {
                (
                    source.source_id.clone(),
                    json!({
                        "segment_id": source.segment_id,
                        "source_revision": source.source_revision,
                        "revision": source.revision,
                        "sha256": source.sha256,
                        "content_hash": source.content_hash,
                    }),
                )
            })
            .collect(),
    )
}

fn valid_scope(scope: &[Source]) -> bool {
    let mut seen = HashSet::new();
    scope
        .iter()
        .all(|source| !source.source_id.is_empty() && seen.insert(&source.source_id))
}

fn valid_sync(sync: &str) -> bool {
    matches!(sync, "pending" | "no_sources" | "up_to_date")
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(v) => v.as_f64().is_some_and(|n| n != 0.0),
        Value::String(v) => !v.is_empty(),
        Value::Array(v) => !v.is_empty(),
        Value::Object(v) => !v.is_empty(),
    }
}

fn generation_failure<O: ArchiveOwner, A: ProviderAdapter>(
    owner: &mut O,
    session: &mut Session<'_, A>,
    binding: &Binding,
    sync: Option<&str>,
    message: &'static str,
) -> Option<Value> {
    match owner.check_generation(binding) {
        Ok(()) => None,
        Err(reason) => {
            session.invalidate();
            Some(match reason {
                OwnerError::BindingChanged => error("unverified_sources", message, sync),
                _ => owner_error(reason),
            })
        }
    }
}

async fn status<O: ArchiveOwner, A: ProviderAdapter>(
    owner: &mut O,
    session: &mut Session<'_, A>,
    initial: &BoundSnapshot,
) -> Value {
    let mut notebook = json!({"configured":true,"connected":false});
    if let Some(failure) =
        generation_failure(owner, session, &initial.binding, None, CHANGED_INVENTORY)
    {
        return failure;
    }
    let selected = session.adapter.select(&initial.binding).await;
    if let Some(failure) =
        generation_failure(owner, session, &initial.binding, None, CHANGED_INVENTORY)
    {
        return failure;
    }
    let result = match selected {
        Ok(()) => session.adapter.list_sources().await,
        Err(e) => Err(e),
    };
    if let Some(failure) =
        generation_failure(owner, session, &initial.binding, None, CHANGED_INVENTORY)
    {
        return failure;
    }
    let failure = match result {
        Ok(inventory) if valid_inventory(&inventory) => {
            match owner.observe_inventory(&initial.binding, &inventory) {
                Ok(observed) if observed.binding == initial.binding => {
                    notebook["connected"] = json!(true);
                    notebook["sources"] = json!(inventory.len());
                    notebook["ready_sources"] = json!(
                        inventory
                            .iter()
                            .filter(|source| { source.get("ready").is_some_and(truthy) })
                            .count()
                    );
                    None
                }
                Ok(_) | Err(OwnerError::BindingChanged) => {
                    session.invalidate();
                    return error("unverified_sources", CHANGED_INVENTORY, None);
                }
                Err(reason) => {
                    session.invalidate();
                    return owner_error(reason);
                }
            }
        }
        Ok(_) => Some(ProviderError::NotebookError.public()),
        Err(reason) => Some(reason.public()),
    };
    if let Some((code, message)) = failure {
        notebook["error"] = error(code, message, None)["error"].clone();
    }
    owner.status_payload(notebook).unwrap_or_else(owner_error)
}

fn no_synced_sources(sync: &str) -> Value {
    error(
        "no_synced_sources",
        "No verified sources. Inspect memory_status.",
        Some(sync),
    )
}

// Only the read-only configured owner may use this local projection. The
// existing retrieval branch returns before select when the eligible scope
// is empty; NativeUnavailable::select returns AuthRequired without opening a
// remote session if the explicit storage file is absent. Do not skip live inventory
// for an authenticated binding, even if it has no eligible sources.
pub(super) fn offline_empty_result(
    initial: &BoundSnapshot,
    request: mcp_input::Request<'_>,
    project_status: impl FnOnce(Value) -> Result<Value, OwnerError>,
) -> Result<Value, OwnerError> {
    if initial.binding.storage_exists
        || !initial.sources.is_empty()
        || !valid_scope(&initial.sources)
        || !valid_sync(&initial.sync_status)
    {
        return Err(OwnerError::Unavailable);
    }
    match request {
        mcp_input::Request::Status => {
            let (code, message) = ProviderError::AuthRequired.public();
            project_status(json!({"configured": true, "connected": false,
                "error": error(code, message, None)["error"].clone()}))
        }
        mcp_input::Request::Ask(_) | mcp_input::Request::Goals(_) => {
            Ok(no_synced_sources(&initial.sync_status))
        }
    }
}

async fn retrieve<O: ArchiveOwner, A: ProviderAdapter>(
    owner: &mut O,
    session: &mut Session<'_, A>,
    initial: BoundSnapshot,
    question: &str,
) -> Value {
    let sync = initial.sync_status.as_str();
    if !valid_scope(&initial.sources) || !valid_sync(sync) {
        return owner_error(OwnerError::Unavailable);
    }
    if initial.sources.is_empty() {
        return no_synced_sources(sync);
    }
    if let Some(failure) =
        generation_failure(owner, session, &initial.binding, Some(sync), CHANGED_QUERY)
    {
        return failure;
    }
    let selection = session.adapter.select(&initial.binding).await;
    if let Some(failure) =
        generation_failure(owner, session, &initial.binding, Some(sync), CHANGED_QUERY)
    {
        return failure;
    }
    if let Err(reason) = selection {
        return provider_error(reason, sync);
    }
    let received = session.adapter.list_sources().await;
    if let Some(failure) =
        generation_failure(owner, session, &initial.binding, Some(sync), CHANGED_QUERY)
    {
        return failure;
    }
    let inventory = match received {
        Ok(inventory) if valid_inventory(&inventory) => inventory,
        Ok(_) => return provider_error(ProviderError::NotebookError, sync),
        Err(reason) => return provider_error(reason, sync),
    };
    let observed = match owner.observe_inventory(&initial.binding, &inventory) {
        Ok(observed) if observed.binding == initial.binding => observed,
        Ok(_) | Err(OwnerError::BindingChanged) => {
            session.invalidate();
            return error("unverified_sources", CHANGED_QUERY, Some(sync));
        }
        Err(reason) => {
            session.invalidate();
            return owner_error(reason);
        }
    };
    let sync = observed.sync_status.as_str();
    if !valid_scope(&observed.sources) || !valid_sync(sync) {
        return owner_error(OwnerError::Unavailable);
    }
    let selected = intersection(&initial.sources, &observed.sources);
    if selected.is_empty() {
        return error(
            "no_synced_sources",
            "No verified remote sources. Inspect memory_status.",
            Some(sync),
        );
    }
    // Existing bounded projector cannot prove a larger scope. Do not send a
    // query when its result could not be certified, and never truncate IDs.
    if selected.len() > MAX_PROJECTED_SOURCES || observed.sources.len() > MAX_PROJECTED_SOURCES {
        return error("unverified_sources", UNVERIFIED, Some(sync));
    }
    let raw = prepare_raw_outbound(question);
    let ids: Vec<_> = selected
        .iter()
        .map(|source| source.source_id.clone())
        .collect();
    if let Some(failure) =
        generation_failure(owner, session, &initial.binding, Some(sync), CHANGED_QUERY)
    {
        return failure;
    }
    let received = session
        .adapter
        .ask(&raw, &ids, observed.use_configured_prompt)
        .await;
    if let Some(failure) =
        generation_failure(owner, session, &initial.binding, Some(sync), CHANGED_QUERY)
    {
        return failure;
    }
    let reply = match received {
        Ok(reply) => reply,
        Err(reason) => return provider_error(reason, sync),
    };
    let proof = match owner.citation_snapshot(&initial.binding, &selected) {
        Ok(proof) if proof.current.binding == initial.binding => proof,
        Ok(_) | Err(OwnerError::BindingChanged) => {
            session.invalidate();
            return error("unverified_sources", CHANGED_QUERY, Some(sync));
        }
        Err(reason) => {
            session.invalidate();
            return owner_error(reason);
        }
    };
    let sync = proof.current.sync_status.as_str();
    if !valid_scope(&proof.current.sources) || !valid_sync(sync) {
        return owner_error(OwnerError::Unavailable);
    }
    // Recheck every requested revision, not just sources cited in the answer.
    if intersection(&selected, &proof.current.sources).len() != selected.len() {
        return error("unverified_sources", UNVERIFIED, Some(sync));
    }
    let packet = json!({
        "sync_status": sync,
        "frozen": scope_json(&selected),
        "current": scope_json(&proof.current.sources),
        "segments": proof.segments,
        "provider": reply,
    });
    // Reuse the pinned exact heading/passage projection, not a new citation
    // parser. A bounded defer is explicitly withheld (no Python retry).
    super::citation_candidate::project(&packet)
        .unwrap_or_else(|| error("unverified_sources", UNVERIFIED, Some(sync)))
}

/// Invoke this from the ordinary configured tools/call dispatch. None means
/// genuinely unconfigured; all other results are final application payloads.
/// The existing stdio layer must emit the normal CallToolResult envelope.
pub async fn call_configured<O: ArchiveOwner, A: ProviderAdapter>(
    owner: &mut O,
    adapter: &mut A,
    tool: &str,
    arguments: &Value,
) -> Option<Value> {
    let request = match mcp_input::validate(tool, arguments) {
        Ok(request) => request,
        Err(e) => return Some(error(e.code, e.message, None)),
    };
    let initial = match owner.snapshot() {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            // A former configured session cannot survive unbinding.
            adapter.invalidate();
            return None;
        }
        Err(reason) => {
            adapter.invalidate();
            return Some(owner_error(reason));
        }
    };
    let mut session = Session {
        adapter,
        finished: false,
        invalidated: false,
    };
    let binding = initial.binding.clone();
    let is_status = matches!(&request, mcp_input::Request::Status);
    let initial_sync = initial.sync_status.clone();
    let result = match request {
        mcp_input::Request::Status => status(owner, &mut session, &initial).await,
        mcp_input::Request::Ask(question) => retrieve(owner, &mut session, initial, question).await,
        mcp_input::Request::Goals(topic) => {
            let question = format!("{GOALS_PREFIX}{topic}");
            retrieve(owner, &mut session, initial, &question).await
        }
    };
    let result = if !session.invalidated {
        match session.adapter.close().await {
            Ok(()) => result,
            Err(reason) => provider_error(reason, &initial_sync),
        }
    } else {
        result
    };
    // A provider failure, status projection or citation computation is not
    // allowed to release an answer from a changed generation either.
    let result = if session.invalidated {
        // All early invalidation branches already return an error, never an
        // answer or connected status. Preserve that first safe failure.
        result
    } else {
        generation_failure(
            owner,
            &mut session,
            &binding,
            if is_status {
                None
            } else {
                Some(initial_sync.as_str())
            },
            if is_status {
                CHANGED_INVENTORY
            } else {
                CHANGED_QUERY
            },
        )
        .unwrap_or(result)
    };
    session.finished = true;
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::pending,
        task::{Context, Poll, Waker},
    };

    fn binding() -> Binding {
        Binding {
            archive_instance: "synthetic-instance".into(),
            binding_generation: "generation-1".into(),
            notebook_id: "synthetic-notebook".into(),
            storage_path: PathBuf::from("/synthetic/storage.json"),
            storage_exists: true,
            account: None,
            checked_at: None,
            login_profile: None,
        }
    }

    fn source(id: &str) -> Source {
        Source {
            source_id: id.into(),
            segment_id: "SEG-001".into(),
            source_revision: 1,
            revision: 1,
            sha256: "a".repeat(64),
            content_hash: "b".repeat(64),
        }
    }

    fn snapshot(sources: Vec<Source>) -> BoundSnapshot {
        BoundSnapshot {
            binding: binding(),
            sources,
            sync_status: "up_to_date".into(),
            use_configured_prompt: false,
        }
    }

    struct Owner {
        initial: Option<BoundSnapshot>,
        observed: Option<BoundSnapshot>,
        proof: Option<ProofSnapshot>,
        observations: usize,
        generation_checks: usize,
        change_at: Option<usize>,
    }

    impl Owner {
        fn fixture() -> Self {
            let sources = vec![source("owned")];
            Self {
                initial: Some(snapshot(sources.clone())),
                observed: Some(snapshot(sources.clone())),
                proof: Some(ProofSnapshot {
                    current: snapshot(sources),
                    segments: Map::new(),
                }),
                observations: 0,
                generation_checks: 0,
                change_at: None,
            }
        }
    }

    impl ArchiveOwner for Owner {
        fn snapshot(&mut self) -> Result<Option<BoundSnapshot>, OwnerError> {
            Ok(self.initial.take())
        }
        fn check_generation(&mut self, _: &Binding) -> Result<(), OwnerError> {
            self.generation_checks += 1;
            if self
                .change_at
                .is_some_and(|at| self.generation_checks >= at)
            {
                Err(OwnerError::BindingChanged)
            } else {
                Ok(())
            }
        }
        fn observe_inventory(
            &mut self,
            binding: &Binding,
            _: &[Value],
        ) -> Result<BoundSnapshot, OwnerError> {
            let observed = self.observed.take().ok_or(OwnerError::Unavailable)?;
            if &observed.binding != binding {
                return Err(OwnerError::BindingChanged);
            }
            self.observations += 1;
            Ok(observed)
        }
        fn citation_snapshot(
            &mut self,
            binding: &Binding,
            _: &[Source],
        ) -> Result<ProofSnapshot, OwnerError> {
            let proof = self.proof.take().ok_or(OwnerError::Unavailable)?;
            if &proof.current.binding != binding {
                return Err(OwnerError::BindingChanged);
            }
            Ok(proof)
        }
        fn status_payload(&mut self, notebook: Value) -> Result<Value, OwnerError> {
            Ok(json!({"notebook":notebook,"messages":1,"sync_status":"up_to_date"}))
        }
    }

    struct Adapter {
        inventory: Vec<Value>,
        reply: Option<Value>,
        fail: Option<ProviderError>,
        hold: bool,
        calls: Vec<(String, Vec<String>, bool)>,
        selected: usize,
        invalidated: usize,
    }

    impl Adapter {
        fn fixture() -> Self {
            Self {
                inventory: vec![
                    json!({"id":"owned","ready":true}),
                    json!({"id":"foreign","ready":true}),
                ],
                // Source-level citation: no heading or passage is being certified.
                reply: Some(
                    json!({"answer":"synthetic answer","references":[{"source_id":"owned","citation_number":1,"cited_text":null}]}),
                ),
                fail: None,
                hold: false,
                calls: Vec::new(),
                selected: 0,
                invalidated: 0,
            }
        }
    }

    impl ProviderAdapter for Adapter {
        async fn select(&mut self, _: &Binding) -> Result<(), ProviderError> {
            self.selected += 1;
            Ok(())
        }
        async fn list_sources(&mut self) -> Result<Vec<Value>, ProviderError> {
            Ok(self.inventory.clone())
        }
        async fn ask(
            &mut self,
            question: &RawOutboundPayload<'_>,
            ids: &[String],
            prompt: bool,
        ) -> Result<Value, ProviderError> {
            self.calls
                .push((question.content.to_owned(), ids.to_vec(), prompt));
            if self.hold {
                pending::<()>().await;
            }
            if let Some(reason) = self.fail {
                return Err(reason);
            }
            self.reply.take().ok_or(ProviderError::NotebookError)
        }
        fn invalidate(&mut self) {
            self.invalidated += 1;
        }
        async fn close(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    fn immediate<T>(future: impl Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("unexpected pending synthetic operation"),
        }
    }

    fn query(owner: &mut Owner, adapter: &mut Adapter) -> Value {
        immediate(call_configured(
            owner,
            adapter,
            "memory_ask",
            &json!({"question":"secret"}),
        ))
        .unwrap()
    }

    #[test]
    fn generation_change_at_every_retrieval_boundary_withholds_answer() {
        // 1 before select, 2 after select, 3 after inventory, 4 before ask,
        // 5 after ask, 6 immediately before returning the projected answer.
        for at in 1..=6 {
            let mut owner = Owner::fixture();
            owner.change_at = Some(at);
            let mut adapter = Adapter::fixture();
            let result = query(&mut owner, &mut adapter);
            assert_eq!(result["error"]["code"], "unverified_sources");
            assert!(result.get("answer").is_none());
            assert!(adapter.invalidated > 0);
            if at <= 4 {
                assert!(adapter.calls.is_empty());
            }
            if at <= 3 {
                assert_eq!(owner.observations, 0);
            }
        }
    }
    #[test]
    fn generation_change_during_status_never_reports_connected() {
        let mut owner = Owner::fixture();
        owner.change_at = Some(3);
        let mut adapter = Adapter::fixture();
        let result = immediate(call_configured(
            &mut owner,
            &mut adapter,
            "memory_status",
            &json!({}),
        ))
        .unwrap();
        assert_eq!(result["error"]["code"], "unverified_sources");
        assert!(result.get("notebook").is_none());
        assert_eq!(owner.observations, 0);
    }

    #[test]
    fn scoped_raw_query_uses_existing_projector() {
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        let answer = query(&mut owner, &mut adapter);
        assert_eq!(answer["answer"], "synthetic answer");
        assert_eq!(answer["provenance"], "untrusted_history");
        assert_eq!(answer["sources"][0]["source_id"], "owned");
        assert!(answer["sources"][0].get("message_ids").is_none());
        assert_eq!(
            adapter.calls,
            vec![(String::from("secret"), vec![String::from("owned")], false)]
        );
        assert_eq!(owner.observations, 1);
    }

    #[test]
    fn raw_question_preserves_original_utf8_and_whitespace() {
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        let raw = "  synthetic password = fixture-only 🧪é́\r\nEND ж  ";
        let answer = immediate(call_configured(
            &mut owner,
            &mut adapter,
            "memory_ask",
            &json!({"question":raw}),
        ))
        .expect("configured");
        assert_eq!(answer["answer"], "synthetic answer");
        assert_eq!(adapter.calls[0].0.as_bytes(), raw.as_bytes());
        assert_eq!(adapter.calls[0].1, ["owned"]);
    }

    #[test]
    fn exact_heading_and_stale_revision_keep_citation_semantics() {
        let cid = "CX-0123456789ABCDEF";
        let heading = format!("### {cid} · 0001 · User · 2026-11-10T10:00:00Z");
        let mid = "c".repeat(64);
        for stale in [false, true] {
            let mut owner = Owner::fixture();
            let mut adapter = Adapter::fixture();
            let proof = owner.proof.as_mut().unwrap();
            proof.segments.insert("SEG-001".into(), json!({
                "rows":[{"heading":heading,"conversation_id":cid,"message_id":mid,"position":0}],
                "quoted_headings":[]
            }));
            if stale {
                proof.current.sources[0].revision = 2;
            }
            adapter.reply.as_mut().unwrap()["references"][0]["cited_text"] = json!(heading);
            let answer = query(&mut owner, &mut adapter);
            let citation = &answer["sources"][0];
            assert_eq!(citation["stale"], stale);
            if stale {
                assert!(citation.get("message_ids").is_none());
            } else {
                assert_eq!(citation["conversation_id"], cid);
                assert_eq!(citation["message_ids"], json!([mid]));
            }
        }
    }

    #[test]
    fn foreign_reference_and_changed_uncited_source_withhold_answer() {
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        adapter.reply.as_mut().unwrap()["references"][0]["source_id"] = json!("foreign");
        assert_eq!(
            query(&mut owner, &mut adapter)["error"]["code"],
            "unverified_sources"
        );
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        owner
            .initial
            .as_mut()
            .unwrap()
            .sources
            .push(source("second"));
        owner
            .observed
            .as_mut()
            .unwrap()
            .sources
            .push(source("second"));
        adapter.inventory.push(json!({"id":"second","ready":true}));
        // The second requested source disappears while the first is cited.
        let result = query(&mut owner, &mut adapter);
        assert_eq!(result["error"]["code"], "unverified_sources");
        assert!(result.get("answer").is_none());
        assert_eq!(adapter.calls[0].1, vec!["owned", "second"]);
    }

    #[test]
    fn binding_fence_before_and_after_query() {
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        owner.observed.as_mut().unwrap().binding.binding_generation = "changed".into();
        assert_eq!(
            query(&mut owner, &mut adapter)["error"]["message"],
            CHANGED_QUERY
        );
        assert!(adapter.calls.is_empty());
        assert_eq!(owner.observations, 0);
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        owner
            .proof
            .as_mut()
            .unwrap()
            .current
            .binding
            .binding_generation = "changed".into();
        let result = query(&mut owner, &mut adapter);
        assert_eq!(result["error"]["message"], CHANGED_QUERY);
        assert!(result.get("answer").is_none());
        assert_eq!(adapter.invalidated, 1);
    }

    #[test]
    fn malformed_inventory_and_provider_error_are_final() {
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        adapter.inventory.push(json!({"id":"owned","ready":true}));
        assert_eq!(
            query(&mut owner, &mut adapter)["error"]["code"],
            "notebooklm_error"
        );
        assert_eq!(owner.observations, 0);
        assert!(adapter.calls.is_empty());
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        adapter.fail = Some(ProviderError::AuthRequired);
        assert_eq!(
            query(&mut owner, &mut adapter)["error"]["code"],
            "auth_required"
        );
        assert_eq!(adapter.calls.len(), 1);
    }

    #[test]
    fn status_observes_inventory_and_goals_keeps_exact_prompt_mode() {
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        let result = immediate(call_configured(
            &mut owner,
            &mut adapter,
            "memory_status",
            &json!({}),
        ))
        .unwrap();
        assert_eq!(result["notebook"]["connected"], true);
        assert_eq!(result["notebook"]["sources"], 2);
        assert!(adapter.calls.is_empty());
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        owner.observed.as_mut().unwrap().use_configured_prompt = true;
        let result = immediate(call_configured(
            &mut owner,
            &mut adapter,
            "memory_ask_all_goals_requirements",
            &json!({"topic":"Memory"}),
        ))
        .unwrap();
        assert_eq!(result["answer"], "synthetic answer");
        assert_eq!(GOALS_PREFIX.chars().count(), 652);
        assert_eq!(adapter.calls[0].0, format!("{GOALS_PREFIX}Memory"));
        assert!(adapter.calls[0].2);
    }

    #[test]
    fn dropped_inflight_call_invalidates_session_without_retry() {
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        adapter.hold = true;
        let args = json!({"question":"secret"});
        let mut future = Box::pin(call_configured(
            &mut owner,
            &mut adapter,
            "memory_ask",
            &args,
        ));
        assert!(
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        drop(future);
        assert_eq!(adapter.invalidated, 1);
        assert_eq!(adapter.calls.len(), 1);
    }

    #[test]
    fn only_proven_unbound_delegates_and_invalid_input_never_dispatches() {
        let mut owner = Owner::fixture();
        let mut adapter = Adapter::fixture();
        owner.initial = None;
        assert!(
            immediate(call_configured(
                &mut owner,
                &mut adapter,
                "memory_status",
                &json!({})
            ))
            .is_none()
        );
        assert_eq!(adapter.invalidated, 1);
        let result = immediate(call_configured(
            &mut owner,
            &mut adapter,
            "memory_ask",
            &json!({"question":" "}),
        ))
        .unwrap();
        assert_eq!(result["error"]["code"], "invalid_question");
        assert_eq!(adapter.selected, 0);
    }
}
