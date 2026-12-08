#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

// Synthetic executable coverage of the opt-in retry journal route.
// No Python runtime, provider, credentials, or live archive is involved.
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::Connection;
use rustix::fs::{FlockOperation, MemfdFlags, SealFlags, fcntl_add_seals, flock, memfd_create};
use serde_json::{Value, json};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn private_file(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
}

fn fixture() -> (Scratch, PathBuf, Connection, File) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "memory-sync-failure-{}-{nonce}",
        std::process::id()
    ));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let scratch = Scratch(dir.canonicalize().unwrap());
    let path = scratch.0.join("archive.sqlite");
    drop(private_file(&path));
    let db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
         PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;
         INSERT INTO segments(id,state,revision,created_at,content_hash)
         VALUES('SEG-001','sealed',2,'synthetic','hash');
         INSERT INTO source_map VALUES('SEG-001','fake-old',1);
         INSERT INTO registered_sources VALUES('fake-source');
         INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id,
                              old_source_ids,attempts,next_attempt,error,
                              prior_source_ids,failure_phase)
         VALUES(1,'SEG-001',2,'fixture','processing','fake-source',
                '[\"fake-old\"]',2,0,NULL,'[]','finalize_uncertain');",
    )
    .unwrap();
    let lock = private_file(&scratch.0.join("archive.sqlite.sync.lock"));
    flock(&lock, FlockOperation::LockExclusive).unwrap();
    (scratch, path, db, lock)
}

fn request(path: &Path) -> Value {
    let meta = path.metadata().unwrap();
    json!({
        "version": 1, "archive": path, "device": meta.dev(), "inode": meta.ino(),
        "id": 1, "segment": "SEG-001", "revision": 2, "title": "fixture",
        "stage": "processing", "attempts": 2, "deadline_bits": 0.0_f64.to_bits(),
        "error": null, "failure_phase": "finalize_uncertain", "source": "fake-source",
        "prior_sources": "[]", "old_sources": "[\"fake-old\"]",
        "failed_at_bits": 10.25_f64.to_bits(), "kind": "UploadUncertain"
    })
}

