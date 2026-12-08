#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

// Compile the actual wire and its existing owner helpers without editing the
// leader-owned sync-clock router. The child runs the same run() entry point.
#[path = "../src/bin/memory-rust-sync-clock/archive_queue_refresh_wire.rs"]
mod archive_queue_refresh_wire;
#[allow(dead_code)]
#[path = "../src/bin/memory-rust-sync-clock/finish_cleanup_wire.rs"]
mod finish_cleanup_wire;
#[allow(dead_code)]
#[path = "../src/bin/memory-rust-sync-clock/mapped_failure_wire.rs"]
mod mapped_failure_wire;

#[allow(dead_code)]
#[path = "../src/bin/memory-rust-sync-clock/claim_markdown_wire.rs"]
mod claim_markdown_wire;
#[allow(dead_code)]
#[path = "../src/bin/memory-rust-sync-clock/register_upload_wire.rs"]
mod register_upload_wire;

use rusqlite::{Connection, params};
use rustix::fs::{FlockOperation, MemfdFlags, SealFlags, fcntl_add_seals, flock, memfd_create};
use rustix::io::{FdFlags, fcntl_setfd};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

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
        "memory-queue-refresh-{}-{nonce}",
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
        "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;
         INSERT INTO settings VALUES('notebook_id','synthetic-notebook'),('archive_instance_id','synthetic-instance');
         INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES
            ('SEG-001','sealed',2,'synthetic','hash'),('SEG-002','sealed',1,'synthetic','hash');
         INSERT INTO sync_jobs(id,segment_id,revision,title,stage,next_attempt) VALUES
            (1,'SEG-001',2,'fixture','pending',0),(2,'SEG-002',1,'other','missing',0);"
    ).unwrap();
    let lock = private_file(&scratch.0.join("archive.sqlite.sync.lock"));
    flock(&lock, FlockOperation::LockExclusive).unwrap();
    (scratch, path, db, lock)
}
fn packet(path: &Path) -> Value {
    let meta = path.metadata().unwrap();
    json!({"version":1,"archive":path,"device":meta.dev(),"inode":meta.ino(),
        "binding":["synthetic-notebook","synthetic-instance",null,null,null],
        "job_id":1,"segment":"SEG-001","revision":2})
}

#[test]
fn wire_child() {
    let Ok(fd) = std::env::var("MEMORY_A01_TEST_FD") else {
        return;
    };
    let stdout = std::io::stdout().lock();
    let ok = if std::env::var_os("MEMORY_A03_RUN_RESULT").is_some() {
        archive_queue_refresh_wire::run_result_status(&fd, stdout).is_some()
    } else if std::env::var_os("MEMORY_A02_ADMISSION").is_some() {
        archive_queue_refresh_wire::run_admission(&fd, stdout).is_some()
    } else {
        archive_queue_refresh_wire::run(&fd, stdout).is_some()
    };
    std::process::exit(if ok { 0 } else { 1 });
}

static SPAWN: Mutex<()> = Mutex::new(());

