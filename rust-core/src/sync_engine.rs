//! Unified Sync Engine & Provider Trait (Phase 5).
//!
//! Coordinates raw outbound integrity preparation (`crate::privacy`), sync queue
//! ordering/retry semantics, and provider upload dispatch. Crucially, any
//! `UploadOutcome::Uncertain` result is recorded as ambiguous/held and NEVER
//! automatically retried, preventing duplicate cloud writes.

use crate::privacy;
use crate::sync_journal::{self, Attempt, Evidence, Failure, Reconciled, Report};
use rusqlite::Connection;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPayload {
    pub job_id: i64,
    pub segment_id: String,
    pub content: String,
    pub content_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadOutcome {
    /// Provider confirmed receipt with a remote document/source ID.
    Confirmed { remote_id: String },
    /// Definitive client/validation failure safe to mark failed or retry with backoff.
    DefinitiveFailure { reason: String },
    /// Network timeout, dropped ACK, or ambiguous state: MUST NOT auto-retry.
    Uncertain { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobDisposition {
    Completed {
        job_id: i64,
        remote_id: String,
        content_sha256: String,
    },
    RetryableFailure {
        job_id: i64,
        reason: String,
    },
    HeldUncertain {
        job_id: i64,
        reason: String,
        auto_retry_allowed: bool,
    },
}

/// Abstract provider transport (implemented by Google Docs/NotebookLM adapters
/// or synthetic fake providers in tests).
pub trait SyncProvider {
    fn upload_segment(&mut self, payload: &SyncPayload) -> UploadOutcome;

    /// The durable path passes the journal's exact, validated provider title.
    fn upload_named_segment(&mut self, _title: &str, payload: &SyncPayload) -> UploadOutcome {
        self.upload_segment(payload)
    }
}

/// Identity asserted by an authenticated transport, not by cookie filenames,
/// an email address, browser metadata, or caller-supplied authuser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleAuthScope {
    pub account_subject: String,
    pub notebook_id: String,
}

impl GoogleAuthScope {
    fn valid(&self) -> bool {
        [&self.account_subject, &self.notebook_id]
            .into_iter()
            .all(|s| !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
    }
}

/// Complete inventory row with transport-attested Markdown kind. Missing text
/// is unknown evidence, not an empty document or a match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteMarkdown {
    pub id: String,
    pub title: String,
    pub content: Option<String>,
    pub ready: bool,
    pub markdown: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Confirmed,
    DefinitiveFailure,
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundProgress {
    NotEligible,
    Deferred,
    Held,
    Registered,
    Adopted,
    Linked,
    Done,
}

/// Thin SDK/HTTP boundary. Implementations MUST prove stable subject and
/// notebook binding from the authenticated session, and enforce that same
/// scope atomically at the actual write. No automatic transport retry.
/// The current Python SDK cannot attest a stable subject; no real transport
/// is supplied here.
pub trait NotebookLmTransport {
    fn verified_scope(&mut self) -> Option<GoogleAuthScope>;
    fn upload_once(
        &mut self,
        scope: &GoogleAuthScope,
        title: &str,
        payload: &SyncPayload,
    ) -> UploadOutcome;
    /// None includes partial, failed or unverified inventory.
    fn complete_inventory(&mut self, _scope: &GoogleAuthScope) -> Option<Vec<RemoteMarkdown>> {
        None
    }

    /// Must target only the authenticated notebook and exact immutable ID.
    fn delete_once(&mut self, _scope: &GoogleAuthScope, _id: &str) -> DeleteOutcome {
        DeleteOutcome::Uncertain
    }
}

pub struct NotebookLmAdapter<T: NotebookLmTransport> {
    expected: GoogleAuthScope,
    transport: T,
}

impl<T: NotebookLmTransport> NotebookLmAdapter<T> {
    pub fn new(expected: GoogleAuthScope, transport: T) -> Option<Self> {
        expected.valid().then_some(Self {
            expected,
            transport,
        })
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }
    pub fn into_transport(self) -> T {
        self.transport
    }
    pub(crate) fn scope(&self) -> &GoogleAuthScope {
        &self.expected
    }
    pub(crate) fn scope_verified(&mut self) -> bool {
        self.transport.verified_scope().as_ref() == Some(&self.expected)
    }
    pub(crate) fn inventory(&mut self) -> Option<Vec<RemoteMarkdown>> {
        if !self.scope_verified() {
            return None;
        }
        let rows = self.transport.complete_inventory(&self.expected)?;
        self.scope_verified().then_some(rows)
    }
    pub(crate) fn remove(&mut self, id: &str) -> DeleteOutcome {
        if !self.scope_verified() {
            return DeleteOutcome::Uncertain;
        }
        let result = self.transport.delete_once(&self.expected, id);
        if self.scope_verified() {
            result
        } else {
            DeleteOutcome::Uncertain
        }
    }
}

impl<T: NotebookLmTransport> SyncProvider for NotebookLmAdapter<T> {
    fn upload_segment(&mut self, _payload: &SyncPayload) -> UploadOutcome {
        UploadOutcome::DefinitiveFailure {
            reason: "durable named upload required".into(),
        }
    }

    fn upload_named_segment(&mut self, title: &str, payload: &SyncPayload) -> UploadOutcome {
        if self.transport.verified_scope().as_ref() != Some(&self.expected) {
            return UploadOutcome::DefinitiveFailure {
                reason: "authenticated provider scope unverified".into(),
            };
        }
        // Defense in depth at the transport boundary, including direct callers.
        if privacy::prepare_raw_outbound(&payload.content).content_sha256 != payload.content_sha256
        {
            return UploadOutcome::DefinitiveFailure {
                reason: "outbound snapshot unverified".into(),
            };
        }
        let result = self.transport.upload_once(&self.expected, title, payload);
        if self.scope_verified() {
            result
        } else {
            UploadOutcome::Uncertain {
                reason: "provider binding changed".into(),
            }
        }
    }
}

/// Durable dispatch does not equate registration with ready/publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurableError {
    UnsupportedPolicy,
    InvalidSnapshot,
    Journal(sync_journal::Error),
}

impl From<sync_journal::Error> for DurableError {
    fn from(error: sync_journal::Error) -> Self {
        Self::Journal(error)
    }
}

/// Current approved snapshots are policy 4 only. Historical policy 3 is
/// never reinterpreted as authorization to upload raw bytes. UTF-8 is the
/// transport encoding, not a content filter; the journal verifies exact bytes.
pub(crate) fn verify_approved_snapshot(policy: i64, bytes: &[u8]) -> Result<&str, DurableError> {
    if policy != 4 {
        return Err(DurableError::UnsupportedPolicy);
    }
    std::str::from_utf8(bytes).map_err(|_| DurableError::InvalidSnapshot)
}

pub struct SyncEngine<P: SyncProvider> {
    provider: P,
}

impl<P: SyncProvider> SyncEngine<P> {
    pub fn new(provider: P) -> Self {
        Self { provider }
    }

    pub fn provider(&self) -> &P {
        &self.provider
    }
    pub fn provider_mut(&mut self) -> &mut P {
        &mut self.provider
    }
    pub fn into_provider(self) -> P {
        self.provider
    }

    /// Narrow first-Markdown-upload path using the existing archive journal.
    /// Caller MUST hold the exclusive publisher fence, verify current
    /// account/notebook binding and complete pre-send inventory, and supply
    /// the exact approved snapshot. Not an installed authorization mechanism.
    ///
    /// Claim commits before transport. Ambiguous receipt or unconfirmed
    /// outcome leaves a recovery-only attempt. Registration is not publication.
    pub fn execute_durable(
        &mut self,
        db: &mut Connection,
        attempt: Attempt<'_>,
    ) -> Result<Report, DurableError> {
        let text = verify_approved_snapshot(attempt.masking_policy, attempt.approved_bytes)?;
        let prepared = privacy::prepare_raw_outbound(text);
        let report = sync_journal::run(db, attempt, |title, _bytes| {
            // The journal validated the title against segment, revision and hash.
            let Some((segment, _)) = title.split_once("-r") else {
                return Err(Failure::InvalidRegistration);
            };
            let payload = SyncPayload {
                job_id: attempt.job_id,
                segment_id: segment.to_owned(),
                content: prepared.content.to_owned(),
                content_sha256: prepared.content_sha256,
            };
            match self.provider.upload_named_segment(title, &payload) {
                UploadOutcome::Confirmed { remote_id } => Ok(remote_id),
                // A string reason alone cannot prove no remote write occurred.
                UploadOutcome::DefinitiveFailure { .. } | UploadOutcome::Uncertain { .. } => {
                    Err(Failure::AckLost)
                }
            }
        })?;
        Ok(report)
    }

    /// Local reconciliation only. Caller independently proves complete
    /// inventory from the exact saved account/binding. Never sends or deletes.
    pub fn reconcile_durable(
        &mut self,
        db: &mut Connection,
        evidence: Evidence<'_>,
    ) -> Result<Reconciled, DurableError> {
        verify_approved_snapshot(evidence.masking_policy, evidence.approved_bytes)?;
        Ok(sync_journal::reconcile(db, evidence)?)
    }

    /// Prepare and dispatch the original policy-4 UTF-8 bytes. This detached
    /// helper is not an installed authorization or durable retry mechanism.
    pub fn execute_job(
        &mut self,
        job_id: i64,
        segment_id: &str,
        raw_content: &str,
    ) -> JobDisposition {
        let payload = prepare_outbound_payload(job_id, segment_id, raw_content);

        match self.provider.upload_segment(&payload) {
            UploadOutcome::Confirmed { remote_id } => JobDisposition::Completed {
                job_id,
                remote_id,
                content_sha256: payload.content_sha256,
            },
            UploadOutcome::DefinitiveFailure { reason } => {
                JobDisposition::RetryableFailure { job_id, reason }
            }
            UploadOutcome::Uncertain { reason } => JobDisposition::HeldUncertain {
                job_id,
                reason,
                auto_retry_allowed: false,
            },
        }
    }
}

impl<T: NotebookLmTransport> SyncEngine<NotebookLmAdapter<T>> {
    /// Advance one durable, current Markdown job. Caller must hold the
    /// exclusive archive publisher lease and supply an independently
    /// authorized account/notebook scope. No installed route is implied.
    pub fn advance_bound(
        &mut self,
        db: &mut Connection,
        job_id: i64,
        now: f64,
    ) -> Result<BoundProgress, DurableError> {
        sync_journal::advance_bound(db, &mut self.provider, job_id, now, None)
    }

    /// One ordered pass over the durable Markdown queue. Each job advances
    /// at most once; a later pass must observe its committed state anew.
    /// Caller must hold the same publisher lease as advance_bound.
    /// On error earlier jobs may have committed; never fall back to another
    /// sender. Re-open the durable queue to reconcile.
    pub fn advance_bound_queue(
        &mut self,
        db: &mut Connection,
        segment_scope: Option<&[&str]>,
        now: f64,
    ) -> Result<Vec<(i64, BoundProgress)>, DurableError> {
        sync_journal::advance_bound_queue(db, &mut self.provider, segment_scope, now)
    }
}

/// Prepare the original UTF-8 bytes and their digest; not send authorization.
pub fn prepare_outbound_payload(job_id: i64, segment_id: &str, raw_content: &str) -> SyncPayload {
    let prepared = privacy::prepare_raw_outbound(raw_content);
    SyncPayload {
        job_id,
        segment_id: segment_id.to_owned(),
        content: prepared.content.to_owned(),
        content_sha256: prepared.content_sha256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProvider {
        next_outcome: UploadOutcome,
        calls: usize,
    }

    impl SyncProvider for FakeProvider {
        fn upload_segment(&mut self, _payload: &SyncPayload) -> UploadOutcome {
            self.calls += 1;
            self.next_outcome.clone()
        }
    }

    #[test]
    fn confirms_clean_upload() {
        let fake = FakeProvider {
            next_outcome: UploadOutcome::Confirmed {
                remote_id: "doc_123".into(),
            },
            calls: 0,
        };
        let mut engine = SyncEngine::new(fake);
        let disp = engine.execute_job(1, "seg_1", "Clean architectural notes.");
        assert!(matches!(
            disp,
            JobDisposition::Completed {
                job_id: 1,
                ref remote_id,
                ..
            } if remote_id == "doc_123"
        ));
        assert_eq!(engine.provider().calls, 1);
    }

    #[test]
    fn uncertain_upload_never_auto_retries() {
        let fake = FakeProvider {
            next_outcome: UploadOutcome::Uncertain {
                reason: "timed out awaiting ACK".into(),
            },
            calls: 0,
        };
        let mut engine = SyncEngine::new(fake);
        let disp = engine.execute_job(7, "seg_7", "Normal summary text.");
        assert_eq!(
            disp,
            JobDisposition::HeldUncertain {
                job_id: 7,
                reason: "timed out awaiting ACK".into(),
                auto_retry_allowed: false,
            }
        );
        assert_eq!(engine.provider().calls, 1);
    }
}
