//! Two-UID synthetic-only extension for proving one tied-content merge.

use super::{
    BrowserWriterListener, IO_LIMIT, IsolatedOwner, Request, VERSION, json, request, respond,
};
use crate::import_writer::{DetachedImportError, tied_content_merge::apply_reviewed_bound_tie};
use rusqlite::TransactionBehavior;
use std::{
    env,
    path::{Path, PathBuf},
    time::Instant,
};

const INSTANCE: &str = "ff0123456789abcdef0123456789abcd";
const SERVICE_UID: u32 = 23001;
const CLIENT_UID: u32 = 23002;

#[test]
#[ignore = "requires synthetic disposable Linux two-UID fixture, never a live archive"]
fn smoke_distinct_uid_bound_tie_helper() {
    let root = PathBuf::from(env::var_os("MEMORY_BOUND_TIE_SYNTHETIC_ROOT").unwrap());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(root.parent().unwrap(), Path::new("/run"));
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-bound-tie-")
    );
    assert_eq!(rustix::process::geteuid().as_raw(), SERVICE_UID);
    let mut owner = IsolatedOwner::open_preprovisioned(&root.join("a"), CLIENT_UID).unwrap();
    let listener = BrowserWriterListener::bind(&owner, &root.join("s/w")).unwrap();

    let (intruder, _) = listener.listener.accept().unwrap();
    assert!(owner.authenticate_peer(&intruder).is_err());
    drop(intruder);

    for outcome in [None, Some(true), Some(false)] {
        let (mut client, _) = listener.listener.accept().unwrap();
        owner.authenticate_peer(&client).unwrap();
        let Request::Capture(packet) = request(&mut client, Instant::now() + IO_LIMIT).unwrap()
        else {
            panic!("test expected one bound merge case")
        };
        assert_eq!(packet.archive_instance_id, INSTANCE);
        assert_eq!(packet.conversations.len(), 1);
        assert_eq!(packet.conversations[0]["external_id"], "bound-append");
        owner.paths.check().unwrap();
        let tx = owner
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let marker: String = tx
            .query_row(
                "SELECT value FROM settings WHERE key='bound_tie_test_marker'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marker, json!("memory-bound-tie-test-only").to_string());
        assert_eq!(super::super::supported_identity(&tx).unwrap(), INSTANCE);
        assert_eq!(
            crate::import_writer::offline_state(&tx),
            Err(DetachedImportError::UnsupportedState),
        );
        let result = apply_reviewed_bound_tie(&tx, &packet.conversations);
        let response = match outcome {
            None => {
                assert_eq!(result, Err(DetachedImportError::RequiresReconciliation));
                tx.rollback().unwrap();
                json!({"version":VERSION,"error":"requires_reconciliation"})
            }
            Some(expected) => {
                assert_eq!(result.unwrap(), expected);
                owner.paths.check().unwrap();
                tx.commit().unwrap();
                owner.paths.check().unwrap();
                json!({
                    "version":VERSION,"archive_instance_id":INSTANCE,
                    "receipt": {
                        "conversations":1,"created":0,"updated":u8::from(expected),
                        "unchanged":u8::from(!expected),"capture_conflicts":1
                    }
                })
            }
        };
        respond(&mut client, response).unwrap();
    }
}
