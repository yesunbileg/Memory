//! Generated-host rehearsal only. No shipping service dispatch or provider I/O.

use super::{
    BrowserWriterListener, IO_LIMIT, IsolatedOwner, Lookup, Request, VERSION, request, respond,
};
use crate::import_writer::{
    DetachedImportError,
    bound_binding_guard::{BoundBindingFailure, ReviewedBoundAttempt},
    bound_receipt_review::{AdapterObservation, review},
    prepare_packet,
    reviewed_bound_pipeline::append,
};
use rusqlite::{Connection, OpenFlags, Transaction};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Instant,
};

const ARCHIVE: &str = "ff0123456789abcdef0123456789abcd";
const NOTEBOOK: &str = "synthetic-bound-provider";
const SOURCE: &str = "synthetic-provider-alias";
const BODY: &[u8] = b"synthetic committed snapshot\n";
const SERVICE: u32 = 23001;
const CLIENT: u32 = 23002;
const INITIAL: &[&str] = &[
    "capture-disabled",
    "auto-enabled",
    "foreign-principal",
    "wrong-provider",
    "queue-aba",
    "lost-ack",
];
const RECOVERY: &[&str] = &["replay", "replay-byte-variant"];

fn normalized_hash(known: &[Value]) -> String {
    format!("{:x}", Sha256::digest(serde_json::to_vec(known).unwrap()))
}

fn explicitly_off(tx: &Transaction<'_>) -> crate::import_writer::Result<()> {
    let value: String = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key='tui_auto_sync'",
            [],
            |r| r.get(0),
        )
        .map_err(|_| DetachedImportError::RequiresReconciliation)?;
    (value == "false")
        .then_some(())
        .ok_or(DetachedImportError::RequiresReconciliation)
}

