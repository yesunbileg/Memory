//! Single-flight configured MCP dispatch. The typed frontend owns public IDs
//! and the output commit point; the installed handler owns all policy and
//! must return a complete, verified MCP CallToolResult (not an SDK answer).
use super::{
    Admission, MAX_LARGE_RESULT, PublicId, PublicResult, cancelled_reply, public_id, send,
    tool_failure,
};
use memory_rust_catalog::mcp_configured_sdk_transport::{
    ChildCleanup, RequestControl, RequestTicket, TransportError,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, value::RawValue};
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

// Chosen by the trusted startup owner, never by a public method or argument.
// No archive/provider operation occurs on the framing reader.
pub(crate) type PublicationGuard = Box<dyn FnOnce() -> Result<(), TransportError> + Send + 'static>;

pub(crate) struct HandlerResult {
    pub(crate) value: Value,
    // Successful archive-bearing responses retain the original request's
    // generation witness until the existing stdout writer commits delivery.
    pub(crate) publication: Option<PublicationGuard>,
}

pub(crate) type Handler = dyn Fn(&RequestControl, &str, Map<String, Value>) -> Result<HandlerResult, TransportError>
    + Send
    + Sync
    + 'static;

pub(super) const TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const POLL: Duration = Duration::from_millis(10);

pub(super) fn handles(name: &str) -> bool {
    matches!(
        name,
        "memory_status" | "memory_ask" | "memory_ask_all_goals_requirements"
    )
}

// The public reader uses its original exact-ID parser. Reject ambiguous
// duplicate cancellation fields and require a real notification (no id key,
// including null). Unknown metadata is ignored, not forwarded to the worker.
fn present<'de, D: Deserializer<'de>>(de: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(de)?;
    Ok(true)
}
#[derive(Deserialize)]
struct Cancellation<'a> {
    jsonrpc: String,
    method: String,
    #[serde(default, deserialize_with = "present")]
    id: bool,
    #[serde(borrow)]
    params: &'a RawValue,
}
#[derive(Deserialize)]
struct CancelParams<'a> {
    #[serde(rename = "requestId", borrow)]
    request_id: &'a RawValue,
    #[serde(rename = "reason")]
    _reason: Option<String>,
    #[serde(rename = "_meta", borrow)]
    meta: Option<&'a RawValue>,
}
pub(super) fn cancellation_target(frame: &[u8]) -> Result<Option<PublicId>, ()> {
    let Ok(envelope) = serde_json::from_slice::<Cancellation<'_>>(frame) else {
        return Ok(None);
    };
    if envelope.id || envelope.jsonrpc != "2.0" || envelope.method != "notifications/cancelled" {
        return Ok(None);
    }
    let Ok(params) = serde_json::from_str::<CancelParams<'_>>(envelope.params.get()) else {
        return Ok(None);
    };
    if params.meta.is_some_and(|raw| !raw.get().starts_with('{')) {
        return Ok(None);
    }
    public_id(Some(&params.request_id))
}

// Keep the worker lease even after RequestTicket exposes a terminal timeout.
// A cancelled worker may still be leaving a local fence or claiming its child.
struct Completion(Arc<AtomicBool>);
impl Drop for Completion {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Pending,
    Emitting,
    Emitted,
}

struct Slot {
    id: PublicId,
    ticket: RequestTicket<Prepared>,
    worker_done: Arc<AtomicBool>,
    phase: Phase,
    cancelled: bool,
}

impl Slot {
    fn settled(&self) -> bool {
        self.worker_done.load(Ordering::Acquire)
            && matches!(
                self.ticket.child_cleanup(),
                ChildCleanup::NotStarted | ChildCleanup::Complete
            )
    }
}

#[derive(Default)]
pub(super) struct Dispatch {
    slot: Option<Slot>,
}

impl Dispatch {
    pub(super) fn retire(&mut self) {
        if self
            .slot
            .as_ref()
            .is_some_and(|slot| slot.phase == Phase::Emitted && slot.settled())
        {
            self.slot = None;
        }
    }

    // The public ID lives only until its terminal response is written.
    // The single-flight worker lease may outlive that response during cleanup.
    pub(super) fn owns(&self, id: &PublicId) -> bool {
        self.slot
            .as_ref()
            .is_some_and(|slot| slot.id == *id && slot.phase != Phase::Emitted)
    }

    pub(super) fn emitting(&self) -> bool {
        self.slot
            .as_ref()
            .is_some_and(|slot| slot.phase == Phase::Emitting)
    }

    pub(super) fn settled(&self) -> bool {
        self.slot.as_ref().is_none_or(Slot::settled)
    }

