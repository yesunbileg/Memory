//! Read-only advisory composition. No archive, provider, or writer effects.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Automatic,
    Manual,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Archive {
    Readable,
    Busy,
    Unavailable,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalStatus {
    Pending,
    UpToDate,
    NoSources,
    Unknown,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Recovery {
    None,
    /// The only outstanding work is a persisted remote-missing hold. Do not
    /// use this for an archive that also has unassigned or runnable work.
    MissingOnly,
    InFlight,
    Unknown,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Binding {
    Bound,
    Unbound,
    Unknown,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    /// Fresh enough for this decision and checked against the current account,
    /// notebook binding and write capability. An old stored login is not proof.
    Verified,
    Unknown,
    AuthRequired,
    AccountMismatch,
    ReadOnly,
    Unavailable,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Docs {
    NotNeeded,
    Required(Access),
    RouteUnknown,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Schedule {
    None,
    At(f64),
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub struct Local {
    pub status: LocalStatus,
    pub unassigned_messages: u64,
    pub pending_conversations: u64,
    pub pending_jobs: u64,
    pub eligible_sources: Option<u64>,
    pub recovery: Recovery,
    pub import_failures: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct Input {
    pub mode: Mode,
    pub now: f64,
    pub archive: Archive,
    pub local: Local,
    pub binding: Binding,
    pub opted_in: Option<bool>,
    /// A coherent value from Python Store.auto_sync_due; At(0) is immediate.
    pub schedule: Schedule,
    /// When available, earliest manual queue work independent of auto opt-in.
    /// Derive only from fresh local work/queue evidence, not from the auto timer.
    pub manual_schedule: Schedule,
    pub notebook: Access,
    pub docs: Docs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// Locally due after known gates, not approval to execute a side effect.
    Due,
    NoOp,
    Blocked,
    /// Inspect existing evidence; never force a retry or publish again.
    Reconcile,
    Unknown,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Need {
    Pending,
    Reconcile,
    NoKnownWork,
    Unknown,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    LocalWork,
    NotOptedIn,
    RetryLater,
    Idle,
    MissingBinding,
    BindingUnverified,
    ScheduleUnverified,
    ArchiveBusy,
    ArchiveUnavailable,
    MissingHold,
    ExistingAttempt,
    ManualInventoryCheck,
    ScheduledInventoryCheck,
    LocalStateUnverified,
    NotebookAccess(Access),
    DocsAccess(Access),
    DocsRouteUnverified,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Decision {
    pub action: Action,
    pub reason: Reason,
    pub local_need: Need,
    pub next_at: Option<f64>,
    pub eligible_sources: Option<u64>,
    pub import_failures: Option<u64>,
}

/// Evaluate facts from a single archive read and separately verified preflight.
/// The output cannot authorize a provider send or delete. Unknowns stay visible.
pub fn decide(input: Input) -> Result<Decision, &'static str> {
    let valid_epoch = |value: f64| (0.0..=253_402_300_799.0).contains(&value);
    if !valid_epoch(input.now) {
        return Err("invalid_sync_clock");
    }
    if input.archive != Archive::Readable {
        return Ok(Decision {
            action: Action::Blocked,
            reason: if input.archive == Archive::Busy {
                Reason::ArchiveBusy
            } else {
                Reason::ArchiveUnavailable
            },
            local_need: Need::Unknown,
            next_at: None,
            eligible_sources: None,
            import_failures: None,
        });
    }
    for schedule in [input.schedule, input.manual_schedule] {
        if let Schedule::At(time) = schedule {
            if !valid_epoch(time) {
                return Err("invalid_sync_clock");
            }
        }
    }

    let local = input.local;
    let pending =
        local.unassigned_messages > 0 || local.pending_conversations > 0 || local.pending_jobs > 0;
    let recovery = matches!(local.recovery, Recovery::InFlight | Recovery::MissingOnly);
    if [
        Some(local.unassigned_messages),
        Some(local.pending_conversations),
        Some(local.pending_jobs),
        local.eligible_sources,
        local.import_failures,
    ]
    .into_iter()
    .flatten()
    .any(|n| n > i64::MAX as u64)
        || (matches!(local.status, LocalStatus::UpToDate | LocalStatus::NoSources)
            && (pending || recovery))
        || (local.status == LocalStatus::NoSources && local.eligible_sources.is_some_and(|n| n > 0))
        || (local.status == LocalStatus::UpToDate && local.eligible_sources == Some(0))
        || (local.recovery == Recovery::MissingOnly && local.unassigned_messages > 0)
    {
        return Err("inconsistent_sync_facts");
    }
    let local_need = if recovery {
        Need::Reconcile
    } else if local.status == LocalStatus::Pending || pending {
        Need::Pending
    } else if local.status == LocalStatus::Unknown || local.recovery == Recovery::Unknown {
        Need::Unknown
    } else {
        Need::NoKnownWork
    };
    let make = |action, reason, next_at| Decision {
        action,
        reason,
        next_at,
        local_need,
        eligible_sources: local.eligible_sources,
        import_failures: local.import_failures,
    };
    let result = |action, reason| Ok(make(action, reason, None));

    if input.mode == Mode::Automatic {
        match input.opted_in {
            Some(false) => return result(Action::NoOp, Reason::NotOptedIn),
            None => return result(Action::Unknown, Reason::ScheduleUnverified),
            Some(true) => (),
        }
    }
    match input.binding {
        Binding::Unbound => {
            return result(
                if input.mode == Mode::Automatic {
                    Action::NoOp
                } else {
                    Action::Blocked
                },
                Reason::MissingBinding,
            );
        }
        Binding::Unknown => return result(Action::Unknown, Reason::BindingUnverified),
        Binding::Bound => (),
    }
    if input.mode == Mode::Automatic {
        match input.schedule {
            Schedule::At(time) if time > input.now => {
                return Ok(make(Action::NoOp, Reason::RetryLater, Some(time)));
            }
            Schedule::Unknown => return result(Action::Unknown, Reason::ScheduleUnverified),
            Schedule::None if local.recovery == Recovery::MissingOnly => {
                // The automatic scheduler is idle; only manual source reconciliation is suggested.
                return result(Action::Reconcile, Reason::MissingHold);
            }
            Schedule::None if local_need == Need::NoKnownWork => {
                return result(Action::NoOp, Reason::Idle);
            }
            Schedule::None => return result(Action::Unknown, Reason::LocalStateUnverified),
            Schedule::At(_) => (),
        }
    }
    if local.recovery == Recovery::MissingOnly {
        return result(Action::Reconcile, Reason::MissingHold);
    }
    if local.status == LocalStatus::Unknown || local.recovery == Recovery::Unknown {
        return result(Action::Unknown, Reason::LocalStateUnverified);
    }

    // A persisted local retry date still explains a queued manual job when
    // remote access is unknown or blocked. Keep the access action/reason;
    // this timestamp is not proof of readiness, a new timer, or permission.
    let manual_retry_at = match input.manual_schedule {
        Schedule::At(time)
            if input.mode == Mode::Manual
                && local_need == Need::Pending
                && local.unassigned_messages == 0
                && local.pending_jobs > 0
                && time > input.now =>
        {
            Some(time)
        }
        _ => None,
    };
    let gate = |access, reason| {
        Ok(make(
            if access == Access::Unknown {
                Action::Unknown
            } else {
                Action::Blocked
            },
            reason,
            manual_retry_at,
        ))
    };
    if input.notebook != Access::Verified {
        return gate(input.notebook, Reason::NotebookAccess(input.notebook));
    }
    match input.docs {
        Docs::NotNeeded | Docs::Required(Access::Verified) => (),
        Docs::Required(access) => return gate(access, Reason::DocsAccess(access)),
        Docs::RouteUnknown => return result(Action::Unknown, Reason::DocsRouteUnverified),
    }
    if input.mode == Mode::Manual {
        match input.manual_schedule {
            Schedule::At(time) if time > input.now => {
                return Ok(make(Action::Reconcile, Reason::RetryLater, Some(time)));
            }
            Schedule::Unknown | Schedule::None if local_need == Need::Pending => {
                return result(Action::Unknown, Reason::ScheduleUnverified);
            }
            _ => (),
        }
    }
    if local.recovery == Recovery::InFlight {
        return result(Action::Reconcile, Reason::ExistingAttempt);
    }
    match local_need {
        Need::Pending => result(Action::Due, Reason::LocalWork),
        Need::NoKnownWork => result(
            Action::Reconcile,
            if input.mode == Mode::Manual {
                Reason::ManualInventoryCheck
            } else {
                Reason::ScheduledInventoryCheck
            },
        ),
        _ => result(Action::Unknown, Reason::LocalStateUnverified),
    }
}

/// Local observations from one caller-owned, read-only WAL snapshot. Even
/// eligible sources describe persisted receipts, not live account/capability.
#[derive(Clone, Copy, Debug)]
pub struct ManualLocal {
    pub local: Local,
    pub binding: Binding,
    pub schedule: Schedule,
}

impl ManualLocal {
    /// A local read cannot prove account, notebook, or write access.
    pub fn advise(self, now: f64) -> Result<Decision, &'static str> {
        decide(Input {
            mode: Mode::Manual,
            now,
            archive: Archive::Readable,
            local: self.local,
            binding: self.binding,
            opted_in: None,
            schedule: Schedule::None,
            manual_schedule: self.schedule,
            notebook: Access::Unknown,
            docs: Docs::NotNeeded,
        })
    }
}

/// Read the ordinary Markdown-only manual projection from a pinned snapshot.
/// Legacy Python remains the owner of Docs, cold plans, and comparison of the
/// individual contents of previously published, stale Markdown revisions.
/// The result cannot authorize sync or establish any remote fact.
pub fn read_manual_local(
    tx: &rusqlite::Transaction<'_>,
    masking_policy: i64,
) -> Result<ManualLocal, &'static str> {
    use rusqlite::{OptionalExtension, params, types::ValueRef};
    use serde_json::Value;

    crate::validate_live_owner(tx)?;
    // This pilot follows the current v3 Markdown policy only. An old/caller-
    // chosen masking policy must not reclassify an older receipt as covered.
    if masking_policy != 3 {
        return Err("manual_sync_requires_python");
    }
    let setting = |key: &str| -> Result<Value, &'static str> {
        let saved: Option<String> = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key = ?1",
                [key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| "archive_unavailable")?;
        saved
            .map(|data| serde_json::from_str(&data).map_err(|_| "invalid_sync_facts"))
            .unwrap_or(Ok(Value::Null))
    };
    for key in ["docs_web_session", "cold_archive_plan"] {
        if !matches!(setting(key)?, Value::Null | Value::Bool(false)) {
            return Err("manual_sync_requires_python");
        }
    }

    let binding = match setting("notebook_id")? {
        Value::Null => Binding::Unbound,
        Value::String(s) if s.is_empty() => Binding::Unbound,
        Value::String(s)
            if s.len() <= 128
                && s.as_bytes()[0].is_ascii_alphanumeric()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') =>
        {
            Binding::Bound
        }
        _ => Binding::Unknown,
    };
    let import_failures = match setting("import_failures")? {
        Value::Array(failures) => Some(failures.len() as u64),
        Value::Null => {
            // An absent key defaults to []; an explicitly stored null stays unknown.
            let present: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures')",
                    [],
                    |r| r.get(0),
                )
                .map_err(|_| "archive_unavailable")?;
            (!present).then_some(0)
        }
        _ => None,
    };

    let (unassigned, pending_conversations, pending_segments, eligible, stale_coverage) =
        tx.query_row(
            "WITH held AS (
                 SELECT DISTINCT segment_id FROM main.sync_jobs WHERE stage='missing'
             ), eligible AS (
                 SELECT m.segment_id,m.revision AS mapped_revision,s.revision,s.content_hash
                 FROM main.source_map m JOIN main.segments s ON s.id=m.segment_id
                 JOIN main.source_receipts r
                   ON r.source_id=m.source_id AND r.segment_id=m.segment_id AND r.revision=m.revision
                 JOIN main.outbound_revisions o
                   ON o.segment_id=m.segment_id AND o.revision=m.revision
                  AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
                 WHERE s.state!='retired' AND r.masking_policy=?1 AND r.remote_state='ready'
                   AND NOT EXISTS(SELECT 1 FROM held h WHERE h.segment_id=s.id)
             ), covered AS (
                 SELECT DISTINCT sm.message_id FROM main.segment_messages sm
                 JOIN eligible e ON e.segment_id=sm.segment_id
                 WHERE e.mapped_revision=e.revision AND e.content_hash!=''
             )
             SELECT
                 (SELECT count(*) FROM main.messages m
                    WHERE NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                       JOIN main.segments s ON s.id=sm.segment_id
                       WHERE sm.message_id=m.id AND s.state!='retired')),
                 (SELECT count(*) FROM (
                    SELECT DISTINCT m.conversation_id FROM main.messages m
                    WHERE NOT EXISTS(SELECT 1 FROM covered c WHERE c.message_id=m.id))),
                 (SELECT count(*) FROM main.segments s LEFT JOIN main.source_map m ON m.segment_id=s.id
                    WHERE s.state!='retired'
                      AND (m.source_id IS NULL OR m.revision!=s.revision OR s.content_hash='')),
                 (SELECT count(*) FROM eligible),
                 EXISTS(SELECT 1 FROM eligible WHERE mapped_revision!=revision OR content_hash='')",
            params![masking_policy],
            |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?, r.get::<_, u64>(2)?,
                    r.get::<_, u64>(3)?, r.get::<_, bool>(4)?)),
        )
        .map_err(|_| "archive_unavailable")?;
    if stale_coverage {
        return Err("manual_sync_requires_python");
    }

    // Same local publication facts as sync_schedule.py. In particular,
    // a newly queued successor cannot wake the route while its predecessor
    // may already be remote, but the predecessor's own retry remains due.
    let (jobs, missing, in_flight, unknown, retry, immediate, historical) = tx
        .query_row(
            "WITH RECURSIVE held(id) AS (
                 SELECT j.segment_id FROM main.sync_jobs j
                   WHERE j.stage IN ('uploading','uncertain')
                       OR (j.stage='processing' AND j.failure_phase='finalize_uncertain')
                       OR (j.stage='superseded' AND j.failure_phase='google_docs_cutover'
                           AND j.new_source_id IS NULL)
                       OR (j.stage IN ('processing','registered','ready') AND NOT EXISTS (
                           SELECT 1 FROM main.outbound_revisions o
                           WHERE o.segment_id=j.segment_id AND o.revision=j.revision
                             AND o.masking_policy=?1))
                 UNION
                 SELECT p.segment_id FROM main.segment_parents p JOIN held h ON p.parent_id=h.id
             ), missing(id) AS (
                 SELECT DISTINCT segment_id FROM main.sync_jobs WHERE stage='missing'
             )
             SELECT
                 (SELECT count(*) FROM main.sync_jobs WHERE stage NOT IN ('done','superseded')),
                 EXISTS(SELECT 1 FROM missing),
                 EXISTS(SELECT 1 FROM main.sync_jobs
                   WHERE stage NOT IN ('done','superseded','missing')
                     AND (stage IN ('uploading','uncertain','registered','processing','ready','cleanup')
                       OR new_source_id IS NOT NULL OR prior_source_ids IS NOT NULL)),
                 EXISTS(SELECT 1 FROM main.sync_jobs
                   WHERE stage NOT IN ('pending','blocked','uploading','uncertain','registered',
                                      'processing','ready','cleanup','done','superseded','missing')),
                 (SELECT min(j.next_attempt) FROM main.sync_jobs j
                  WHERE j.stage NOT IN ('done','superseded','missing')
                    AND NOT EXISTS(SELECT 1 FROM missing h WHERE h.id=j.segment_id)
                    AND (j.stage NOT IN ('pending','blocked')
                         OR NOT EXISTS(SELECT 1 FROM held h WHERE h.id=j.segment_id))),
                 EXISTS(SELECT 1 FROM main.segments s LEFT JOIN main.source_map m ON m.segment_id=s.id
                    WHERE s.state!='retired'
                      AND NOT EXISTS(SELECT 1 FROM missing h WHERE h.id=s.id)
                      AND NOT EXISTS(SELECT 1 FROM held h WHERE h.id=s.id)
                      AND (s.content_hash='' OR (
                         (m.source_id IS NULL OR m.revision!=s.revision)
                         AND NOT EXISTS(SELECT 1 FROM main.sync_jobs j
                           WHERE j.segment_id=s.id AND j.revision=s.revision)
                      ) OR (
                         m.revision=s.revision AND NOT EXISTS(SELECT 1 FROM main.source_receipts r
                             WHERE r.source_id=m.source_id AND r.masking_policy=?1)
                      ))),
                 EXISTS(SELECT 1 FROM main.sync_jobs
                    WHERE stage='superseded' AND failure_phase='google_docs_cutover'
                      AND new_source_id IS NULL)",
            params![masking_policy],
            |r| {
                let epoch = |n: f64| {
                    if (0.0..=253_402_300_799.0).contains(&n) {
                        Schedule::At(n)
                    } else {
                        Schedule::Unknown
                    }
                };
                let retry = match r.get_ref(4)? {
                    ValueRef::Null => Schedule::None,
                    ValueRef::Integer(n) => epoch(n as f64),
                    ValueRef::Real(n) => epoch(n),
                    _ => Schedule::Unknown,
                };
                Ok((r.get::<_, u64>(0)?, r.get::<_, bool>(1)?, r.get::<_, bool>(2)?, r.get::<_, bool>(3)?, retry,
                    r.get::<_, bool>(5)?, r.get::<_, bool>(6)?))
            },
        )
        .map_err(|_| "archive_unavailable")?;
    let immediate = immediate || unassigned > 0;
    let recovery = if unknown {
        Recovery::Unknown
    } else if in_flight || historical {
        // A contradictory Pending/Blocked label with a persisted pre-send
        // inventory stays in recovery instead of advertising a fresh send.
        Recovery::InFlight
    } else if missing && !immediate && retry == Schedule::None {
        Recovery::MissingOnly
    } else {
        Recovery::None
    };
    let status = if pending_segments > 0 || pending_conversations > 0 || jobs > 0 || historical {
        LocalStatus::Pending
    } else if eligible > 0 {
        LocalStatus::UpToDate
    } else {
        LocalStatus::NoSources
    };
    let schedule = if immediate {
        Schedule::At(0.)
    } else if retry != Schedule::None {
        retry
    } else if status == LocalStatus::Pending && recovery != Recovery::MissingOnly {
        Schedule::Unknown
    } else {
        Schedule::None
    };

    Ok(ManualLocal {
        local: Local {
            status,
            unassigned_messages: unassigned,
            pending_conversations,
            pending_jobs: jobs,
            eligible_sources: Some(eligible),
            recovery,
            import_failures,
        },
        binding,
        schedule,
    })
}