fn invoke(packet: &Value, lock: Option<&File>, name: &str, sealed: bool) -> Output {
    invoke_entry(packet, lock, name, sealed, false)
}
fn invoke_entry(
    packet: &Value,
    lock: Option<&File>,
    name: &str,
    sealed: bool,
    admission: bool,
) -> Output {
    // Only one inheritable request descriptor may be live at a time.
    let _spawn = SPAWN.lock().unwrap();
    let mut fd = File::from(memfd_create(name, MemfdFlags::ALLOW_SEALING).unwrap());
    fd.write_all(&serde_json::to_vec(packet).unwrap()).unwrap();
    if sealed {
        fcntl_add_seals(
            &fd,
            SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
        )
        .unwrap();
    }
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.env_remove("MEMORY_A02_ADMISSION");
    child.env_remove("MEMORY_A03_RUN_RESULT");
    if name == RUN_RESULT {
        child.env("MEMORY_A03_RUN_RESULT", "1");
    }
    if admission {
        child.env("MEMORY_A02_ADMISSION", "1");
    }
    child
        .args(["--exact", "wire_child", "--nocapture"])
        .env("MEMORY_A01_TEST_FD", fd.as_raw_fd().to_string())
        .stdin(lock.map_or_else(Stdio::null, |f| Stdio::from(f.try_clone().unwrap())))
        .output()
        .unwrap()
}
const NAME: &str = "memory-archive-queue-refresh";
fn receipts(out: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}
fn reply(packet: &Value, lock: &File, expected: Value) {
    let witness = Connection::open(packet["archive"].as_str().unwrap()).unwrap();
    let version = || {
        witness
            .pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    let out = invoke(packet, Some(lock), NAME, true);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(receipts(&out), vec![expected]);
    assert_eq!(version(), before, "refresh must not commit a write");
}
fn refused(out: Output) {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(receipts(&out).is_empty(), "{out:?}");
}

#[test]
fn live_refresh_rechecks_exact_row_and_global_sibling_hold_after_each_wait() {
    let (_scratch, path, db, lock) = fixture();
    let input = packet(&path);
    let eligible =
        |stage| json!({"version":1,"status":"eligible","job":[1,"SEG-001",2],"stage":stage});
    let stale = json!({"version":1,"status":"stale"});
    let held = json!({"version":1,"status":"held"});
    // A missing job on an unrelated segment is not a reason to skip this due row.
    reply(&input, &lock, eligible("pending"));
    let before = db.total_changes();
    // Simulate a committed change during an earlier job/provider await; use an
    // independent SQLite connection, not the reader's earlier snapshot.
    let external = Connection::open(&path).unwrap();
    external.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(3,'SEG-001',1,'sibling','missing')",[]).unwrap();
    reply(&input, &lock, held.clone());
    external
        .execute("UPDATE sync_jobs SET stage='done' WHERE id=3", [])
        .unwrap();
    reply(&input, &lock, eligible("pending"));
    external
        .execute("UPDATE sync_jobs SET stage='missing' WHERE id=1", [])
        .unwrap();
    reply(&input, &lock, held);
    external
        .execute("UPDATE sync_jobs SET stage='registered' WHERE id=1", [])
        .unwrap();
    reply(&input, &lock, eligible("registered"));
    external
        .execute("UPDATE sync_jobs SET revision=3 WHERE id=1", [])
        .unwrap();
    reply(&input, &lock, stale.clone());
    external
        .execute(
            "UPDATE sync_jobs SET revision=2,stage='superseded' WHERE id=1",
            [],
        )
        .unwrap();
    reply(&input, &lock, stale.clone());
    external
        .execute("UPDATE sync_jobs SET stage='done' WHERE id=1", [])
        .unwrap();
    reply(&input, &lock, stale.clone());
    external
        .execute("DELETE FROM sync_jobs WHERE id=1", [])
        .unwrap();
    reply(&input, &lock, stale.clone());
    external.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(1,'SEG-002',2,'reused','pending')",[]).unwrap();
    reply(&input, &lock, stale);
    // No receipt is an upload claim or modifies the archive.
    assert_eq!(db.total_changes(), before);
    assert_eq!(
        external
            .query_row("SELECT stage FROM sync_jobs WHERE id=1", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "pending"
    );
}

#[test]
fn refuses_invalid_owner_binding_scope_and_packet() {
    let (_scratch, path, _db, lock) = fixture();
    let input = packet(&path);
    refused(invoke(&input, None, NAME, true));
    refused(invoke(&input, Some(&lock), NAME, false));
    refused(invoke(&input, Some(&lock), "wrong-memfd", true));
    for (key, value) in [
        ("version", json!(2)),
        ("inode", json!(0)),
        ("job_id", json!(0)),
        ("revision", json!(0)),
        ("segment", json!("")),
        ("extra", json!(true)),
    ] {
        let mut bad = input.clone();
        bad[key] = value;
        refused(invoke(&bad, Some(&lock), NAME, true));
    }
    let external = Connection::open(&path).unwrap();
    external
        .execute("UPDATE sync_jobs SET stage='invalid' WHERE id=1", [])
        .unwrap();
    refused(invoke(&input, Some(&lock), NAME, true));
    external
        .execute("UPDATE sync_jobs SET stage='pending' WHERE id=1", [])
        .unwrap();
    external
        .execute(
            "INSERT INTO settings VALUES('cold_archive_plan','fixture')",
            [],
        )
        .unwrap();
    refused(invoke(&input, Some(&lock), NAME, true));
    external
        .execute("DELETE FROM settings WHERE key='cold_archive_plan'", [])
        .unwrap();
    external
        .execute("INSERT INTO settings VALUES('storage_path','changed')", [])
        .unwrap();
    refused(invoke(&input, Some(&lock), NAME, true));
}

// Use the actual unchanged R45 sync-clock claim route. Closing the callback
// gate without sending C models a deliberately stopped transport: no provider
// or body transmission is involved; the durable claim must remain uploading.
fn invoke_claim(packet: &Value, lock: &File) -> Output {
    let _spawn = SPAWN.lock().unwrap();
    let mut fd =
        File::from(memfd_create("memory-claim-markdown", MemfdFlags::ALLOW_SEALING).unwrap());
    fd.write_all(&serde_json::to_vec(packet).unwrap()).unwrap();
    fcntl_add_seals(
        &fd,
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )
    .unwrap();
    let (gate, writer) = std::io::pipe().unwrap();
    fcntl_setfd(&gate, FdFlags::empty()).unwrap();
    drop(writer);
    Command::new(env!("CARGO_BIN_EXE_memory-rust-sync-clock"))
        .arg("--claim-markdown-upload")
        .arg(fd.as_raw_fd().to_string())
        .arg(gate.as_raw_fd().to_string())
        .arg(fd.as_raw_fd().to_string()) // unused: closed gate cannot enter registration
        .stdin(Stdio::from(lock.try_clone().unwrap()))
        .output()
        .unwrap()
}

#[test]
fn due_refresh_reaches_existing_claim_and_later_missing_cannot_send() {
    let (_scratch, path, db, lock) = fixture();
    let input = packet(&path);
    let data = b"synthetic outbound bytes";
    let sha = format!("{:x}", Sha256::digest(data));
    let title = format!("SEG-001-r2-{}.md", &sha[..16]);
    db.execute("UPDATE sync_jobs SET title=?1 WHERE id=1", [&title])
        .unwrap();
    db.execute(
        "INSERT INTO outbound_revisions VALUES('SEG-001',2,4,?1,?2)",
        params![sha, data.as_slice()],
    )
    .unwrap();
    let meta = path.metadata().unwrap();
    let claim = json!({"version":1,"archive":path,"device":meta.dev(),"inode":meta.ino(),
      "job_id":1,"segment":"SEG-001","revision":2,"title":title,
      "prior_sources":"[]","old_sources":"[]","snapshot_sha256":sha,
      "notebook_sha256":format!("{:x}",Sha256::digest(b"synthetic-notebook")),"masking_policy":4});
    let pending = json!({"version":1,"status":"eligible","job":[1,"SEG-001",2],"stage":"pending"});
    let stage = || {
        db.query_row("SELECT stage FROM sync_jobs WHERE id=1", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
    };
    reply(&input, &lock, pending.clone());
    let other = Connection::open(&path).unwrap();
    other.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(3,'SEG-001',1,'missing','missing')",[]).unwrap();
    // Even if a caller incorrectly reused the earlier positive receipt, the
    // existing final claim rechecks the missing sibling and cannot claim.
    let rejected = invoke_claim(&claim, &lock);
    assert_eq!(rejected.status.code(), Some(1), "{rejected:?}");
    assert_eq!(rejected.stdout, b"X");
    assert_eq!(stage(), "pending");
    reply(&input, &lock, json!({"version":1,"status":"held"}));
    other
        .execute("UPDATE sync_jobs SET stage='done' WHERE id=3", [])
        .unwrap();
    reply(&input, &lock, pending);
    let stopped = invoke_claim(&claim, &lock);
    assert_eq!(stopped.status.code(), Some(1), "{stopped:?}");
    assert_eq!(stopped.stdout, b"B"); // durable claim, then intentionally closed gate
    assert_eq!(stage(), "uploading");
    reply(
        &input,
        &lock,
        json!({"version":1,"status":"eligible","job":[1,"SEG-001",2],"stage":"uploading"}),
    );
    let replay = invoke_claim(&claim, &lock);
    assert_eq!(replay.status.code(), Some(1), "{replay:?}");
    assert_eq!(replay.stdout, b"X");
    assert_eq!(stage(), "uploading");
    assert_eq!(
        db.query_row("SELECT count(*) FROM registered_sources", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

const ADMISSION: &str = "memory-archive-queue-admission";
fn admission_packet(path: &Path) -> Value {
    json!({"job":packet(path),"now_bits":10.0_f64.to_bits(),"automatic":false})
}
fn admission_reply(input: &Value, lock: &File, expected: Value) {
    let witness = Connection::open(input["job"]["archive"].as_str().unwrap()).unwrap();
    let version = || {
        witness
            .pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    let out = invoke_entry(input, Some(lock), ADMISSION, true, true);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(receipts(&out), vec![expected]);
    assert_eq!(version(), before);
}
fn admitted(stage: &str, action: &str) -> Value {
    json!({"version":1,"status":"eligible","job":[1,"SEG-001",2],"stage":stage,"action":action})
}

#[test]
fn live_admission_deadline_bypass_requires_exact_unsent_dirty_snapshot() {
    let (_scratch, path, db, lock) = fixture();
    let input = admission_packet(&path);
    let external = Connection::open(&path).unwrap();
    admission_reply(&input, &lock, admitted("pending", "run"));
    external
        .execute_batch("UPDATE sync_jobs SET next_attempt=20 WHERE id=1")
        .unwrap();
    admission_reply(&input, &lock, admitted("pending", "defer"));
    for (change, restore) in [
        (
            "UPDATE segments SET content_hash='' WHERE id='SEG-001'",
            "UPDATE segments SET content_hash='hash' WHERE id='SEG-001'",
        ),
        (
            "UPDATE segments SET revision=3 WHERE id='SEG-001'",
            "UPDATE segments SET revision=2 WHERE id='SEG-001'",
        ),
        (
            "UPDATE segments SET state='retired' WHERE id='SEG-001'",
            "UPDATE segments SET state='sealed' WHERE id='SEG-001'",
        ),
    ] {
        external.execute_batch(change).unwrap();
        admission_reply(&input, &lock, admitted("pending", "run"));
        external
            .execute_batch("UPDATE sync_jobs SET new_source_id='fake-source' WHERE id=1")
            .unwrap();
        admission_reply(&input, &lock, admitted("pending", "defer"));
        external
            .execute_batch("UPDATE sync_jobs SET new_source_id=NULL WHERE id=1")
            .unwrap();
        external.execute_batch(restore).unwrap();
        admission_reply(&input, &lock, admitted("pending", "defer"));
    }
    external.execute_batch("UPDATE sync_jobs SET stage='blocked' WHERE id=1; UPDATE segments SET content_hash='' WHERE id='SEG-001'").unwrap();
    admission_reply(&input, &lock, admitted("blocked", "run"));
    for stage in [
        "uploading",
        "uncertain",
        "registered",
        "processing",
        "ready",
        "cleanup",
    ] {
        external
            .execute("UPDATE sync_jobs SET stage=?1 WHERE id=1", [stage])
            .unwrap();
        admission_reply(&input, &lock, admitted(stage, "defer"));
        external
            .execute("UPDATE sync_jobs SET next_attempt=10 WHERE id=1", [])
            .unwrap();
        admission_reply(&input, &lock, admitted(stage, "run"));
        external
            .execute("UPDATE sync_jobs SET next_attempt=20 WHERE id=1", [])
            .unwrap();
    }
    // No receipt can create an attempt or a registration.
    assert_eq!(
        db.query_row("SELECT count(*) FROM registered_sources", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn live_admission_reuses_ancestor_fence_and_observes_new_sibling_hold() {
    let (_scratch, path, _db, lock) = fixture();
    let input = admission_packet(&path);
    let external = Connection::open(&path).unwrap();
    external.execute_batch("UPDATE sync_jobs SET stage='done' WHERE id=2;
      INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES ('SEG-003','sealed',1,'synthetic','hash');
      INSERT INTO segment_parents VALUES('SEG-001','SEG-003'),('SEG-003','SEG-002');
      UPDATE segments SET content_hash='' WHERE id='SEG-001';
      UPDATE sync_jobs SET next_attempt=20 WHERE id=1").unwrap();
    admission_reply(&input, &lock, admitted("pending", "run"));
    for stage in [
        "uploading",
        "uncertain",
        "registered",
        "processing",
        "ready",
    ] {
        external
            .execute(
                "UPDATE sync_jobs SET stage=?1,new_source_id='parent-source' WHERE id=2",
                [stage],
            )
            .unwrap();
        admission_reply(&input, &lock, admitted("pending", "defer"));
    }
    external
        .execute_batch("INSERT INTO outbound_revisions VALUES('SEG-002',1,3,'sha',X'01')")
        .unwrap();
    // A historical approval must not satisfy the fresh raw ancestor fence.
    admission_reply(&input, &lock, admitted("pending", "defer"));
    // Distinct current revision: retain the historical snapshot untouched.
    external
        .execute_batch(
            "INSERT INTO outbound_revisions VALUES('SEG-002',2,4,'sha',X'01');
      UPDATE segments SET revision=2 WHERE id='SEG-002';
      UPDATE sync_jobs SET revision=2 WHERE id=2",
        )
        .unwrap();
    admission_reply(&input, &lock, admitted("pending", "run"));
    external
        .execute_batch(
            "INSERT INTO checkpoints VALUES('source-adoption:parent-source','discovered')",
        )
        .unwrap();
    admission_reply(&input, &lock, admitted("pending", "defer"));
    external.execute_batch("DELETE FROM checkpoints WHERE key='source-adoption:parent-source'; UPDATE sync_jobs SET stage='processing',failure_phase='finalize_uncertain' WHERE id=2").unwrap();
    admission_reply(&input, &lock, admitted("pending", "defer"));
    external
        .execute_batch("UPDATE sync_jobs SET stage='done',failure_phase=NULL WHERE id=2")
        .unwrap();
    admission_reply(&input, &lock, admitted("pending", "run"));
    external.execute_batch("INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(3,'SEG-001',1,'sibling','missing')").unwrap();
    admission_reply(&input, &lock, json!({"version":1,"status":"held"}));
    external.execute_batch("UPDATE sync_jobs SET stage='done' WHERE id=3; UPDATE sync_jobs SET revision=3 WHERE id=1").unwrap();
    admission_reply(&input, &lock, json!({"version":1,"status":"stale"}));
}

#[test]
fn admission_refuses_invalid_capability_input_and_preserves_privacy_scope() {
    let (_scratch, path, db, lock) = fixture();
    let input = admission_packet(&path);
    refused(invoke_entry(&input, Some(&lock), NAME, true, true));
    refused(invoke_entry(&input, Some(&lock), ADMISSION, false, true));
    refused(invoke_entry(&input, None, ADMISSION, true, true));
    let mut bad = input.clone();
    bad["now_bits"] = json!(f64::NAN.to_bits());
    refused(invoke_entry(&bad, Some(&lock), ADMISSION, true, true));
    bad = input.clone();
    bad["snapshot_changed"] = json!(true);
    refused(invoke_entry(&bad, Some(&lock), ADMISSION, true, true));
    bad = input.clone();
    bad["job"]["binding"][1] = json!("not-the-owner");
    refused(invoke_entry(&bad, Some(&lock), ADMISSION, true, true));
    db.execute_batch("UPDATE sync_jobs SET next_attempt=20 WHERE id=1;
      INSERT INTO conversations(id,external_id,platform,account,models) VALUES('c','dot:synthetic','chatgpt','fake','[]');
      INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash) VALUES('m','c','m',1,'user','text','synthetic','hash');
      INSERT INTO segment_messages VALUES('SEG-001','m',1)").unwrap();
    admission_reply(&input, &lock, admitted("pending", "report_local_only"));
    db.execute_batch("DELETE FROM segment_messages; UPDATE sync_jobs SET stage='superseded',failure_phase='google_docs_cutover' WHERE id=2").unwrap();
    refused(invoke_entry(&input, Some(&lock), ADMISSION, true, true));
    db.execute_batch("UPDATE sync_jobs SET stage='done',failure_phase=NULL WHERE id=2; INSERT INTO settings VALUES('cold_archive_plan','{}')").unwrap();
    refused(invoke_entry(&input, Some(&lock), ADMISSION, true, true));
}

const RUN_RESULT: &str = "memory-archive-run-result";

fn result_fixture() -> (Scratch, PathBuf, Connection, File, Value, Value) {
    result_fixture_for_policy(4)
}

fn result_fixture_for_policy(policy: i64) -> (Scratch, PathBuf, Connection, File, Value, Value) {
    let (scratch, path, db, lock) = fixture();
    let raw = b"synthetic A03 snapshot";
    let sha = format!("{:x}", Sha256::digest(raw));
    let title = format!("SEG-001-r2-{}.md", &sha[..16]);
    let instance = json!("synthetic-instance").to_string();
    let notebook = json!("synthetic-notebook").to_string();
    let identity =
        json!({"id":"synthetic-notebook","account":"a@example.invalid","can_write":true})
            .to_string();
    db.execute(
        "UPDATE settings SET value=?1 WHERE key='archive_instance_id'",
        [&instance],
    )
    .unwrap();
    db.execute(
        "UPDATE settings SET value=?1 WHERE key='notebook_id'",
        [&notebook],
    )
    .unwrap();
    db.execute(
        "INSERT INTO settings VALUES('notebook_identity',?1)",
        [&identity],
    )
    .unwrap();
    db.execute("UPDATE sync_jobs SET title=?1 WHERE id=1", [&title])
        .unwrap();
    db.execute(
        "INSERT INTO outbound_revisions VALUES('SEG-001',2,?1,?2,?3)",
        params![policy, sha, raw.as_slice()],
    )
    .unwrap();
    let mut job = packet(&path);
    job["binding"] = json!([notebook, instance, identity, null, null]);
    let binding = json!({"marker":json!({"version":1,"archive_instance":"synthetic-instance","job_id":1,"segment":"SEG-001","revision":2,"title":title,"masking_policy":policy,"snapshot_sha256":sha,"issuer":"https://accounts.google.com","account_subject":"synthetic-subject","notebook_id":"synthetic-notebook"}).to_string(),
        "archive_instance_json":instance,"notebook_json":notebook,"identity_json":identity,"account_email":"a@example.invalid"});
    let request = json!({"job":job,"title":title,"snapshot_sha256":sha,"prior_sources":null,"old_sources":"[]","source":null,"attempt_binding":null,"outcome":"returned_deferred"});
    let meta = path.metadata().unwrap();
    let claim = json!({"version":2,"archive":path,"device":meta.dev(),"inode":meta.ino(),"job_id":1,"segment":"SEG-001","revision":2,"title":title,"prior_sources":"[]","old_sources":"[]","snapshot_sha256":sha,
        "notebook_sha256":format!("{:x}",Sha256::digest(notebook.as_bytes())),"masking_policy":policy,"attempt_binding":binding});
    (scratch, path, db, lock, request, claim)
}

fn result_reply(input: &Value, lock: &File, state: &str, decision: &str) {
    let witness = Connection::open(input["job"]["archive"].as_str().unwrap()).unwrap();
    let version = || {
        witness
            .pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    let out = invoke(input, Some(lock), RUN_RESULT, true);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        receipts(&out),
        vec![json!({"version":1,"job":[1,"SEG-001",2],"state":state,"decision":decision})]
    );
    assert_eq!(before, version(), "status must not commit a write");
}

#[test]
fn a03_status_rejects_stale_witness_and_uncertain_outcome_even_after_commit() {
    let (_scratch, path, db, lock, mut input, claim) = result_fixture();
    result_reply(&input, &lock, "unstarted", "continue");
    input["outcome"] = json!("returned_complete");
    result_reply(&input, &lock, "unstarted", "stop");
    input["outcome"] = json!("cancelled");
    result_reply(&input, &lock, "unstarted", "stop");
    // A real committed claim with a closed callback gate (no registration).
    let stopped = invoke_claim(&claim, &lock);
    assert_eq!(stopped.stdout, b"B");
    assert_eq!(stopped.status.code(), Some(1));
    result_reply(&input, &lock, "unknown", "stop");
    input["attempt_binding"] = claim["attempt_binding"].clone();
    input["prior_sources"] = json!("[]");
    result_reply(&input, &lock, "observe_uncertain", "stop");
    let external = Connection::open(&path).unwrap();
    // Fake local recovery/linkage evidence, not a provider action.
    external.execute_batch("UPDATE sync_jobs SET stage='cleanup',new_source_id='synthetic-source' WHERE id=1; INSERT INTO registered_sources VALUES('synthetic-source'); INSERT INTO source_map VALUES('SEG-001','synthetic-source',2);").unwrap();
    external
        .execute(
            "INSERT INTO source_receipts VALUES('synthetic-source','SEG-001',2,4,?1,10,'ready')",
            [input["snapshot_sha256"].as_str().unwrap()],
        )
        .unwrap();
    input["source"] = json!("synthetic-source");
    input["outcome"] = json!("returned_deferred");
    result_reply(&input, &lock, "cleanup", "continue");
    external
        .execute_batch("UPDATE sync_jobs SET stage='done' WHERE id=1")
        .unwrap();
    result_reply(&input, &lock, "completed", "stop");
    input["outcome"] = json!("returned_complete");
    result_reply(&input, &lock, "completed", "continue");
    for outcome in ["cancelled", "unconfirmed", "restart"] {
        input["outcome"] = json!(outcome);
        result_reply(&input, &lock, "completed", "stop");
    }
    input["outcome"] = json!("returned_complete");
    let original = input.clone();
    for (field, value) in [
        ("source", json!("wrong-source")),
        ("prior_sources", json!("[\"different\"]")),
        ("old_sources", json!("[\"different\"]")),
        ("attempt_binding", Value::Null),
        ("title", json!("wrong-title")),
        ("snapshot_sha256", json!("a".repeat(64))),
    ] {
        let mut changed = original.clone();
        changed[field] = value;
        result_reply(&changed, &lock, "unknown", "stop");
    }
    let mut changed = original.clone();
    changed["attempt_binding"]["marker"] = json!(
        claim["attempt_binding"]["marker"]
            .as_str()
            .unwrap()
            .replace("synthetic-subject", "other-subject")
    );
    result_reply(&changed, &lock, "unknown", "stop");
    external
        .execute("UPDATE source_receipts SET remote_state='missing'", [])
        .unwrap();
    result_reply(&input, &lock, "unknown", "stop");
    external
        .execute("UPDATE source_receipts SET remote_state='ready'", [])
        .unwrap();
    external
        .execute("UPDATE source_receipts SET verified_at=1e999", [])
        .unwrap();
    result_reply(&input, &lock, "unknown", "stop");
    external
        .execute("UPDATE source_receipts SET verified_at=10", [])
        .unwrap();
    external.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(3,'SEG-001',1,'sibling','missing')", []).unwrap();
    result_reply(&input, &lock, "held", "stop");
    external
        .execute("DELETE FROM sync_jobs WHERE id=3", [])
        .unwrap();
    external
        .execute("UPDATE outbound_revisions SET snapshot=X'616263'", [])
        .unwrap();
    result_reply(&input, &lock, "unknown", "stop");
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM checkpoints WHERE key='markdown-attempt-binding:1'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

// Actual unchanged native claim+registration protocol with a synthetic body
// event. No SDK/provider is involved. A dropped gate or ignored final ACK
// models the parent's loss, then the same exact claim is attempted again.
fn claim_and_lose_receipt(
    claim: &Value,
    lock: &File,
    finalize: bool,
    bodies: &mut usize,
) -> std::process::ExitStatus {
    let _spawn = SPAWN.lock().unwrap();
    let seal = |name, value: &Value| {
        let mut fd = File::from(memfd_create(name, MemfdFlags::ALLOW_SEALING).unwrap());
        fd.write_all(&serde_json::to_vec(value).unwrap()).unwrap();
        fcntl_add_seals(
            &fd,
            SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
        )
        .unwrap();
        fd
    };
    let request = seal("memory-claim-markdown", claim);
    let register = json!({"version":1,"archive":claim["archive"],"device":claim["device"],"inode":claim["inode"],"job_id":1,"segment":"SEG-001","revision":2,"title":claim["title"],"submitted_name":claim["title"],"source":"synthetic-source","old_sources":"[]","prior_sources":"[]","snapshot_sha256":claim["snapshot_sha256"],"masking_policy":claim["masking_policy"],"attempts":0,"retry_bits":0,"error":null});
    let callback = seal("memory-register-upload", &register);
    let (gate, mut writer) = std::io::pipe().unwrap();
    fcntl_setfd(&gate, FdFlags::empty()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_memory-rust-sync-clock"))
        .arg("--claim-markdown-upload")
        .arg(request.as_raw_fd().to_string())
        .arg(gate.as_raw_fd().to_string())
        .arg(callback.as_raw_fd().to_string())
        .stdin(Stdio::from(lock.try_clone().unwrap()))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    drop(gate);
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut claim_ack = [0];
    out.read_exact(&mut claim_ack).unwrap();
    assert_eq!(&claim_ack, b"B");
    writer.write_all(b"C").unwrap();
    let mut receipt = String::new();
    out.read_line(&mut receipt).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&receipt).unwrap(),
        json!({"status":"committed","version":1})
    );
    // The sole synthetic body event is after the durable registration ACK.
    // Count actual admission of the synthetic body, not a planned send.
    *bodies += 1;
    if finalize {
        writer.write_all(b"F").unwrap();
    }
    drop(writer);
    // Do not consume final acknowledgement even if the child committed it.
    let status = child.wait().unwrap();
    drop(out);
    status
}

#[test]
fn a03_actual_bound_claim_lost_body_or_finalize_receipt_never_reclaims() {
    for finalize in [false, true] {
        let (_scratch, path, db, lock, mut input, claim) = result_fixture();
        let mut bodies = 0;
        let status = claim_and_lose_receipt(&claim, &lock, finalize, &mut bodies);
        assert_eq!(status.code(), Some(if finalize { 0 } else { 1 }));
        let expected_stage = if finalize { "registered" } else { "uploading" };
        assert_eq!(
            db.query_row("SELECT stage FROM sync_jobs WHERE id=1", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            expected_stage
        );
        input["source"] = json!("synthetic-source");
        input["prior_sources"] = json!("[]");
        input["attempt_binding"] = claim["attempt_binding"].clone();
        let state = if finalize {
            "observe_registered"
        } else {
            "observe_uncertain"
        };
        for outcome in ["unconfirmed", "cancelled", "restart"] {
            input["outcome"] = json!(outcome);
            result_reply(&input, &lock, state, "stop");
        }
        let replay = invoke_claim(&claim, &lock);
        assert_eq!(replay.status.code(), Some(1));
        assert_eq!(replay.stdout, b"X");
        assert_eq!(bodies, 1); // only one synthetic body event, replay never reaches the gate
        assert_eq!(
            Connection::open(&path)
                .unwrap()
                .query_row("SELECT count(*) FROM registered_sources", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT value FROM checkpoints WHERE key='markdown-attempt-binding:1'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            claim["attempt_binding"]["marker"].as_str().unwrap()
        );
        input["outcome"] = json!("returned_deferred");
        result_reply(
            &input,
            &lock,
            state,
            if finalize { "continue" } else { "stop" },
        );
    }
}

#[test]
fn a03_status_wire_refuses_bad_owner_binding_and_untrusted_outcome() {
    let (_scratch, _path, _db, lock, input, _) = result_fixture();
    refused(invoke(&input, None, RUN_RESULT, true));
    refused(invoke(&input, Some(&lock), RUN_RESULT, false));
    for (key, value) in [
        ("outcome", json!("unknown")),
        ("stage", json!("done")),
        ("snapshot_sha256", json!("invalid")),
        ("old_sources", json!("[\"duplicate\",\"duplicate\"]")),
    ] {
        let mut bad = input.clone();
        bad[key] = value;
        refused(invoke(&bad, Some(&lock), RUN_RESULT, true));
    }
    for key in ["prior_sources", "source", "attempt_binding"] {
        let mut bad = input.clone();
        bad.as_object_mut().unwrap().remove(key);
        refused(invoke(&bad, Some(&lock), RUN_RESULT, true));
    }
    let mut bad = input.clone();
    bad["job"]["binding"][0] = json!("wrong");
    refused(invoke(&bad, Some(&lock), RUN_RESULT, true));
}

#[test]
fn historical_policy3_reconciliation_is_read_only_and_never_a_fresh_claim() {
    for receipt_policy in [3, 4] {
        let (_scratch, path, db, lock, mut input, claim) = result_fixture_for_policy(3);
        let retained = || {
            db.query_row(
                "SELECT masking_policy,sha256,snapshot FROM outbound_revisions WHERE segment_id='SEG-001' AND revision=2",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?)),
            ).unwrap()
        };
        let before = retained();
        let rejected = invoke_claim(&claim, &lock);
        assert_eq!(rejected.status.code(), Some(1));
        assert!(rejected.stdout.is_empty()); // policy 3 cannot enter a fresh claim
        let mut raw_claim = claim.clone();
        raw_claim["masking_policy"] = json!(4);
        let mut marker: Value =
            serde_json::from_str(claim["attempt_binding"]["marker"].as_str().unwrap()).unwrap();
        marker["masking_policy"] = json!(4);
        raw_claim["attempt_binding"]["marker"] = json!(marker.to_string());
        let rejected = invoke_claim(&raw_claim, &lock);
        assert_eq!(rejected.status.code(), Some(1));
        assert_eq!(rejected.stdout, b"X"); // raw claim cannot consume retained policy 3
        assert_eq!(
            db.query_row("SELECT stage FROM sync_jobs WHERE id=1", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "pending"
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM checkpoints", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );

        // Seed an already-committed historical attempt, never perform a send.
        let external = Connection::open(&path).unwrap();
        external
            .execute(
                "INSERT INTO checkpoints VALUES('markdown-attempt-binding:1',?1)",
                [claim["attempt_binding"]["marker"].as_str().unwrap()],
            )
            .unwrap();
        external.execute_batch("UPDATE sync_jobs SET stage='cleanup',prior_source_ids='[]',new_source_id='synthetic-source' WHERE id=1;
          INSERT INTO registered_sources VALUES('synthetic-source');
          INSERT INTO source_map VALUES('SEG-001','synthetic-source',2);").unwrap();
        external.execute("INSERT INTO source_receipts VALUES('synthetic-source','SEG-001',2,?1,?2,10,'ready')",
            params![receipt_policy,input["snapshot_sha256"].as_str().unwrap()]).unwrap();
        input["source"] = json!("synthetic-source");
        input["prior_sources"] = json!("[]");
        input["attempt_binding"] = claim["attempt_binding"].clone();
        if receipt_policy == 3 {
            result_reply(&input, &lock, "cleanup", "continue");
            input["outcome"] = json!("unconfirmed");
            result_reply(&input, &lock, "cleanup", "stop");
        } else {
            result_reply(&input, &lock, "unknown", "stop");
        }
        assert_eq!(retained(), before);
        assert_eq!(
            db.query_row(
                "SELECT masking_policy FROM source_receipts WHERE source_id='synthetic-source'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            receipt_policy
        );
    }
}
