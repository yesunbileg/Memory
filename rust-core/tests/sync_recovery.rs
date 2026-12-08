use memory_rust_catalog::{
    sync_queue::Stage,
    sync_recovery::{
        Action, Checkpoint, Input, Registration, Remote, Revision, Snapshot, next_action,
    },
};

fn pending(stage: Stage) -> Input {
    Input {
        stage,
        now: 100.,
        retry_at: 100.,
        segment_held: false,
        snapshot: Snapshot::Verified,
        revision: Revision::Current,
        registration: Registration::None,
        remote: Remote::Unchecked,
        checkpoint: Checkpoint::Unmapped,
        has_pre_upload_inventory: false,
    }
}

#[test]
fn only_an_unsent_due_revision_can_prepare_a_new_upload_intent() {
    let mut row = pending(Stage::Pending);
    assert_eq!(next_action(row), Ok(Action::PrepareUnsent));
    row.retry_at = 101.;
    assert_eq!(next_action(row), Ok(Action::Deferred { until: 101. }));
    row.snapshot = Snapshot::Changed;
    assert_eq!(next_action(row), Ok(Action::RefreshUnsentSnapshot));
    row.registration = Registration::Unverified;
    assert_eq!(next_action(row), Ok(Action::Deferred { until: 101. }));
    row.retry_at = 100.;
    assert_eq!(next_action(row), Ok(Action::VerifyRegistration));
}

#[test]
fn unresolved_after_power_loss_never_restarts_creation_on_absence() {
    for stage in [Stage::Uploading, Stage::Uncertain] {
        let mut row = pending(stage);
        row.remote = Remote::ConfirmedAbsent;
        assert_eq!(next_action(row), Ok(Action::HoldAmbiguous));
        row.has_pre_upload_inventory = true;
        assert_eq!(next_action(row), Ok(Action::ReconcileFromSnapshot));
        row.retry_at = 101.;
        row.snapshot = Snapshot::Changed;
        assert_eq!(next_action(row), Ok(Action::Deferred { until: 101. }));
        row.retry_at = 100.;
        assert_eq!(next_action(row), Ok(Action::HoldAmbiguous));
    }
}

#[test]
fn confirmed_registration_after_power_loss_resumes_without_creating() {
    for stage in [
        Stage::Uploading,
        Stage::Uncertain,
        Stage::Registered,
        Stage::Processing,
    ] {
        let mut row = pending(stage);
        row.registration = Registration::Verified;
        assert_eq!(next_action(row), Ok(Action::CheckRegisteredSource));
        row.remote = Remote::Processing;
        assert_eq!(next_action(row), Ok(Action::CheckReadiness));
        row.remote = Remote::Ready;
        assert_eq!(next_action(row), Ok(Action::RecordLocalPublication));
    }
}

#[test]
fn after_checkpoint_recovery_can_only_review_cleanup_if_replacement_is_ready() {
    let mut row = pending(Stage::Cleanup);
    row.registration = Registration::Verified;
    row.remote = Remote::Ready;
    assert_eq!(next_action(row), Ok(Action::HoldCheckpoint));
    row.checkpoint = Checkpoint::MappedAndAttested;
    assert_eq!(next_action(row), Ok(Action::ReviewCleanup));
    row.remote = Remote::ConfirmedAbsent;
    assert_eq!(next_action(row), Ok(Action::HoldForExplicitRepair));
    row.remote = Remote::Unavailable;
    assert_eq!(next_action(row), Ok(Action::CheckRegisteredSource));
}

#[test]
fn confirmed_absence_of_registered_source_is_not_automatic_reupload() {
    let mut row = pending(Stage::Ready);
    row.registration = Registration::Verified;
    row.remote = Remote::ConfirmedAbsent;
    assert_eq!(next_action(row), Ok(Action::ReviewUnpublishedAbsence));
    row.checkpoint = Checkpoint::MappedAndAttested;
    assert_eq!(next_action(row), Ok(Action::HoldForExplicitRepair));
}

