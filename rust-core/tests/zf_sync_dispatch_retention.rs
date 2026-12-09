#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    process::{Command, Output},
};
struct Fixture(PathBuf);
impl Fixture {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("zf-sync-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let f = Self(path);
        for name in ["python", "python3", "ai-memory-python", "mem-python"] {
            let path = f.0.join(name);
            fs::write(
                &path,
                "#!/bin/sh\nprintf 'invoked\\n' >> \"$ZF_MARKER\"\nexit 99\n",
            )
            .unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::copy(env!("CARGO_BIN_EXE_memory-rust-cli"), f.0.join("ai-memory")).unwrap();
        fs::copy(
            env!("CARGO_BIN_EXE_memory-rust-mcp"),
            f.0.join("memory-rust-mcp"),
        )
        .unwrap();
        let db = f.db();
        db.execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
            .unwrap();
        db.execute_batch(include_str!(
            "../../src/ai_memory/archive-schema-revisions.sql"
        ))
        .unwrap();
        db.execute_batch("PRAGMA user_version=3; PRAGMA journal_mode=WAL;
            INSERT INTO settings VALUES('notebook_id','\"synthetic-notebook\"');
            INSERT INTO settings VALUES('archive_instance_id','\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"');").unwrap();
        drop(db);
        fs::set_permissions(
            f.0.join("archive.sqlite"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        f
    }
    fn db(&self) -> Connection {
        Connection::open(self.0.join("archive.sqlite")).unwrap()
    }
    fn run(&self) -> Output {
        let marker = self.0.join("executed");
        let out = Command::new(self.0.join("ai-memory"))
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", &self.0)
            .env("ZF_MARKER", &marker)
            .arg("--db")
            .arg(self.0.join("archive.sqlite"))
            .arg("sync")
            .output()
            .unwrap();
        assert!(!marker.exists(), "interpreter executed: {out:?}");
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        out
    }
    fn add_job(&self, policy: i64, mapped: bool) -> Vec<u8> {
        let db = self.db();
        let raw = b"synthetic raw\r\npassword = fixture\r\n".to_vec();
        let sha = format!("{:x}", Sha256::digest(&raw));
        let title = format!("SEG-001-r1-{}.md", &sha[..16]);
        db.execute_batch("INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES('SEG-001','sealed',1,'2026-01-01','synthetic');").unwrap();
        db.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-001',1,?1,?2,?3)",
            params![policy, sha, raw],
        )
        .unwrap();
        db.execute(
            "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(1,'SEG-001',1,?1)",
            [&title],
        )
        .unwrap();
        if mapped {
            db.execute_batch(
                "UPDATE sync_jobs SET stage='cleanup',new_source_id='fake-source';
                INSERT INTO source_map VALUES('SEG-001','fake-source',1);
                INSERT INTO registered_sources VALUES('fake-source');",
            )
            .unwrap();
            db.execute(
                "INSERT INTO source_receipts VALUES('fake-source','SEG-001',1,?1,?2,1.0,'ready')",
                params![policy, sha],
            )
            .unwrap();
            let workspace = self.0.join("archive.sqlite.files");
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&workspace)
                .unwrap();
            fs::DirBuilder::new()
                .mode(0o700)
                .create(workspace.join("sync"))
                .unwrap();
        }
        raw
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn raw_policy_four_pending_is_not_claimed_or_rewritten() {
    let f = Fixture::new("raw");
    let raw = f.add_job(4, false);
    let output = f.run();
    assert!(String::from_utf8_lossy(&output.stdout).contains("native_sync_transport_unavailable"));
    let db = f.db();
    let row: (i64, Vec<u8>) = db
        .query_row(
            "SELECT masking_policy,snapshot FROM outbound_revisions",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (4, raw));
    let stage: (String, i64, Option<String>) = db
        .query_row(
            "SELECT stage,attempts,new_source_id FROM sync_jobs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(stage, ("pending".into(), 0, None));
}
#[test]
fn mapped_cleanup_retains_job_and_receipt_when_no_native_transport() {
    let f = Fixture::new("mapped");
    let raw = f.add_job(3, true);
    let output = f.run();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("native_sync_transport_unavailable"),
        "{output:?}"
    );
    assert!(
        f.0.join("archive.sqlite.sync.lock").exists(),
        "mapped cleanup never entered the guarded lock"
    );
    let db = f.db();
    let row: (i64, Vec<u8>) = db
        .query_row(
            "SELECT masking_policy,snapshot FROM outbound_revisions",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (3, raw));
    let stage: (String, i64, String) = db
        .query_row(
            "SELECT stage,attempts,new_source_id FROM sync_jobs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(stage, ("cleanup".into(), 0, "fake-source".into()));
    let receipt: (String, String) = db
        .query_row(
            "SELECT source_id,remote_state FROM source_receipts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(receipt, ("fake-source".into(), "ready".into()));
}
