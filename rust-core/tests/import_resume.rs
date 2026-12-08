use memory_rust_catalog::import_resume::{CheckpointMatch, probe_opencode_source_checkpoint};
use rusqlite::{Connection, OpenFlags, Transaction, params};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const ACCOUNT: &str = "synthetic";
const SOURCE: &str = "/synthetic/Монгол 🦀/storage/session/demo/ses_checkpoint.json";
const KEY: &str =
    "opencode:synthetic:/synthetic/Монгол 🦀/storage/session/demo/ses_checkpoint.json";
const PREVIOUS: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const NEXT: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
static SEQ: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> (Self, Connection, Connection) {
        let path = std::env::temp_dir().join(format!(
            "memory-import-resume-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        let fixture = Self(path);
        let db = fixture.db_path();
        let owner = Connection::open(&db).unwrap();
        owner.execute_batch(SCHEMA).unwrap();
        owner
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        let reader = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader.execute_batch("PRAGMA trusted_schema=OFF;").unwrap();
        (fixture, owner, reader)
    }

    fn db_path(&self) -> PathBuf {
        self.0.join("archive.sqlite")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pin(tx: &Transaction<'_>) {
    tx.query_row("SELECT count(*) FROM main.checkpoints", [], |row| {
        row.get::<_, i64>(0)
    })
    .unwrap();
}

fn probe(tx: &Transaction<'_>, fingerprint: &str) -> CheckpointMatch {
    probe_opencode_source_checkpoint(tx, ACCOUNT, Path::new(SOURCE), fingerprint).unwrap()
}

#[test]
fn exact_source_fingerprints_follow_the_pinned_view_without_reading_bodies() {
    let (fixture, mut writer, mut reader) = Fixture::new();
    let absent = reader.transaction().unwrap();
    pin(&absent);
    assert_eq!(probe(&absent, PREVIOUS), CheckpointMatch::NeedsImport);
    assert_eq!(
        probe_opencode_source_checkpoint(&absent, "different", Path::new(SOURCE), PREVIOUS),
        Ok(CheckpointMatch::NeedsImport),
    );
    writer
        .execute(
            "INSERT INTO main.checkpoints VALUES(?1,?2)",
            params![KEY, PREVIOUS],
        )
        .unwrap();
    assert_eq!(probe(&absent, PREVIOUS), CheckpointMatch::NeedsImport);
    absent.rollback().unwrap();

    let earlier = reader.transaction().unwrap();
    pin(&earlier);
    let wal = fixture.0.join("archive.sqlite-wal");
    let unchanged = [
        fs::read(fixture.db_path()).unwrap(),
        fs::read(&wal).unwrap(),
    ];
    assert_eq!(probe(&earlier, PREVIOUS), CheckpointMatch::ExactMatch);
    assert_eq!(probe(&earlier, NEXT), CheckpointMatch::NeedsImport);
    assert_eq!(
        [
            fs::read(fixture.db_path()).unwrap(),
            fs::read(&wal).unwrap()
        ],
        unchanged
    );
    let pending = writer.transaction().unwrap();
    pending
        .execute(
            "UPDATE main.checkpoints SET value=?1 WHERE key=?2",
            params![NEXT, KEY],
        )
        .unwrap();
    assert_eq!(probe(&earlier, PREVIOUS), CheckpointMatch::ExactMatch);
    assert_eq!(probe(&earlier, NEXT), CheckpointMatch::NeedsImport);
    pending.commit().unwrap();
    assert_eq!(probe(&earlier, NEXT), CheckpointMatch::NeedsImport);
    earlier.rollback().unwrap();

    let newer = reader.transaction().unwrap();
    pin(&newer);
    assert_eq!(probe(&newer, PREVIOUS), CheckpointMatch::NeedsImport);
    assert_eq!(probe(&newer, NEXT), CheckpointMatch::ExactMatch);
    newer.rollback().unwrap();

    // A BLOB with the same bytes is not equal to a Python str.
    writer
        .execute(
            "UPDATE main.checkpoints SET value=?1 WHERE key=?2",
            params![NEXT.as_bytes(), KEY],
        )
        .unwrap();
    let blob = reader.transaction().unwrap();
    pin(&blob);
    assert_eq!(probe(&blob, NEXT), CheckpointMatch::NeedsImport);
}

#[test]
fn ordinary_readonly_wal_owner_and_bounded_inputs_are_required() {
    let (_fixture, mut owner, mut reader) = Fixture::new();
    let unpinned = reader.transaction().unwrap();
    assert_eq!(
        probe_opencode_source_checkpoint(&unpinned, ACCOUNT, Path::new(SOURCE), PREVIOUS),
        Err("snapshot_not_pinned")
    );
    pin(&unpinned);
    for (account, path, fingerprint) in [
        ("", SOURCE, PREVIOUS),
        (ACCOUNT, "../relative.json", PREVIOUS),
        (ACCOUNT, SOURCE, "not-a-sha-256"),
        (ACCOUNT, SOURCE, ""),
    ] {
        assert_eq!(
            probe_opencode_source_checkpoint(&unpinned, account, Path::new(path), fingerprint),
            Err("invalid_source_checkpoint_request")
        );
    }
    let writable = owner.transaction().unwrap();
    pin(&writable);
    assert_eq!(
        probe_opencode_source_checkpoint(&writable, ACCOUNT, Path::new(SOURCE), PREVIOUS),
        Err("readonly_owner_required")
    );
}

#[test]
#[ignore = "requires Python 3.12 with Memory runtime dependencies and Node 24"]
fn checkpoint_probe_matches_ordinary_python_collect_on_synthetic_archive() {
    use serde_json::Value;
    use std::{path::Path, process::Command};

    let (fixture, owner, reader) = Fixture::new();
    drop(reader);
    drop(owner);
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let python = std::env::var_os("AI_MEMORY_IMPORT_RESUME_TEST_PYTHON")
        .expect("set AI_MEMORY_IMPORT_RESUME_TEST_PYTHON to the test interpreter");
    let output = Command::new(python)
        .arg(core.join("tests/import_resume_python_oracle.py"))
        .arg(&fixture.0)
        .env("PYTHONPATH", core.parent().unwrap().join("src"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "synthetic Python collector failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    let source = Path::new(data["source"].as_str().unwrap());
    let original = data["original"].as_str().unwrap();
    let refreshed = data["refreshed"].as_str().unwrap();

    for (name, good, old) in [
        ("before.sqlite", original, refreshed),
        ("after.sqlite", refreshed, original),
    ] {
        let mut read =
            Connection::open_with_flags(fixture.0.join(name), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        read.execute_batch("PRAGMA trusted_schema=OFF").unwrap();
        let tx = read.transaction().unwrap();
        pin(&tx);
        assert_eq!(
            probe_opencode_source_checkpoint(&tx, "local", source, good),
            Ok(CheckpointMatch::ExactMatch)
        );
        assert_eq!(
            probe_opencode_source_checkpoint(&tx, "local", source, old),
            Ok(CheckpointMatch::NeedsImport)
        );
    }
}

#[cfg(unix)]
#[test]
#[ignore = "requires Python with Memory runtime dependencies"]
fn sqlite_database_stamps_match_python_and_drive_pinned_checkpoint_decisions() {
    use memory_rust_catalog::import_resume::{SourceStamp, fingerprint_opencode_database};
    use std::process::Command;

    let (fixture, mut owner, mut reader) = Fixture::new();
    let directory = fixture.0.join("Монгол 🦀 \" \\ \t \u{7f}");
    fs::create_dir(&directory).unwrap();
    let database = directory.join("opencode.db");
    let wal = directory.join("opencode.db-wal");
    let mut source = Connection::open(&database).unwrap();
    source
        .execute_batch("CREATE TABLE fixture(body TEXT); PRAGMA journal_mode=WAL;")
        .unwrap();
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let python = std::env::var_os("AI_MEMORY_IMPORT_RESUME_TEST_PYTHON")
        .expect("set AI_MEMORY_IMPORT_RESUME_TEST_PYTHON to the test interpreter");
    let capture = |include_wal: bool| {
        let metadata = fs::metadata(&database).unwrap();
        let wal_metadata = include_wal.then(|| fs::metadata(&wal).unwrap());
        let candidate = fingerprint_opencode_database(
            SourceStamp {
                path: &database,
                metadata: &metadata,
            },
            wal_metadata.as_ref().map(|metadata| SourceStamp {
                path: &wal,
                metadata,
            }),
        )
        .unwrap();
        for selected in [&database, &directory] {
            let output = Command::new(&python)
                .args([
                    "-c",
                    "from pathlib import Path; from ai_memory.importer import _fingerprint; import sys; p=Path(sys.argv[1]); print(_fingerprint('opencode', p, p, '', False))",
                ])
                .arg(selected)
                .env("PYTHONPATH", core.parent().unwrap().join("src"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
            assert_eq!(
                candidate,
                std::str::from_utf8(&output.stdout).unwrap().trim()
            );
        }
        candidate
    };

    assert!(!wal.exists());
    let original = capture(false);
    let key = format!("opencode:{ACCOUNT}:{}", database.display());
    owner
        .execute(
            "INSERT INTO main.checkpoints VALUES(?1,?2)",
            params![key, original],
        )
        .unwrap();
    let earlier = reader.transaction().unwrap();
    pin(&earlier);
    assert_eq!(
        probe_opencode_source_checkpoint(&earlier, ACCOUNT, &database, &original),
        Ok(CheckpointMatch::ExactMatch)
    );

    let change = source.transaction().unwrap();
    change
        .execute("INSERT INTO fixture VALUES('change')", [])
        .unwrap();
    change.commit().unwrap();
    let refreshed = capture(true);
    assert_ne!(original, refreshed);
    let update = owner.transaction().unwrap();
    update
        .execute(
            "UPDATE main.checkpoints SET value=?1 WHERE key=?2",
            params![refreshed, key],
        )
        .unwrap();
    update.rollback().unwrap();
    assert_eq!(
        probe_opencode_source_checkpoint(&earlier, ACCOUNT, &database, &refreshed),
        Ok(CheckpointMatch::NeedsImport)
    );
    earlier.rollback().unwrap();
    let fresh = reader.transaction().unwrap();
    pin(&fresh);
    assert_eq!(
        probe_opencode_source_checkpoint(&fresh, ACCOUNT, &database, &refreshed),
        Ok(CheckpointMatch::NeedsImport)
    );
    fresh.rollback().unwrap();

    owner
        .execute(
            "UPDATE main.checkpoints SET value=?1 WHERE key=?2",
            params![refreshed, key],
        )
        .unwrap();
    let fresh = reader.transaction().unwrap();
    pin(&fresh);
    assert_eq!(
        probe_opencode_source_checkpoint(&fresh, ACCOUNT, &database, &refreshed),
        Ok(CheckpointMatch::ExactMatch)
    );
}

#[cfg(unix)]
#[test]
fn opencode_database_stamps_require_matching_regular_file_paths() {
    use memory_rust_catalog::import_resume::{SourceStamp, fingerprint_opencode_database};

    let (fixture, _owner, _reader) = Fixture::new();
    let database = fixture.0.join("opencode.db");
    fs::write(&database, []).unwrap();
    let metadata = fs::metadata(&database).unwrap();
    let stamp = || SourceStamp {
        path: &database,
        metadata: &metadata,
    };
    assert_eq!(
        fingerprint_opencode_database(stamp(), None).unwrap().len(),
        64
    );
    assert_eq!(
        fingerprint_opencode_database(
            stamp(),
            Some(SourceStamp {
                path: &fixture.0.join("other/opencode.db-wal"),
                metadata: &metadata,
            })
        ),
        Err("invalid_source_stamp")
    );
    assert_eq!(
        fingerprint_opencode_database(
            SourceStamp {
                path: Path::new("opencode.db"),
                metadata: &metadata,
            },
            None,
        ),
        Err("invalid_source_stamp")
    );
    assert_eq!(
        fingerprint_opencode_database(
            SourceStamp {
                path: &database,
                metadata: &fs::metadata(&fixture.0).unwrap(),
            },
            None,
        ),
        Err("invalid_source_stamp")
    );
}
