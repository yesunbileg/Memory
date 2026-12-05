//! Cross-process lease proof restricted to isolated synthetic archives.
#![cfg(target_os = "linux")]

#[path = "fixtures/synthetic_owner_fence.rs"]
mod fence;

use fence::{ARCHIVE, ENROLLMENT, Error, Fence, LEASE, PREFIX, enroll_synthetic_fixture};
use rusqlite::{Connection, OpenFlags};
use std::{
    env,
    fs::{self, DirBuilder, OpenOptions},
    io::ErrorKind,
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const READY: &str = "synthetic-owner-armed";
const CHILD_FIXTURE: &str = "MEMORY_TEST_FENCED_WRITER_FIXTURE";
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new(enroll: bool) -> (Self, Connection) {
        let dir = loop {
            let candidate = env::temp_dir().join(format!(
                "{PREFIX}{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match DirBuilder::new().mode(0o700).create(&candidate) {
                Ok(()) => break candidate.canonicalize().unwrap(),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("synthetic fixture unavailable: {e}"),
            }
        };
        let fixture = Self(dir);
        let db = Connection::open(fixture.path()).unwrap();
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             INSERT INTO checkpoints VALUES('synthetic-baseline','committed');",
        )
        .unwrap();
        if enroll {
            enroll_synthetic_fixture(&fixture.0).unwrap();
        }
        (fixture, db)
    }

    fn path(&self) -> PathBuf {
        self.0.join(ARCHIVE)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn has_checkpoint(db: &Connection, key: &str) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?1)",
        [key],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn ordinary_unenrolled_client_is_refused_and_cannot_enroll_by_trying_to_open() {
    let (legacy, _keeper) = Fixture::new(false);
    assert!(matches!(Fence::acquire(&legacy.0), Err(Error::NotEnrolled)));
    assert!(!legacy.0.join(LEASE).exists());
    assert!(!legacy.0.join(ENROLLMENT).exists());
}

#[test]
fn an_ordinary_sqlite_writer_is_not_controlled_by_flock_and_blocks_fenced_sql_start() {
    let (fixture, _keeper) = Fixture::new(true);
    let mut lease = Fence::acquire(&fixture.0).unwrap();
    // This deliberately uncoordinated synthetic connection can access SQLite
    // despite flock. An active one must stop fenced SQL at BEGIN IMMEDIATE.
    let raw =
        Connection::open_with_flags(fixture.path(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(matches!(lease.start(), Err(Error::SqlBusy)));
    raw.execute_batch("ROLLBACK").unwrap();
    let fenced = lease.start().unwrap();
    assert!(has_checkpoint(fenced.connection(), "synthetic-baseline"));
}

#[test]
fn replacing_the_lease_or_archive_name_cannot_admit_a_writer_under_old_enrollment() {
    let (fixture, _keeper) = Fixture::new(true);
    let mut fence = Fence::acquire(&fixture.0).unwrap();
    fs::rename(fixture.0.join(LEASE), fixture.0.join("held-old-lease")).unwrap();
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(fixture.0.join(LEASE))
        .unwrap();
    assert!(matches!(fence.start(), Err(Error::Changed)));
    assert!(matches!(Fence::acquire(&fixture.0), Err(Error::Changed)));
    fs::remove_file(fixture.0.join(LEASE)).unwrap();
    fs::rename(fixture.0.join("held-old-lease"), fixture.0.join(LEASE)).unwrap();

    fs::rename(fixture.path(), fixture.0.join("old-synthetic-db")).unwrap();
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(fixture.path())
        .unwrap();
    assert!(matches!(fence.start(), Err(Error::Changed)));
    assert!(matches!(Fence::acquire(&fixture.0), Err(Error::Changed)));
    fs::remove_file(fixture.path()).unwrap();
    fs::rename(fixture.0.join("old-synthetic-db"), fixture.path()).unwrap();
}

struct KillChild(Child);

impl Drop for KillChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn second_process_cannot_start_and_same_lease_inode_recovers_after_owner_sigkill() {
    use std::os::unix::fs::MetadataExt;

    let (fixture, keeper) = Fixture::new(true);
    let lease_inode = fs::metadata(fixture.0.join(LEASE)).unwrap().ino();
    let mut child = KillChild(
        Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", "owner_child"])
            .env(CHILD_FIXTURE, &fixture.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.0.join(READY).exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child did not establish fence"
        );
        assert!(
            Instant::now() < deadline,
            "synthetic writer timed out before arming"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(Fence::acquire(&fixture.0), Err(Error::LeaseBusy)));
    assert!(!has_checkpoint(&keeper, "synthetic-uncommitted-owner"));
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));

    let mut recovered = Fence::acquire(&fixture.0).unwrap();
    assert_eq!(
        fs::metadata(fixture.0.join(LEASE)).unwrap().ino(),
        lease_inode
    );
    let fenced = recovered.start().unwrap();
    let db = fenced.connection();
    assert!(has_checkpoint(db, "synthetic-baseline"));
    assert!(!has_checkpoint(db, "synthetic-uncommitted-owner"));
    assert_eq!(
        db.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    db.execute(
        "INSERT INTO main.checkpoints VALUES('synthetic-after-owner-death','committed')",
        [],
    )
    .unwrap();
    fenced.commit().unwrap();
    assert!(has_checkpoint(&keeper, "synthetic-after-owner-death"));
}

#[test]
#[ignore = "only launched by the synthetic owner SIGKILL test"]
fn owner_child() {
    let root =
        Path::new(&env::var(CHILD_FIXTURE).expect("synthetic owner fixture required")).to_owned();
    let mut lease = Fence::acquire(&root).unwrap();
    let fenced = lease.start().unwrap();
    fenced
        .connection()
        .execute(
            "INSERT INTO main.checkpoints VALUES ('synthetic-uncommitted-owner','test only')",
            [],
        )
        .unwrap();
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(root.join(READY))
        .unwrap();
    thread::sleep(Duration::from_secs(20));
    drop(fenced);
    panic!("test parent did not kill synthetic owner");
}
