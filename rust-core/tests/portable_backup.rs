//! Replay portable backup behavior over app-owned synthetic SQLite archives.
#![cfg(unix)]

use memory_rust_catalog::backup_archive::backup_pinned;
use rusqlite::{Connection, OpenFlags, params};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("memory-backup-{}-{id}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
#[test]
fn rust_backup_preserves_pinned_snapshot_and_refuses_incomplete_or_existing_output() {
    let fixture = Fixture::new();
    let source = fixture.0.join("archive.sqlite");
    let output = fixture.0.join("backup.sqlite");
    let blocked = fixture.0.join("blocked.sqlite");
    let mut writer = Connection::open(&source).unwrap();
    writer
        .execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        INSERT INTO segments(id,state,created_at) VALUES('SEG-1','sealed','2026-01-01');
        CREATE TABLE IF NOT EXISTS replay_marks(id INTEGER PRIMARY KEY);
        INSERT INTO replay_marks VALUES(1);",
        )
        .unwrap();
    let snapshot = "Test Markdown\nМонгол 🦀".as_bytes();
    let sha = format!("{:x}", Sha256::digest(snapshot));
    let title = format!("SEG-1-r1-{}.md", &sha[..16]);
    writer
        .execute(
            "INSERT INTO outbound_revisions VALUES('SEG-1',1,1,?1,?2)",
            params![sha, snapshot],
        )
        .unwrap();
    writer
        .execute(
            "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(1,'SEG-1',1,?1)",
            [&title],
        )
        .unwrap();
    let legacy = "Хуучин \"test\" \n";
    let legacy_sha = format!("{:x}", Sha256::digest(serde_json::to_vec(legacy).unwrap()));
    let legacy_title = format!("SEG-1-r2-{}.md", &legacy_sha[..16]);
    writer
        .execute(
            "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(2,'SEG-1',2,?1)",
            [&legacy_title],
        )
        .unwrap();
    writer
        .execute(
            "INSERT INTO legacy_job_snapshots VALUES(2,?1,?2)",
            params![&legacy_title, legacy.as_bytes()],
        )
        .unwrap();
    let mut reader =
        Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    reader
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
        .unwrap();
    let tx = reader.transaction().unwrap();
    let count: i64 = tx
        .query_row("SELECT count(*) FROM replay_marks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
    {
        let change = writer.transaction().unwrap();
        change
            .execute("INSERT INTO replay_marks VALUES(2)", [])
            .unwrap();
        change.commit().unwrap();
    }
    backup_pinned(&tx, &output).unwrap();
    assert_eq!(output.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        backup_pinned(&tx, &output),
        Err("backup_destination_exists")
    );
    {
        let backup =
            Connection::open_with_flags(&output, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let count: i64 = backup
            .query_row("SELECT count(*) FROM replay_marks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let mode: String = backup
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        let row: (String, Vec<u8>) = backup.query_row(
            "SELECT title,snapshot FROM sync_jobs JOIN outbound_revisions USING(segment_id, revision)", [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(row, (title, snapshot.to_vec()));
        let bytes: Vec<u8> = backup
            .query_row("SELECT snapshot FROM legacy_job_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(bytes, legacy.as_bytes());
    }
    assert!(!fixture.0.join("backup.sqlite-wal").exists());
    assert!(!fixture.0.join("backup.sqlite-shm").exists());
    let sidecar_path = fixture.0.join("reserved.sqlite");
    let sidecar = fixture.0.join("reserved.sqlite-wal");
    fs::write(&sidecar, b"existing WAL").unwrap();
    assert_eq!(
        backup_pinned(&tx, &sidecar_path),
        Err("backup_destination_exists")
    );
    assert!(!sidecar_path.exists());
    assert_eq!(fs::read(sidecar).unwrap(), b"existing WAL");
    drop(tx);

    // An existing output, including a dangling symlink, cannot be replaced.
    let link_path = fixture.0.join("link.sqlite");
    let link_destination = fixture.0.join("link-target.sqlite");
    std::os::unix::fs::symlink(&link_destination, &link_path).unwrap();
    {
        let tx = reader.transaction().unwrap();
        tx.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
            .unwrap();
        assert_eq!(
            backup_pinned(&tx, &link_path),
            Err("backup_destination_exists")
        );
        assert_eq!(fs::read_link(&link_path).unwrap(), link_destination);
    }

    // Changed pending bytes without a matching receipt cannot be copied.
    writer
        .execute(
            "UPDATE outbound_revisions SET snapshot=x'00ff' WHERE revision=1",
            [],
        )
        .unwrap();
    {
        let tx = reader.transaction().unwrap();
        tx.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
            .unwrap();
        assert_eq!(
            backup_pinned(&tx, &blocked),
            Err("backup_snapshot_unavailable")
        );
        assert!(!blocked.exists());
    }
    writer
        .execute(
            "UPDATE outbound_revisions SET snapshot=?1 WHERE revision=1",
            [snapshot],
        )
        .unwrap();

    // This pending row has no surviving snapshot. It must never publish a file.
    writer
        .execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage)
         SELECT id,999, id||'-r999-0000000000000000.md','pending' FROM segments LIMIT 1",
            [],
        )
        .unwrap();
    let tx = reader.transaction().unwrap();
    tx.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
        .unwrap();
    assert_eq!(
        backup_pinned(&tx, &blocked),
        Err("backup_snapshot_unavailable")
    );
    assert!(!blocked.exists());
    assert!(!fs::read_dir(&fixture.0).unwrap().any(|f| {
        f.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".memory-rust-db-")
    }));
}
