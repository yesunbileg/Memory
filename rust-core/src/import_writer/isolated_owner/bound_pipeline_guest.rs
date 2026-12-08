//! One guest-only authenticated bound path from fresh binding review to commit.

use super::{
    BrowserWriterListener, IO_LIMIT, IsolatedOwner, Request, VERSION, json, request, respond,
};
use crate::import_writer::{
    DetachedImportError,
    bound_binding_guard::{BoundBindingFailure, ReviewedBoundAttempt},
    reviewed_bound_pipeline::{Resolved, apply_reviewed_bound_browser},
};
use rusqlite::{Connection, OpenFlags};
use std::{
    cell::Cell,
    env,
    path::{Path, PathBuf},
    time::Instant,
};

const INSTANCE: &str = "ff0123456789abcdef0123456789abcd";
const ORIGINAL: &str = "\"synthetic-bound-provider\"";
const DIFFERENT: &str = "\"synthetic-swapped-provider\"";
const SERVICE_UID: u32 = 23001;
const CLIENT_UID: u32 = 23002;

#[test]
#[ignore = "requires synthetic disposable Linux two-UID fixture, never a live archive"]
fn smoke_distinct_uid_bound_pipeline_helper() {
    let root = PathBuf::from(env::var_os("MEMORY_BOUND_PIPELINE_SYNTHETIC_ROOT").unwrap());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(root.parent().unwrap(), Path::new("/run"));
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-bound-pipeline-")
    );
    assert_eq!(rustix::process::geteuid().as_raw(), SERVICE_UID);
    let mut owner = IsolatedOwner::open_preprovisioned(&root.join("a"), CLIENT_UID).unwrap();
    let listener = BrowserWriterListener::bind(&owner, &root.join("s/w")).unwrap();

    let (unauthorized, _) = listener.listener.accept().unwrap();
    assert!(owner.authenticate_peer(&unauthorized).is_err());
    drop(unauthorized);
    let other = Connection::open_with_flags(
        root.join("a/archive.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    for case in [
        "append-aba",
        "append",
        "edit-swap",
        "edit-rollback",
        "edit",
        "tie",
        "replay",
    ] {
        let (mut socket, _) = listener.listener.accept().unwrap();
        owner.authenticate_peer(&socket).unwrap();
        let Request::Capture(packet) = request(&mut socket, Instant::now() + IO_LIMIT).unwrap()
        else {
            panic!("test expected an authenticated synthetic capture")
        };
        assert_eq!(packet.archive_instance_id, INSTANCE);
        assert_eq!(packet.conversations.len(), 1);
        assert_eq!(packet.conversations[0]["external_id"], "bound-append");
        owner.paths.check().unwrap();
        let marker: String = owner
            .db
            .query_row(
                "SELECT value FROM settings WHERE key='bound_pipeline_test_marker'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marker, json!("memory-bound-pipeline-test-only").to_string());

        let prior_changes = owner.db.total_changes();
        let attempt = ReviewedBoundAttempt::arm(&mut owner.db, INSTANCE).unwrap();
        if matches!(case, "append-aba" | "edit-swap") {
            other
                .execute(
                    "UPDATE settings SET value=? WHERE key='notebook_id'",
                    [DIFFERENT],
                )
                .unwrap();
        }
        if case == "append-aba" {
            other
                .execute(
                    "UPDATE settings SET value=? WHERE key='notebook_id'",
                    [ORIGINAL],
                )
                .unwrap();
        }
        let invoked = Cell::new(false);
        let paths = &owner.paths;
        let result = attempt.commit_if_unchanged(|tx| {
            invoked.set(true);
            paths.check()?;
            let selected = apply_reviewed_bound_browser(tx, &packet.conversations)?;
            if case == "edit-rollback" {
                assert!(matches!(selected, Resolved::Edit(_)));
                assert!(tx.total_changes() > prior_changes);
                return Err(DetachedImportError::Storage);
            }
            paths.check()?;
            Ok(selected)
        });
        let reply = match case {
            "append-aba" | "edit-swap" => {
                assert_eq!(result, Err(BoundBindingFailure::ScopeChanged));
                assert!(!invoked.get());
                assert_eq!(owner.db.total_changes(), prior_changes);
                if case == "edit-swap" {
                    other
                        .execute(
                            "UPDATE settings SET value=? WHERE key='notebook_id'",
                            [ORIGINAL],
                        )
                        .unwrap();
                }
                json!({"version":VERSION,"error":"provider_binding_changed","retryable":true})
            }
            "edit-rollback" => {
                assert_eq!(result, Err(BoundBindingFailure::MutationFailed));
                assert!(invoked.get());
                json!({"version":VERSION,"error":"fixture_rollback"})
            }
            "append" | "edit" => {
                let selected = result.unwrap();
                let receipt = match selected {
                    Resolved::Append(r) if case == "append" => r,
                    Resolved::Edit(r) if case == "edit" => r,
                    _ => panic!("unexpected selected candidate"),
                };
                json!({"version":VERSION, "archive_instance_id":INSTANCE,
                    "receipt":{"conversations":receipt.conversations,"created":receipt.created,
                    "updated":receipt.updated,"unchanged":receipt.unchanged}})
            }
            "tie" | "replay" => {
                let retained = case == "tie";
                assert_eq!(result, Ok(Resolved::Tie { retained }));
                if !retained {
                    assert_eq!(owner.db.total_changes(), prior_changes);
                }
                json!({"version":VERSION, "archive_instance_id":INSTANCE,
                    "receipt":{"conversations":1,"created":0,"updated":u8::from(retained),
                    "unchanged":u8::from(!retained),"capture_conflicts":1}})
            }
            _ => unreachable!(),
        };
        owner.paths.check().unwrap();
        respond(&mut socket, reply).unwrap();
    }
}
