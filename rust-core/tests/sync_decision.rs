use memory_rust_catalog::sync_decision::*;

fn example() -> Input {
    Input {
        mode: Mode::Automatic,
        now: 1_000.0,
        archive: Archive::Readable,
        local: Local {
            status: LocalStatus::Pending,
            unassigned_messages: 1,
            pending_conversations: 1,
            pending_jobs: 0,
            eligible_sources: Some(0),
            recovery: Recovery::None,
            import_failures: Some(0),
        },
        binding: Binding::Bound,
        opted_in: Some(true),
        schedule: Schedule::At(0.0),
        manual_schedule: Schedule::At(0.0),
        notebook: Access::Verified,
        docs: Docs::NotNeeded,
    }
}

#[test]
fn automatic_policy_never_confuses_backlog_with_permission_or_time() {
    let mut req = example();
    assert_eq!(decide(req).unwrap().action, Action::Due);
    req.opted_in = Some(false);
    let result = decide(req).unwrap();
    assert_eq!(
        (result.action, result.reason, result.local_need),
        (Action::NoOp, Reason::NotOptedIn, Need::Pending)
    );
    req.opted_in = Some(true);
    req.schedule = Schedule::At(1001.0);
    req.notebook = Access::AuthRequired;
    let result = decide(req).unwrap();
    assert_eq!(
        (result.action, result.reason, result.next_at),
        (Action::NoOp, Reason::RetryLater, Some(1001.0))
    );
    req.schedule = Schedule::At(1000.0);
    assert_eq!(
        decide(req).unwrap().reason,
        Reason::NotebookAccess(Access::AuthRequired)
    );
    req.notebook = Access::Verified;
    req.docs = Docs::Required(Access::Unknown);
    assert_eq!(decide(req).unwrap().action, Action::Unknown);
    req.docs = Docs::Required(Access::AuthRequired);
    assert_eq!(
        decide(req).unwrap().reason,
        Reason::DocsAccess(Access::AuthRequired)
    );
}

#[test]
fn recoveries_are_never_new_uploads_and_readiness_is_not_a_provider_probe() {
    let mut req = example();
    req.local.unassigned_messages = 0;
    req.local.pending_jobs = 1;
    req.local.recovery = Recovery::MissingOnly;
    req.schedule = Schedule::None;
    assert_eq!(decide(req).unwrap().reason, Reason::MissingHold);
    assert_eq!(decide(req).unwrap().action, Action::Reconcile);
    req.local.recovery = Recovery::InFlight;
    req.schedule = Schedule::At(0.0);
    assert_eq!(decide(req).unwrap().action, Action::Reconcile);
    req.mode = Mode::Manual;
    req.schedule = Schedule::None;
    req.local = Local {
        status: LocalStatus::UpToDate,
        unassigned_messages: 0,
        pending_conversations: 0,
        pending_jobs: 0,
        eligible_sources: Some(2),
        recovery: Recovery::None,
        import_failures: Some(1),
    };
    let result = decide(req).unwrap();
    assert_eq!(
        (
            result.action,
            result.reason,
            result.local_need,
            result.import_failures
        ),
        (
            Action::Reconcile,
            Reason::ManualInventoryCheck,
            Need::NoKnownWork,
            Some(1)
        )
    );
    req.notebook = Access::Unknown;
    assert_eq!(decide(req).unwrap().action, Action::Unknown);
}

#[test]
fn malformed_data_is_rejected_and_busy_is_not_current() {
    let mut req = example();
    req.now = f64::NAN;
    assert!(decide(req).is_err());
    req.now = 1_000.0;
    req.schedule = Schedule::At(-1.0);
    assert!(decide(req).is_err());
    req.schedule = Schedule::At(0.0);
    req.local.status = LocalStatus::UpToDate;
    assert!(decide(req).is_err());
    req.archive = Archive::Busy;
    let result = decide(req).unwrap();
    assert_eq!(
        (
            result.action,
            result.reason,
            result.local_need,
            result.eligible_sources
        ),
        (Action::Blocked, Reason::ArchiveBusy, Need::Unknown, None)
    );
}