    pub(super) fn admit(
        &mut self,
        id: &PublicId,
        handler: Arc<Handler>,
        name: String,
        arguments: Map<String, Value>,
        timeout: Duration,
    ) -> Admission {
        self.retire();
        if self.owns(id) {
            return Admission::Invalid;
        }
        if self.slot.is_some() {
            return Admission::Full;
        }
        let worker_done = Arc::new(AtomicBool::new(false));
        // Capture the guard before spawning, so it also drops if the ticket
        // never invokes the closure (cancelled before startup or spawn failure).
        let completion = Completion(Arc::clone(&worker_done));
        let ticket = RequestTicket::spawn(timeout, move |control| {
            let _completion = completion;
            control.check()?;
            let result = handler(control, &name, arguments)?;
            control.check()?;
            Ok(prepare(result))
        });
        let Ok(ticket) = ticket else {
            return Admission::Full;
        };
        self.slot = Some(Slot {
            id: id.clone(),
            ticket,
            worker_done,
            phase: Phase::Pending,
            cancelled: false,
        });
        Admission::Accepted
    }

    // Called under the same frontend lock as admission and emission. A
    // matching notification consumes no provider/legacy RPC and never joins.
    // Once the writer claims emission, cancellation is too late, matching the
    // existing typed frontend's commit point. Still reserve the exact ID.
    pub(super) fn cancel(&mut self, id: &PublicId) -> bool {
        let Some(slot) = self
            .slot
            .as_mut()
            .filter(|slot| slot.id == *id && slot.phase != Phase::Emitted)
        else {
            return false;
        };
        if slot.phase == Phase::Pending && !slot.cancelled {
            slot.cancelled = true;
            slot.ticket.cancel();
        }
        true
    }

    pub(super) fn close(&mut self) {
        if let Some(slot) = self.slot.as_mut() {
            slot.ticket.cancel();
        }
    }

    // Only the output worker calls poll, with stdout already reserved and the
    // frontend lock held. Cancel wins over a queued successful ticket result.
    pub(super) fn poll(&mut self) -> Option<Emission> {
        self.retire();
        let slot = self.slot.as_mut()?;
        if slot.phase != Phase::Pending {
            return None;
        }
        let result = slot.ticket.try_result()?;
        slot.phase = Phase::Emitting;
        let body = if slot.cancelled {
            Body::Cancelled
        } else {
            match result {
                Ok(Prepared::Result(raw, publication)) => Body::Result(raw, publication),
                Ok(Prepared::Oversized) => Body::Oversized,
                Ok(Prepared::Invalid) => Body::Invalid,
                Err(error) => Body::Failure(error),
            }
        };
        Some(Emission {
            id: slot.id.clone(),
            body,
        })
    }

    pub(super) fn emitted(&mut self) {
        if let Some(slot) = self
            .slot
            .as_mut()
            .filter(|slot| slot.phase == Phase::Emitting)
        {
            slot.phase = Phase::Emitted;
        }
        self.retire();
    }
}

