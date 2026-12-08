//! No shipping socket operation. Exact typed prepare/commit over the guest
//! kernel's distinct UIDs; this fake adapter has no network or credentials.

use super::{
    BrowserWriterListener, IO_LIMIT, IsolatedOwner, VERSION, fill, invalid, json, respond,
};
use crate::import_writer::{
    DetachedImportError,
    bound_binding_guard::{BoundBindingFailure, ReviewedBoundAttempt},
    bound_receipt_review::{AdapterObservation, review},
    prepare_packet,
    reviewed_bound_pipeline::append,
};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::Value;
use std::{
    env,
    fs::File,
    io::{self, Read},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const ARCHIVE: &str = "ff0123456789abcdef0123456789abcd";
const NOTEBOOK: &str = "synthetic-bound-provider";
const SOURCE: &str = "synthetic-provider-alias";
const BODY: &[u8] = b"synthetic committed snapshot\n";
const SERVICE: u32 = 23001;
const CLIENT: u32 = 23002;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
enum ReceiptRequest {
    Prepare {
        version: u32,
        archive_instance_id: String,
        job: i64,
        conversations: Vec<Value>,
    },
    Commit {
        version: u32,
        archive_instance_id: String,
        ticket: String,
    },
}

fn packet(net: &mut UnixStream) -> io::Result<ReceiptRequest> {
    let deadline = Instant::now() + IO_LIMIT;
    let mut header = [0; 4];
    fill(net, &mut header, deadline)?;
    let size = u32::from_be_bytes(header) as usize;
    if !(1..=64 * 1024).contains(&size) {
        return Err(invalid());
    }
    let mut data = vec![0; size];
    fill(net, &mut data, deadline)?;
    net.set_read_timeout(Some(super::remaining(deadline)?))?;
    if net.read(&mut [0])? != 0 {
        return Err(invalid());
    }
    serde_json::from_slice(&data).map_err(|_| invalid())
}

fn ticket() -> String {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut bytes)
        .unwrap();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
#[ignore = "requires disposable Linux guest and real service/client UIDs"]
fn smoke_distinct_uid_bound_receipt_helper() {
    let root = PathBuf::from(env::var_os("MEMORY_BOUND_RECEIPT_SYNTHETIC_ROOT").unwrap());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(root.parent().unwrap(), Path::new("/run"));
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-bound-receipt-")
    );
    assert_eq!(rustix::process::geteuid().as_raw(), SERVICE);
    let mut owner = IsolatedOwner::open_preprovisioned(&root.join("a"), CLIENT).unwrap();
    let listener = BrowserWriterListener::bind(&owner, &root.join("s/w")).unwrap();
    let (foreign, _) = listener.listener.accept().unwrap();
    assert!(owner.authenticate_peer(&foreign).is_err());
    drop(foreign);

    let other = Connection::open_with_flags(
        root.join("a/archive.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    assert_eq!(
        owner
            .db
            .query_row(
                "SELECT value FROM settings WHERE key='bound_receipt_test_marker'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "\"receipt-guest-only\""
    );
    let mut previous = None;
    for phase in [
        "missing-job",
        "wrong-notebook",
        "wrong-source",
        "wrong-snapshot",
        "not-ready",
        "wrong-ticket",
        "wrong-archive",
        "expired",
        "queue-aba",
        "stable",
        "replay",
    ] {
        let (mut read, _) = listener.listener.accept().unwrap();
        owner.authenticate_peer(&read).unwrap();
        if phase == "replay" {
            let ReceiptRequest::Commit { ticket, .. } = packet(&mut read).unwrap() else {
                panic!("expected replay");
            };
            assert_eq!(Some(ticket), previous);
            respond(
                &mut read,
                json!({"version":VERSION,"error":"ticket_required"}),
            )
            .unwrap();
            continue;
        }
        let ReceiptRequest::Prepare {
            version,
            archive_instance_id,
            job,
            conversations,
        } = packet(&mut read).unwrap()
        else {
            panic!("expected prepare");
        };
        assert_eq!(version, VERSION);
        assert_eq!(archive_instance_id, ARCHIVE);
        let records = prepare_packet(&conversations).unwrap();
        let [conversation] = records.as_slice() else {
            panic!("expected one reviewed capture");
        };
        let paths = &owner.paths;
        paths.check().unwrap();
        let total = owner.db.total_changes();
        let examined = ReviewedBoundAttempt::arm_with(&mut owner.db, ARCHIVE, |tx| {
            review(tx, job, &conversation.id)
        });
        if phase == "missing-job" {
            assert!(matches!(examined, Err(BoundBindingFailure::Unverified)));
            respond(
                &mut read,
                json!({"version":VERSION,"error":"receipt_unverified"}),
            )
            .unwrap();
            continue;
        }
        let (attempt, proof) = examined.unwrap();
        let observation = AdapterObservation {
            notebook: if phase == "wrong-notebook" {
                "synthetic-unowned-provider"
            } else {
                NOTEBOOK
            },
            source: if phase == "wrong-source" {
                "synthetic-other-source"
            } else {
                SOURCE
            },
            snapshot: if phase == "wrong-snapshot" {
                b"substituted"
            } else {
                BODY
            },
            ready: phase != "not-ready",
        };
        if !proof.matches(observation) {
            assert!(matches!(
                phase,
                "wrong-notebook" | "wrong-source" | "wrong-snapshot" | "not-ready"
            ));
            respond(
                &mut read,
                json!({"version":VERSION,"error":"receipt_unverified"}),
            )
            .unwrap();
            continue;
        }
        let issued = ticket();
        let deadline = Instant::now()
            + if phase == "expired" {
                Duration::ZERO
            } else {
                Duration::from_secs(6)
            };
        respond(
            &mut read,
            json!({"version":VERSION,"archive_instance_id":ARCHIVE,"ticket":issued}),
        )
        .unwrap();
        drop(read);
        // Independent writer alters then restores the exact cleanup state. A
        // final-state-only receipt check would miss this between read and write.
        if phase == "queue-aba" {
            other
                .execute("UPDATE sync_jobs SET attempts=attempts+1 WHERE id=1", [])
                .unwrap();
            other
                .execute("UPDATE sync_jobs SET attempts=attempts-1 WHERE id=1", [])
                .unwrap();
        }
        if phase == "stable" {
            // A separate non-client credential tries the actual issued ticket.
            // The listener must deny before reading any frame, and the original
            // authorized client can still spend the ticket.
            let (foreign, _) = listener.listener.accept().unwrap();
            let peer = super::super::socket_peercred(&foreign)
                .unwrap()
                .uid
                .as_raw();
            assert_ne!(peer, CLIENT);
            drop(foreign);
        }
        // One ticket, one terminal attempt. A wrong/expired attempt cannot
        // keep the old authority alive, nor substitute a capture or job.
        let (mut commit, _) = listener.listener.accept().unwrap();
        let peer = super::super::socket_peercred(&commit).unwrap().uid.as_raw();
        assert_eq!(peer, CLIENT);
        let ReceiptRequest::Commit {
            version,
            archive_instance_id,
            ticket,
        } = packet(&mut commit).unwrap()
        else {
            panic!("expected commit");
        };
        if version != VERSION
            || archive_instance_id != ARCHIVE
            || ticket != issued
            || Instant::now() >= deadline
        {
            assert!(matches!(
                phase,
                "wrong-ticket" | "wrong-archive" | "expired"
            ));
            drop(attempt);
            respond(
                &mut commit,
                json!({"version":VERSION,"error":"ticket_required"}),
            )
            .unwrap();
            continue;
        }
        let result = attempt.commit_if_unchanged(|tx| {
            paths.check()?;
            if review(tx, job, &conversation.id)? != proof {
                return Err(DetachedImportError::RequiresReconciliation);
            }
            let receipt = append(tx, &conversations)?;
            // This verified receipt must still be owned after local append;
            // neither the remote provider nor its queue is updated.
            if review(tx, job, &conversation.id)? != proof {
                return Err(DetachedImportError::RequiresReconciliation);
            }
            paths.check()?;
            Ok(receipt)
        });
        let response = if phase == "queue-aba" {
            assert_eq!(result, Err(BoundBindingFailure::ScopeChanged));
            assert_eq!(owner.db.total_changes(), total);
            json!({"version":VERSION,"error":"receipt_scope_changed","retryable":true})
        } else {
            assert_eq!(phase, "stable");
            let receipt = result.unwrap();
            previous = Some(issued);
            json!({"version":VERSION,"archive_instance_id":ARCHIVE,
                "receipt":{"conversations":receipt.conversations,"created":receipt.created,
                    "updated":receipt.updated,"unchanged":receipt.unchanged}})
        };
        respond(&mut commit, response).unwrap();
    }
}