#[test]
fn replay_python_store_and_cli_preflight_policy() {
    use serde_json::Value;
    let records: Vec<Value> =
        serde_json::from_str(include_str!("sync_decision_python_oracle.json")).unwrap();
    for row in records {
        let mut request = example();
        request.now = row["now"].as_f64().unwrap();
        request.mode = match row["mode"].as_str().unwrap() {
            "automatic" => Mode::Automatic,
            "manual" => Mode::Manual,
            _ => panic!("invalid fixture mode"),
        };
        request.opted_in = row["opted_in"].as_bool();
        request.binding = if row["bound"].as_bool().unwrap() {
            Binding::Bound
        } else {
            Binding::Unbound
        };
        request.schedule = row["due"].as_f64().map_or(Schedule::None, Schedule::At);
        request.manual_schedule = row["manual_due"]
            .as_f64()
            .map_or(Schedule::None, Schedule::At);
        request.local.status = match row["status"].as_str().unwrap() {
            "no_sources" => LocalStatus::NoSources,
            "up_to_date" => LocalStatus::UpToDate,
            "pending" => LocalStatus::Pending,
            _ => panic!("unknown fixture status"),
        };
        request.local.unassigned_messages = row["unassigned"].as_u64().unwrap();
        request.local.pending_conversations = row["pending_chats"].as_u64().unwrap();
        request.local.pending_jobs = row["pending_jobs"].as_u64().unwrap();
        request.local.eligible_sources = row["eligible_sources"].as_u64();
        request.local.recovery = match row["recovery"].as_str().unwrap() {
            "missing" => Recovery::MissingOnly,
            "uncertain" => Recovery::InFlight,
            "none" => Recovery::None,
            _ => panic!("invalid fixture recovery"),
        };
        request.docs = match row["docs"].as_str().unwrap() {
            "not_needed" => Docs::NotNeeded,
            "ready" => Docs::Required(Access::Verified),
            "auth_required" => Docs::Required(Access::AuthRequired),
            _ => panic!("invalid fixture Docs access"),
        };
        let decision = decide(request).unwrap();
        let (expected_action, expected_reason) = match row["name"].as_str().unwrap() {
            "auto_disabled_local" => (Action::NoOp, Reason::NotOptedIn),
            "auto_unbound_local" => (Action::NoOp, Reason::MissingBinding),
            "auto_due_local" => (Action::Due, Reason::LocalWork),
            "auto_settled" | "auto_published_current" => (Action::NoOp, Reason::Idle),
            "manual_inventory" | "manual_published_current" => {
                (Action::Reconcile, Reason::ManualInventoryCheck)
            }
            "manual_unbound" => (Action::Blocked, Reason::MissingBinding),
            "auto_retry_future" => (Action::NoOp, Reason::RetryLater),
            "manual_retry_future" => (Action::Reconcile, Reason::RetryLater),
            "auto_inflight" => (Action::Reconcile, Reason::ExistingAttempt),
            "auto_missing_hold" => (Action::Reconcile, Reason::MissingHold),
            "auto_docs_maintenance" => (Action::Reconcile, Reason::ScheduledInventoryCheck),
            "auto_docs_expired_login" => {
                (Action::Blocked, Reason::DocsAccess(Access::AuthRequired))
            }
            _ => panic!("unknown fixture case"),
        };
        assert_eq!(
            (decision.action, decision.reason),
            (expected_action, expected_reason),
            "{row}"
        );
        // Reconcile can be advice for the operator (a missing hold does not
        // cause the automatic Python worker to start). Blocked Docs auth is
        // learned inside the live pipeline rather than before its dispatch.
        match row["python_outcome"].as_str().unwrap() {
            "idle" => {
                assert!(decision.action == Action::NoOp || decision.reason == Reason::MissingHold)
            }
            "not_configured" => assert_eq!(decision.action, Action::Blocked),
            "ran" => assert_ne!(decision.action, Action::NoOp),
            _ => panic!("unknown Python outcome"),
        }
    }
}