#[test]
#[ignore = "requires disposable Linux guest and real service/client UIDs"]
fn smoke_generated_browser_bound_receipt_helper() {
    let root = PathBuf::from(env::var_os("MEMORY_BOUND_HOST_TEST_ROOT").unwrap());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(root.parent().unwrap(), Path::new("/run"));
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-bound-host-")
    );
    assert_eq!(rustix::process::geteuid().as_raw(), SERVICE);
    let mut owner = IsolatedOwner::open_preprovisioned(&root.join("a"), CLIENT).unwrap();
    let listener = BrowserWriterListener::bind(&owner, &root.join("s/w")).unwrap();
    assert_eq!(
        owner
            .db
            .query_row(
                "SELECT value FROM settings WHERE key='bound_host_test_marker'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "\"generated-host-guest-only\""
    );
    let other = Connection::open_with_flags(
        root.join("a/archive.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    let projection_witness = root.join("s/normalized-audit.sha");
    let restarting = env::var("MEMORY_BOUND_HOST_TEST_PHASE").as_deref() == Ok("recovery");
    let phases = if restarting { RECOVERY } else { INITIAL };
    let prior = if restarting {
        Some(fs::read_to_string(&projection_witness).unwrap())
    } else {
        assert!(!projection_witness.exists());
        None
    };
    let denied = || json!({"version":VERSION,"error":"requires_reconciliation"});
    let mut captures = 0;
    let mut foreign = 0;
    for _ in 0..40 {
        let (mut peer, _) = listener.listener.accept().unwrap();
        if owner.authenticate_peer(&peer).is_err() {
            foreign += 1;
            continue;
        }
        match request(&mut peer, Instant::now() + IO_LIMIT).unwrap() {
            Request::Lookup(lookup @ (Lookup::Identity { .. } | Lookup::Check { .. })) => {
                // Shipping readiness is intentionally closed for this owner.
                // An isolated fixture supplies its own verified read label.
                assert_eq!(
                    owner.describe_archive(),
                    Err(DetachedImportError::UnsupportedState)
                );
                owner.paths.check().unwrap();
                let tx = owner.db.transaction().unwrap();
                crate::valid_archive(&tx).unwrap();
                let stored: String = tx
                    .query_row(
                        "SELECT value FROM settings WHERE key='archive_instance_id'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let stored = serde_json::from_str::<String>(&stored).unwrap();
                assert_eq!(stored, ARCHIVE);
                tx.rollback().unwrap();
                owner.paths.check().unwrap();
                let matches = match lookup {
                    Lookup::Check {
                        archive_instance_id,
                        ..
                    } => archive_instance_id == stored,
                    Lookup::Identity { .. } => true,
                    _ => unreachable!(),
                };
                let reply = if matches {
                    json!({"version":VERSION,"status":"ok","archive_instance_id":stored})
                } else {
                    json!({"version":VERSION,"error":"archive_changed"})
                };
                respond(&mut peer, reply).unwrap();
            }
            Request::Capture(packet) => {
                assert_eq!(packet.version, VERSION);
                assert_eq!(packet.archive_instance_id, ARCHIVE);
                let phase = phases[captures];
                captures += 1;
                let paths = &owner.paths;
                paths.check().unwrap();
                let total = owner.db.total_changes();
                let projection = normalized_hash(&packet.conversations);
                if let Some(prior) = prior.as_deref() {
                    // The owner cannot distinguish these two framed inputs
                    // via the shipping normalized service envelope.
                    assert_eq!(projection, prior);
                }
                let records = prepare_packet(&packet.conversations).unwrap();
                let [record] = records.as_slice() else {
                    panic!("expected one browser capture");
                };
                assert_eq!(record.platform, "chatgpt");
                assert!(record.account.starts_with("browser-principal-v1:"));
                // The server owns the allow/deny decision and job reference.
                // The unchanged native capture envelope supplies neither.
                if phase == "capture-disabled" {
                    respond(&mut peer, denied()).unwrap();
                    continue;
                }
                if phase == "auto-enabled" {
                    other
                        .execute(
                            "UPDATE settings SET value='true' WHERE key='tui_auto_sync'",
                            [],
                        )
                        .unwrap();
                }
                let armed = ReviewedBoundAttempt::arm_with(&mut owner.db, ARCHIVE, |tx| {
                    explicitly_off(tx)?;
                    review(tx, 1, &record.id)
                });
                if phase == "auto-enabled" {
                    assert!(matches!(armed, Err(BoundBindingFailure::Unverified)));
                    other
                        .execute(
                            "UPDATE settings SET value='false' WHERE key='tui_auto_sync'",
                            [],
                        )
                        .unwrap();
                    respond(&mut peer, denied()).unwrap();
                    continue;
                }
                if phase == "foreign-principal" {
                    assert!(matches!(armed, Err(BoundBindingFailure::Unverified)));
                    respond(&mut peer, denied()).unwrap();
                    continue;
                }
                let (attempt, proof) = armed.unwrap();
                // Test-owned synthetic observation; no raw client assertions
                // or live provider credentials/calls participate.
                let observation = AdapterObservation {
                    notebook: if phase == "wrong-provider" {
                        "other-synthetic-notebook"
                    } else {
                        NOTEBOOK
                    },
                    source: SOURCE,
                    snapshot: BODY,
                    ready: true,
                };
                if phase == "wrong-provider" {
                    assert!(!proof.matches(observation));
                    respond(&mut peer, denied()).unwrap();
                    continue;
                }
                assert!(proof.matches(observation));
                if phase == "queue-aba" {
                    other
                        .execute("UPDATE sync_jobs SET attempts=attempts+1 WHERE id=1", [])
                        .unwrap();
                    other
                        .execute("UPDATE sync_jobs SET attempts=attempts-1 WHERE id=1", [])
                        .unwrap();
                }
                let result = attempt.commit_if_unchanged(|tx| {
                    paths.check()?;
                    explicitly_off(tx)?;
                    if review(tx, 1, &record.id)? != proof {
                        return Err(DetachedImportError::RequiresReconciliation);
                    }
                    let receipt = append(tx, &packet.conversations)?;
                    explicitly_off(tx)?;
                    if review(tx, 1, &record.id)? != proof {
                        return Err(DetachedImportError::RequiresReconciliation);
                    }
                    paths.check()?;
                    Ok(receipt)
                });
                match phase {
                    "queue-aba" => {
                        assert_eq!(result, Err(BoundBindingFailure::ScopeChanged));
                        assert_eq!(owner.db.total_changes(), total);
                        respond(&mut peer, denied()).unwrap();
                    }
                    "lost-ack" => {
                        let receipt = result.unwrap();
                        assert_eq!(
                            (
                                receipt.conversations,
                                receipt.created,
                                receipt.updated,
                                receipt.unchanged
                            ),
                            (1, 0, 1, 0)
                        );
                        // Audit only: this intentionally isn't a durable
                        // authorization to return the committed receipt.
                        let mut witness = OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(&projection_witness)
                            .unwrap();
                        witness.write_all(projection.as_bytes()).unwrap();
                        witness.sync_all().unwrap();
                        // Actual commit followed by EOF and process shutdown.
                        break;
                    }
                    "replay" | "replay-byte-variant" => {
                        assert_eq!(result, Err(BoundBindingFailure::MutationFailed));
                        assert_eq!(owner.db.total_changes(), total);
                        respond(&mut peer, denied()).unwrap();
                        if captures == phases.len() {
                            break;
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => panic!("unexpected synthetic host operation"),
        }
    }
    assert_eq!(foreign, usize::from(!restarting));
    assert_eq!(captures, phases.len());
}
