//! Synthetic-only rehearsal of a single bound append contract.
//! This module and its bypass of offline admission are absent from the writer binary.

use super::{
    BrowserWriterListener, IO_LIMIT, IsolatedOwner, Request, VERSION, json, request, respond,
};
use crate::import_writer::{apply_exact_prepared_rows, prepare_packet, write_settings};
use rusqlite::TransactionBehavior;
use std::{env, path::PathBuf, time::Instant};

const MARKER: &str = "memory-bound-append-test-only";
const INSTANCE: &str = "ff0123456789abcdef0123456789abcd";
const CLIENT_UID: u32 = 23002;
const SERVICE_UID: u32 = 23001;

#[test]
#[ignore = "requires synthetic disposable Linux two-UID fixture, never a live archive"]
fn smoke_distinct_uid_bound_append_helper() {
    let root = PathBuf::from(env::var_os("MEMORY_BOUND_APPEND_SYNTHETIC_ROOT").unwrap());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(root.parent().unwrap(), std::path::Path::new("/run"));
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-bound-append-")
    );
    assert_eq!(rustix::process::geteuid().as_raw(), SERVICE_UID);
    let mut owner = IsolatedOwner::open_preprovisioned(&root.join("a"), CLIENT_UID).unwrap();
    let listener = BrowserWriterListener::bind(&owner, &root.join("s/w")).unwrap();

    let (intruder, _) = listener.listener.accept().unwrap();
    assert!(owner.authenticate_peer(&intruder).is_err());
    drop(intruder);
    let (mut client, _) = listener.listener.accept().unwrap();
    owner.authenticate_peer(&client).unwrap();
    let Request::Capture(packet) = request(&mut client, Instant::now() + IO_LIMIT).unwrap() else {
        panic!("test expected one synthetic append")
    };
    assert_eq!(packet.archive_instance_id, INSTANCE);
    let records = prepare_packet(&packet.conversations).unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.platform, "chatgpt");
    assert_eq!(record.account, "synthetic");
    assert_eq!(record.external_id, "bound-append");
    assert_eq!(record.messages.len(), 3);
    owner.paths.check().unwrap();
    write_settings(&owner.db, "wal").unwrap();
    let tx = owner
        .db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    crate::valid_archive(&tx).unwrap();
    let marker: String = tx
        .query_row(
            "SELECT value FROM settings WHERE key='bound_append_test_marker'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(marker, json!(MARKER).to_string());
    assert_eq!(super::super::supported_identity(&tx).unwrap(), INSTANCE);
    let old_count: usize = tx
        .query_row(
            "SELECT count(*) FROM messages WHERE conversation_id=?1",
            [&record.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(old_count, 2);
    // Explicitly demonstrate why this fixture is *not* production admissible.
    assert_eq!(
        crate::import_writer::offline_state(&tx),
        Err(crate::import_writer::DetachedImportError::UnsupportedState),
    );

    let summary = apply_exact_prepared_rows(&tx, &records).unwrap();
    assert_eq!(
        (summary.inserted, summary.appended, summary.exact_replays),
        (0, 1, 0)
    );
    let invalidated = tx
        .execute(
            "UPDATE main.segments SET content_hash='' WHERE state='open' AND id IN (
             SELECT sm.segment_id FROM main.segment_messages sm
             JOIN main.messages m ON m.id=sm.message_id
             WHERE m.conversation_id=?1)",
            [&record.id],
        )
        .unwrap();
    assert_eq!(invalidated, 1);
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
}