fn invoke(packet: &Value, lock: Option<&File>, name: &str, sealed: bool, discard: bool) -> Output {
    // The test binary has exactly one test, so this intentionally inheritable
    // request descriptor cannot leak to a sibling test's concurrently spawned child.
    let mut fd = File::from(memfd_create(name, MemfdFlags::ALLOW_SEALING).unwrap());
    fd.write_all(&serde_json::to_vec(packet).unwrap()).unwrap();
    if sealed {
        fcntl_add_seals(
            &fd,
            SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
        )
        .unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_memory-rust-sync-clock"));
    command
        .arg("--record-sync-failure")
        .arg(fd.as_raw_fd().to_string())
        .stdin(match lock {
            Some(file) => Stdio::from(file.try_clone().unwrap()),
            None => Stdio::null(),
        })
        .stderr(Stdio::piped());
    if discard {
        command.stdout(Stdio::null());
    }
    command.output().unwrap()
}

const MEMFD: &str = "memory-failure-journal";

fn reply(out: Output) -> Value {
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn refused(out: Output) {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
}

fn row(db: &Connection) -> Value {
    db.query_row(
        "SELECT json_array(stage,attempts,next_attempt,error,failure_phase,
                          new_source_id,prior_source_ids,old_source_ids)
         FROM sync_jobs WHERE id=1",
        [],
        |r| r.get::<_, String>(0),
    )
    .map(|s| serde_json::from_str(&s).unwrap())
    .unwrap()
}

fn receipt(attempts: i64, deadline: f64, action: &str) -> Value {
    json!({
        "version": 1, "status": "committed", "action": action,
        "attempts": attempts, "next_bits": deadline.to_bits()
    })
}

#[test]
fn sealed_request_owner_fence_exact_receipt_and_replay() {
    let (scratch, path, db, lock) = fixture();
    let original = request(&path);
    let before = row(&db);
    let conflict = json!({"version": 1, "status": "conflict"});

    refused(invoke(&original, Some(&lock), MEMFD, false, false));
    refused(invoke(&original, Some(&lock), "wrong-memfd", true, false));
    refused(invoke(&original, None, MEMFD, true, false));
    // Correct lock inode but a separate open file description without ownership.
    let unheld = File::open(scratch.0.join("archive.sqlite.sync.lock")).unwrap();
    refused(invoke(&original, Some(&unheld), MEMFD, true, false));
    let mut wrong = original.clone();
    wrong["inode"] = json!(0);
    refused(invoke(&wrong, Some(&lock), MEMFD, true, false));
    assert_eq!(row(&db), before);

    let mut stale = original.clone();
    stale["attempts"] = json!(1);
    assert_eq!(
        reply(invoke(&stale, Some(&lock), MEMFD, true, false)),
        conflict
    );
    assert_eq!(row(&db), before);
    assert_eq!(
        reply(invoke(&original, Some(&lock), MEMFD, true, false)),
        receipt(3, 130.25, "retry_continue")
    );
    let committed = json!([
        "processing",
        3,
        130.25,
        "UploadUncertain",
        "finalize_uncertain",
        "fake-source",
        "[]",
        "[\"fake-old\"]"
    ]);
    assert_eq!(row(&db), committed);
    assert_eq!(
        reply(invoke(&original, Some(&lock), MEMFD, true, false)),
        conflict
    );
    assert_eq!(row(&db), committed);

    // Simulate a caller with a refreshed snapshot and a lost acknowledgement.
    // The discarded response models loss after commit, not a real crash.
    let mut next = original.clone();
    next["attempts"] = json!(3);
    next["deadline_bits"] = json!(130.25_f64.to_bits());
    next["error"] = json!("UploadUncertain");
    next["failed_at_bits"] = json!(200.5_f64.to_bits());
    next["kind"] = json!("auth_required");
    let lost = invoke(&next, Some(&lock), MEMFD, true, true);
    assert!(lost.status.success());
    assert!(lost.stdout.is_empty());
    let after_loss = json!([
        "processing",
        4,
        440.5,
        "auth_required",
        "finalize_uncertain",
        "fake-source",
        "[]",
        "[\"fake-old\"]"
    ]);
    assert_eq!(row(&db), after_loss);
    assert_eq!(
        reply(invoke(&next, Some(&lock), MEMFD, true, false)),
        conflict
    );
    assert_eq!(row(&db), after_loss);

    // A separate fake cleanup transition changes the stage and witnesses.
    // An old snapshot must not journal even if the attempt counter matches.
    db.execute_batch(
        "UPDATE sync_jobs SET stage='pending',new_source_id=NULL,failure_phase=NULL
         WHERE id=1",
    )
    .unwrap();
    let after_cleanup = row(&db);
    let mut after = next.clone();
    after["attempts"] = json!(4);
    after["deadline_bits"] = json!(440.5_f64.to_bits());
    after["error"] = json!("auth_required");
    after["failed_at_bits"] = json!(500.0_f64.to_bits());
    after["kind"] = json!("failed_source_cleanup");
    assert_eq!(
        reply(invoke(&after, Some(&lock), MEMFD, true, false)),
        conflict
    );
    assert_eq!(row(&db), after_cleanup);

    // Normal Python code mapping: these cases are admitted for ordinary
    // Markdown only. Docs/manual review, cancellation and outbound conflicts
    // have separate control flow and must not enter this wire.
    after["stage"] = json!("pending");
    after["source"] = Value::Null;
    after["failure_phase"] = Value::Null;
    for excluded in [
        "docs_web_auth_required",
        "docs_web_reconciliation_required",
        "docs_web_unavailable",
        "docs_web_brave_required",
        "docs_web_uncertain",
        "docs_web_not_sent",
        "docs_web_conflict",
        "docs_web_create_uncertain",
        "docs_web_title_unconfirmed",
        "docs_web_link_uncertain",
        "outbound_snapshot_conflict",
        "CancelledError",
        "raw private exception text",
    ] {
        let mut denied = after.clone();
        denied["kind"] = json!(excluded);
        refused(invoke(&denied, Some(&lock), MEMFD, true, false));
        assert_eq!(row(&db), after_cleanup);
    }
    after["kind"] = json!("SourceQuota");
    assert_eq!(
        reply(invoke(&after, Some(&lock), MEMFD, true, false)),
        receipt(5, 980.0, "retry_stop")
    );
    let final_row = json!([
        "pending",
        5,
        980.0,
        "SourceQuota",
        null,
        null,
        "[]",
        "[\"fake-old\"]"
    ]);
    assert_eq!(row(&db), final_row);
    assert_eq!(
        db.query_row("SELECT source_id FROM source_map", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "fake-old"
    );
    assert_eq!(
        db.query_row("SELECT source_id FROM registered_sources", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "fake-source"
    );

    observed_disposition_parity_and_refusals();
}

// Run serially in the original executable test: the inheritable memfd must
// not leak to a concurrently spawned sibling child in the same process.
fn observed(witness: &Value, class: &str, action: &str) -> Value {
    json!({
        "version": 2, "witness": witness, "exception_class": class,
        "original_attempts": witness["attempts"], "expected_action": action
    })
}

fn observed_disposition_parity_and_refusals() {
    // These are synthetic observations of the Python catch/disposition logic,
    // not claims that the Rust child can identify a Python exception itself.
    for (kind, class, action) in [
        ("SourceQuota", "ordinary", "retry_continue"),
        ("SourceQuota", "source_quota", "retry_stop"),
        ("network_error", "source_quota", "retry_stop"),
        ("operation_failed", "source_quota", "retry_stop"),
        ("UploadUncertain", "source_quota", "retry_stop"),
        ("auth_required", "ordinary", "retry_stop"),
        ("processing_failed", "ordinary", "retry_continue"),
    ] {
        let (_scratch, path, db, lock) = fixture();
        let mut witness = request(&path);
        witness["kind"] = json!(kind);
        let packet = observed(&witness, class, action);
        let before = row(&db);
        let mut mismatch = packet.clone();
        mismatch["expected_action"] = json!(if action == "retry_stop" {
            "retry_continue"
        } else {
            "retry_stop"
        });
        refused(invoke(&mismatch, Some(&lock), MEMFD, true, false));
        assert_eq!(row(&db), before);

        let mut expected = receipt(3, 130.25, action);
        expected["version"] = json!(2);
        assert_eq!(
            reply(invoke(&packet, Some(&lock), MEMFD, true, false)),
            expected
        );
        let mut after = before;
        after[1] = json!(3);
        after[2] = json!(130.25);
        after[3] = json!(kind);
        assert_eq!(row(&db), after);
        assert_eq!(
            reply(invoke(&packet, Some(&lock), MEMFD, true, false)),
            json!({"version": 2, "status": "conflict"})
        );
        assert_eq!(row(&db), after);
    }

    let (_scratch, path, db, lock) = fixture();
    let witness = request(&path);
    let before = row(&db);
    // Even ordinary-looking safe codes cannot admit these control-flow exits.
    for class in [
        "docs_manual_review",
        "docs_other",
        "cancelled",
        "snapshot_changed",
        "outbound_conflict",
        "spare_slot",
        "dispatch_deferred",
        "unknown",
        "invented_class",
    ] {
        let packet = observed(&witness, class, "retry_continue");
        refused(invoke(&packet, Some(&lock), MEMFD, true, false));
        assert_eq!(row(&db), before);
    }
    for kind in [
        "docs_web_auth_required",
        "docs_web_reconciliation_required",
        "outbound_snapshot_conflict",
        "raw private exception text",
    ] {
        let mut denied = witness.clone();
        denied["kind"] = json!(kind);
        let packet = observed(&denied, "source_quota", "retry_stop");
        refused(invoke(&packet, Some(&lock), MEMFD, true, false));
        assert_eq!(row(&db), before);
    }

    let packet = observed(&witness, "ordinary", "retry_continue");
    for field in ["exception_class", "original_attempts", "expected_action"] {
        let mut missing = packet.clone();
        missing.as_object_mut().unwrap().remove(field);
        refused(invoke(&missing, Some(&lock), MEMFD, true, false));
    }
    let mut wrong = packet.clone();
    wrong["original_attempts"] = json!(1);
    refused(invoke(&wrong, Some(&lock), MEMFD, true, false));
    let mut wrong = packet.clone();
    wrong["version"] = json!(1);
    refused(invoke(&wrong, Some(&lock), MEMFD, true, false));
    let mut wrong = packet.clone();
    wrong["witness"]["version"] = json!(2);
    refused(invoke(&wrong, Some(&lock), MEMFD, true, false));
    let mut wrong = packet.clone();
    wrong["extra"] = json!(true);
    refused(invoke(&wrong, Some(&lock), MEMFD, true, false));
    let mut wrong = witness.clone();
    wrong["exception_class"] = json!("ordinary");
    refused(invoke(&wrong, Some(&lock), MEMFD, true, false));
    assert_eq!(row(&db), before);

    // Versioned packets retain the same owner and sealing fences.
    refused(invoke(&packet, None, MEMFD, true, false));
    refused(invoke(&packet, Some(&lock), MEMFD, false, false));
    assert_eq!(row(&db), before);
    let lost = invoke(&packet, Some(&lock), MEMFD, true, true);
    assert!(lost.status.success());
    assert!(lost.stdout.is_empty());
    let mut after = before;
    after[1] = json!(3);
    after[2] = json!(130.25);
    after[3] = json!("UploadUncertain");
    assert_eq!(row(&db), after);
    assert_eq!(
        reply(invoke(&packet, Some(&lock), MEMFD, true, false)),
        json!({"version": 2, "status": "conflict"})
    );
    assert_eq!(row(&db), after);
}