// Use the existing large-result limit. The installed handler is responsible
// for its own input/output policy; this only bounds serialization and framing.
struct Bounded(Vec<u8>);
impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_LARGE_RESULT.saturating_sub(self.0.len()) {
            return Err(io::Error::other("configured result too large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum Prepared {
    Result(Box<RawValue>, Option<PublicationGuard>),
    Oversized,
    Invalid,
}
fn prepare(
    HandlerResult {
        value: result,
        publication,
    }: HandlerResult,
) -> Prepared {
    if !result.is_object() {
        return Prepared::Invalid;
    }
    let mut bytes = Bounded(Vec::new());
    if serde_json::to_writer(&mut bytes, &result).is_err() {
        // Value serialization into this sink can only fail on the size bound.
        return Prepared::Oversized;
    }
    match String::from_utf8(bytes.0)
        .ok()
        .and_then(|raw| RawValue::from_string(raw).ok())
    {
        Some(raw) => Prepared::Result(raw, publication),
        None => Prepared::Invalid,
    }
}

enum Body {
    Result(Box<RawValue>, Option<PublicationGuard>),
    Cancelled,
    Oversized,
    Invalid,
    Failure(TransportError),
}
pub(super) struct Emission {
    id: PublicId,
    body: Body,
}
impl Emission {
    pub(super) fn write(self, output: &mut impl Write) -> io::Result<()> {
        match self.body {
            Body::Result(raw, publication) => {
                // stdout is reserved and the frontend has claimed emission.
                // Do not acquire a new generation baseline here: the exact
                // request witness must still be valid after serialization and
                // any time spent queued behind other public output.
                if publication.is_some_and(|verify| verify().is_err()) {
                    return send(
                        output,
                        &tool_failure(
                            &self.id,
                            "unverified_sources",
                            "The configured result could not be verified and was withheld.",
                        ),
                    );
                }
                send(
                    output,
                    &PublicResult {
                        jsonrpc: "2.0",
                        id: &self.id,
                        result: &raw,
                    },
                )
            }
            Body::Cancelled => send(output, &cancelled_reply(&self.id)),
            Body::Oversized => send(
                output,
                &tool_failure(
                    &self.id,
                    "mcp_result_too_large",
                    "This result exceeds the transport limit. Try a narrower request.",
                ),
            ),
            Body::Invalid => send(
                output,
                &tool_failure(
                    &self.id,
                    "mcp_result_invalid",
                    "The tool result could not be delivered.",
                ),
            ),
            Body::Failure(error) => send(
                output,
                &tool_failure(
                    &self.id,
                    error.code(),
                    if error.code() == "auth_required" {
                        "Sign in to NotebookLM and retry."
                    } else {
                        "The configured request did not return a verified result."
                    },
                ),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{sync::mpsc, thread, time::Instant};

    fn id(raw: &str) -> PublicId {
        let raw = serde_json::from_str::<&RawValue>(raw).unwrap();
        public_id(Some(&raw)).unwrap().unwrap()
    }
    fn handler() -> Arc<Handler> {
        Arc::new(|_, _, _| {
            Ok(HandlerResult {
                value: json!({"content":[]}),
                publication: None,
            })
        })
    }
    fn poll(dispatch: &mut Dispatch) -> Emission {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(emission) = dispatch.poll() {
                return emission;
            }
            assert!(Instant::now() < until, "ticket did not settle");
            thread::sleep(POLL);
        }
    }
    fn wait_settled(dispatch: &Dispatch) {
        let until = Instant::now() + Duration::from_secs(2);
        while !dispatch.settled() {
            assert!(Instant::now() < until, "worker did not settle");
            thread::sleep(POLL);
        }
    }
    fn wire(emission: Emission) -> String {
        let mut output = Vec::new();
        emission.write(&mut output).unwrap();
        assert_eq!(output.iter().filter(|&&b| b == b'\n').count(), 1);
        String::from_utf8(output).unwrap()
    }
    fn admit(dispatch: &mut Dispatch, id: &PublicId, handler: Arc<Handler>) -> Admission {
        dispatch.admit(
            id,
            handler,
            "memory_ask".into(),
            Map::new(),
            Duration::from_secs(5),
        )
    }

    #[test]
    fn exact_notification_only_and_duplicate_fields_refused() {
        let number = "99999999999999999999999999999999999999";
        let frame = format!(
            r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{number},"reason":"done","_meta":null}}}}"#
        );
        assert!(
            cancellation_target(frame.as_bytes())
                .unwrap()
                .is_some_and(|target| target == id(number))
        );
        for raw in [
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","id":null,"params":{"requestId":1}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1,"requestId":2}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1},"params":{"requestId":2}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1.0}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":true}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1,"reason":5}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1,"_meta":[]}}"#,
        ] {
            assert!(
                cancellation_target(raw.as_bytes()).unwrap().is_none(),
                "{raw}"
            );
        }
    }

    #[test]
    fn exact_wide_id_and_text_id_are_distinct() {
        let number = "1234567890123456789012345678901234567890";
        let numeric = id(number);
        let text = id(&format!("\"{number}\""));
        let mut d = Dispatch::default();
        assert!(matches!(
            admit(&mut d, &numeric, handler()),
            Admission::Accepted
        ));
        assert!(!d.cancel(&text));
        let response = wire(poll(&mut d));
        assert!(response.contains(&format!("\"id\":{number}")));
        assert!(response.contains("\"result\""));
        d.emitted();
    }

    #[test]
    fn cancellation_wins_over_completed_but_unpublished_result() {
        let mut d = Dispatch::default();
        let zero = id("0");
        assert!(matches!(
            admit(&mut d, &zero, handler()),
            Admission::Accepted
        ));
        wait_settled(&d);
        assert!(!d.cancel(&id("\"0\"")));
        assert!(d.cancel(&id("-0")));
        assert!(d.cancel(&zero));
        let response = wire(poll(&mut d));
        assert!(response.contains("Request cancelled"));
        assert!(!response.contains("\"result\""));
        assert!(d.poll().is_none());
        d.emitted();
        assert!(d.poll().is_none());
    }

    #[test]
    fn single_flight_retains_cancelled_worker_until_it_leaves() {
        let mut d = Dispatch::default();
        let one = id("1");
        let two = id("2");
        let (entered, seen) = mpsc::sync_channel(1);
        let (release, hold) = mpsc::channel();
        let hold = std::sync::Mutex::new(hold);
        let slow: Arc<Handler> = Arc::new(move |_, _, _| {
            entered.send(()).unwrap();
            hold.lock().unwrap().recv().unwrap();
            Ok(HandlerResult {
                value: json!({"content":[]}),
                publication: None,
            })
        });
        assert!(matches!(admit(&mut d, &one, slow), Admission::Accepted));
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(admit(&mut d, &one, handler()), Admission::Invalid));
        assert!(matches!(admit(&mut d, &two, handler()), Admission::Full));
        assert!(d.cancel(&one));
        assert!(wire(poll(&mut d)).contains("Request cancelled"));
        d.emitted();
        // A terminal wire response releases the public ID, not the worker lease.
        assert!(!d.owns(&one));
        assert!(!d.cancel(&one));
        assert!(d.poll().is_none());
        assert!(matches!(admit(&mut d, &one, handler()), Admission::Full));
        assert!(matches!(admit(&mut d, &two, handler()), Admission::Full));
        release.send(()).unwrap();
        wait_settled(&d);
        assert!(matches!(
            admit(&mut d, &two, handler()),
            Admission::Accepted
        ));
        assert!(wire(poll(&mut d)).contains("\"result\""));
        d.emitted();
    }

    #[test]
    fn queued_result_rechecks_original_witness_at_delivery() {
        let mut d = Dispatch::default();
        let request = id("1234567890123456789012345678901234567890");
        let changed = Arc::new(AtomicBool::new(false));
        let witness = Arc::clone(&changed);
        let guarded: Arc<Handler> = Arc::new(move |_, _, _| {
            let witness = Arc::clone(&witness);
            Ok(HandlerResult {
                value: json!({"content":[{"text":"old archive secret marker"}]}),
                publication: Some(Box::new(move || {
                    if witness.load(Ordering::Acquire) {
                        Err(TransportError::Uncertain)
                    } else {
                        Ok(())
                    }
                })),
            })
        });
        assert!(matches!(
            admit(&mut d, &request, guarded),
            Admission::Accepted
        ));
        wait_settled(&d);
        let emission = poll(&mut d);
        changed.store(true, Ordering::Release);
        let response = wire(emission);
        assert!(response.contains("unverified_sources"));
        assert!(!response.contains("old archive secret marker"));
        assert!(response.contains("\"id\":1234567890123456789012345678901234567890"));
        d.emitted();
        assert!(d.poll().is_none());
    }

    #[test]
    fn cancelled_queued_guard_is_not_executed() {
        let mut d = Dispatch::default();
        let request = id("\"typed\"");
        let guarded: Arc<Handler> = Arc::new(|_, _, _| {
            Ok(HandlerResult {
                value: json!({"content":[{"text":"old archive marker"}]}),
                publication: Some(Box::new(|| panic!("cancelled guard must not execute"))),
            })
        });
        assert!(matches!(
            admit(&mut d, &request, guarded),
            Admission::Accepted
        ));
        wait_settled(&d);
        assert!(d.cancel(&request));
        let response = wire(poll(&mut d));
        assert!(response.contains("Request cancelled"));
        assert!(!response.contains("old archive marker"));
        d.emitted();
        assert!(d.poll().is_none());
    }

    #[test]
    fn deadline_is_terminal_and_does_not_retry() {
        let mut d = Dispatch::default();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let (entered, seen) = mpsc::sync_channel(1);
        let (release, hold) = mpsc::channel();
        let hold = std::sync::Mutex::new(hold);
        let slow: Arc<Handler> = Arc::new(move |_, _, _| {
            count.fetch_add(1, Ordering::SeqCst);
            entered.send(()).unwrap();
            hold.lock().unwrap().recv().unwrap();
            Ok(HandlerResult {
                value: json!({"content":[]}),
                publication: None,
            })
        });
        assert!(matches!(
            d.admit(
                &id("9"),
                slow,
                "memory_status".into(),
                Map::new(),
                Duration::from_millis(250)
            ),
            Admission::Accepted
        ));
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
        let response = wire(poll(&mut d));
        assert!(response.contains("notebooklm_error"));
        assert!(!response.contains("Request cancelled"));
        d.emitted();
        assert!(matches!(
            admit(&mut d, &id("10"), handler()),
            Admission::Full
        ));
        release.send(()).unwrap();
        wait_settled(&d);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(d.poll().is_none());
    }

    #[test]
    fn cancellation_after_emission_claim_does_not_create_second_response() {
        let mut d = Dispatch::default();
        let one = id("1");
        assert!(matches!(
            admit(&mut d, &one, handler()),
            Admission::Accepted
        ));
        let committed = poll(&mut d);
        assert!(d.cancel(&one));
        assert!(wire(committed).contains("\"result\""));
        d.emitted();
        assert!(d.poll().is_none());
    }

    #[test]
    fn oversized_and_invalid_output_are_refused() {
        assert!(matches!(
            prepare(HandlerResult {
                value: json!([]),
                publication: None
            }),
            Prepared::Invalid
        ));
        assert!(matches!(
            prepare(HandlerResult {
                value: json!({"content":"x".repeat(MAX_LARGE_RESULT)}),
                publication: None
            }),
            Prepared::Oversized
        ));
    }
}
