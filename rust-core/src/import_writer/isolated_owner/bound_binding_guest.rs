//! Test-only witness for stale bound NotebookLM identity and same-value ABA.

use super::{
    BrowserWriterListener, IO_LIMIT, IsolatedOwner, Request, VERSION, json, request, respond,
};
use crate::import_writer::{
    DetachedImportError,
    bound_binding_guard::{BoundBindingFailure, ReviewedBoundAttempt},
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
#[ignore = "requires a disposable guest fixture and real distinct service/client UIDs"]
fn smoke_distinct_uid_bound_binding_helper() {
    let root = PathBuf::from(env::var_os("MEMORY_BOUND_BINDING_SYNTHETIC_ROOT").unwrap());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(root.parent().unwrap(), Path::new("/run"));
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-bound-binding-")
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
    for change in ["swap", "restore", "stable"] {
        let (mut socket, _) = listener.listener.accept().unwrap();
        owner.authenticate_peer(&socket).unwrap();
        let Request::Capture(packet) = request(&mut socket, Instant::now() + IO_LIMIT).unwrap()
        else {
            panic!("test expected an empty synthetic capture")
        };
        assert_eq!(packet.archive_instance_id, INSTANCE);
        assert!(packet.conversations.is_empty());
        owner.paths.check().unwrap();
        let marker: String = owner
            .db
            .query_row(
                "SELECT value FROM settings WHERE key='bound_binding_test_marker'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(marker, json!("memory-bound-binding-test-only").to_string());
        let before = owner.db.total_changes();
        let attempt = ReviewedBoundAttempt::arm(&mut owner.db, INSTANCE).unwrap();
        if change != "stable" {
            // A genuinely separate SQLite connection commits while the
            // armed owner has released its read transaction. The ABA variant
            // returns the initial SQL bytes in a second committed write.
            other
                .execute(
                    "UPDATE settings SET value=? WHERE key='notebook_id'",
                    [DIFFERENT],
                )
                .unwrap();
        }
        if change == "restore" {
            other
                .execute(
                    "UPDATE settings SET value=? WHERE key='notebook_id'",
                    [ORIGINAL],
                )
                .unwrap();
        }

        let paths = &owner.paths;
        let invoked = Cell::new(false);
        let result = attempt.commit_if_unchanged(|tx| {
            invoked.set(true);
            paths.check()?;
            tx.execute(
                "INSERT INTO checkpoints VALUES ('bound-witness-probe','fixture only')",
                [],
            )
            .map_err(crate::import_writer::storage)?;
            Ok(())
        });
        let response = if change == "stable" {
            assert_eq!(result, Ok(()));
            assert!(invoked.get());
            assert_eq!(owner.db.total_changes(), before + 1);
            json!({"version":VERSION,"archive_instance_id":INSTANCE,
                "receipt":{"conversations":0,"created":0,"updated":0,"unchanged":0}})
        } else {
            assert_eq!(result, Err(BoundBindingFailure::ScopeChanged));
            assert!(!invoked.get());
            assert_eq!(owner.db.total_changes(), before);
            if change == "swap" {
                other
                    .execute(
                        "UPDATE settings SET value=? WHERE key='notebook_id'",
                        [ORIGINAL],
                    )
                    .unwrap();
            }
            json!({"version":VERSION,"error":"provider_binding_changed","retryable":true})
        };
        let bound: String = owner
            .db
            .query_row(
                "SELECT value FROM settings WHERE key='notebook_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bound, ORIGINAL);
        owner.paths.check().unwrap();
        respond(&mut socket, response).unwrap();
    }
    let tx = owner.db.transaction().unwrap();
    assert_eq!(
        crate::import_writer::offline_state(&tx),
        Err(DetachedImportError::UnsupportedState)
    );
    tx.rollback().unwrap();
}
