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

    let gate = |access, reason| {
        result(
            if access == Access::Unknown {
                Action::Unknown
            } else {
                Action::Blocked
            },
            reason,
        )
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