#[test]
fn durable_missing_hold_and_invalid_clock_fail_closed() {
    let mut row = pending(Stage::Pending);
    row.segment_held = true;
    assert_eq!(next_action(row), Ok(Action::HoldForExplicitRepair));
    row.stage = Stage::Missing;
    row.segment_held = false;
    assert_eq!(next_action(row), Ok(Action::HoldForExplicitRepair));
    row.now = f64::INFINITY;
    assert_eq!(next_action(row), Err("invalid_sync_clock"));
}

#[test]
fn incomplete_stage_proof_never_becomes_a_send() {
    let mut row = pending(Stage::Ready);
    row.remote = Remote::Ready;
    assert_eq!(next_action(row), Ok(Action::HoldMissingRegistration));
    row.registration = Registration::Verified;
    row.checkpoint = Checkpoint::Inconsistent;
    assert_eq!(next_action(row), Ok(Action::HoldCheckpoint));
    row.stage = Stage::Done;
    assert_eq!(next_action(row), Ok(Action::Skip));
}

#[test]
fn stale_or_unknown_revision_does_not_publish_even_when_remote_is_ready() {
    let mut row = pending(Stage::Ready);
    row.registration = Registration::Verified;
    row.remote = Remote::Ready;
    row.revision = Revision::Stale;
    assert_eq!(next_action(row), Ok(Action::ReviewSuperseded));
    row.revision = Revision::Unknown;
    assert_eq!(next_action(row), Ok(Action::VerifyCurrentRevision));
    row.stage = Stage::Pending;
    row.registration = Registration::None;
    row.remote = Remote::Unchecked;
    assert_eq!(next_action(row), Ok(Action::VerifyCurrentRevision));
    row.revision = Revision::Stale;
    row.retry_at = 125.;
    assert_eq!(next_action(row), Ok(Action::ReviewSuperseded));
}

#[test]
fn unpublished_recovery_cannot_pretend_its_checkpoint_completed() {
    let mut row = pending(Stage::Ready);
    row.registration = Registration::Verified;
    row.remote = Remote::Ready;
    row.checkpoint = Checkpoint::MappedAndAttested;
    assert_eq!(next_action(row), Ok(Action::HoldCheckpoint));
}

#[test]
fn every_crash_boundary_is_non_dispatchable_as_new_work() {
    for stage in [
        Stage::Uploading,
        Stage::Uncertain,
        Stage::Registered,
        Stage::Processing,
        Stage::Ready,
        Stage::Cleanup,
        Stage::Missing,
    ] {
        for registration in [
            Registration::None,
            Registration::Unverified,
            Registration::Verified,
        ] {
            for remote in [
                Remote::Unchecked,
                Remote::Unavailable,
                Remote::ConfirmedAbsent,
                Remote::Processing,
                Remote::Ready,
            ] {
                for checkpoint in [
                    Checkpoint::Unmapped,
                    Checkpoint::MappedAndAttested,
                    Checkpoint::Inconsistent,
                ] {
                    for has_pre_upload_inventory in [false, true] {
                        let row = Input {
                            registration,
                            remote,
                            checkpoint,
                            has_pre_upload_inventory,
                            ..pending(stage)
                        };
                        let action = next_action(row).unwrap();
                        assert!(
                            !matches!(
                                action,
                                Action::PrepareUnsent | Action::RefreshUnsentSnapshot
                            ),
                            "{row:?} dispatched a new send"
                        );
                        if action == Action::ReviewCleanup {
                            assert_eq!(stage, Stage::Cleanup);
                            assert_eq!(registration, Registration::Verified);
                            assert_eq!(remote, Remote::Ready);
                            assert_eq!(checkpoint, Checkpoint::MappedAndAttested);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn pending_labels_with_pre_send_inventory_still_hold_an_ambiguous_attempt() {
    for stage in [Stage::Pending, Stage::Blocked] {
        for remote in [Remote::Unchecked, Remote::ConfirmedAbsent] {
            for snapshot in [Snapshot::Verified, Snapshot::Changed] {
                let row = Input {
                    remote,
                    snapshot,
                    has_pre_upload_inventory: true,
                    ..pending(stage)
                };
                assert_eq!(next_action(row), Ok(Action::HoldAmbiguous), "{row:?}");
            }
        }
    }
}
