//! Guest-only extension of the isolated socket for the exact text-edit rehearsal.

use super::{
    BrowserWriterListener, IO_LIMIT, IsolatedOwner, Request, VERSION, json, request, respond,
};
use crate::import_writer::{
    DetachedImportError, exact_content_edit::apply_reviewed_bound_content_edit,
};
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
fn smoke_distinct_uid_bound_edit_helper() {
    let root = PathBuf::from(env::var_os("MEMORY_BOUND_EDIT_SYNTHETIC_ROOT").unwrap());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(root.parent().unwrap(), Path::new("/run"));
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-bound-edit-")
    );
    assert_eq!(rustix::process::geteuid().as_raw(), SERVICE_UID);
    let mut owner = IsolatedOwner::open_preprovisioned(&root.join("a"), CLIENT_UID).unwrap();
    let listener = BrowserWriterListener::bind(&owner, &root.join("s/w")).unwrap();

    let (intruder, _) = listener.listener.accept().unwrap();
    assert!(owner.authenticate_peer(&intruder).is_err());
    drop(intruder);

    for accept in [false, false, true] {
        let (mut client, _) = listener.listener.accept().unwrap();
        owner.authenticate_peer(&client).unwrap();
        let Request::Capture(packet) = request(&mut client, Instant::now() + IO_LIMIT).unwrap()
        else {
            panic!("test expected a synthetic edit")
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
                "SELECT value FROM settings WHERE key='bound_edit_test_marker'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(marker, json!("memory-bound-edit-test-only").to_string());
        assert_eq!(super::super::supported_identity(&tx).unwrap(), INSTANCE);
        assert_eq!(
            crate::import_writer::offline_state(&tx),
            Err(DetachedImportError::UnsupportedState),
        );
        let result = apply_reviewed_bound_content_edit(&tx, &packet.conversations);
        if accept {
            let receipt = result.unwrap();
            assert_eq!(
                (receipt.created, receipt.updated, receipt.unchanged),
                (0, 1, 0)
            );
            owner.paths.check().unwrap();
            tx.commit().unwrap();
            owner.paths.check().unwrap();
            respond(
                &mut client,
                json!({
                    "version":VERSION, "archive_instance_id":INSTANCE,
                    "receipt":{"conversations":1,"created":0,"updated":1,"unchanged":0},
                }),
            )
            .unwrap();
        } else {
            assert_eq!(result, Err(DetachedImportError::RequiresReconciliation));
            tx.rollback().unwrap();
            respond(
                &mut client,
                json!({"version":VERSION,"error":"requires_reconciliation"}),
            )
            .unwrap();
        }
    }
}
