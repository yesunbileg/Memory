//! Test-only fence for fixtures created by synthetic_owner_fence.rs.
//! Enrollment is not deployable, an ACL, or proof that arbitrary SQLite users cooperate.

use rusqlite::{Connection, ErrorCode, OpenFlags};
use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open, openat},
    io::Errno,
};
use std::{
    env,
    fs::{self, File, Metadata},
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

pub const PREFIX: &str = "memory-test-synthetic-fenced-owner-";
pub const ARCHIVE: &str = "synthetic-wal.sqlite";
pub const LEASE: &str = "synthetic-owner.lock";
pub const ENROLLMENT: &str = "synthetic-owner.enrollment";
const WAL: &str = "synthetic-wal.sqlite-wal";
const SHM: &str = "synthetic-wal.sqlite-shm";
const DIRTY: &str = "synthetic-wal.sqlite-journal";
const PINNED_NAMES: [&str; 5] = [ARCHIVE, LEASE, WAL, SHM, ENROLLMENT];

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unprotected,
    Unavailable,
    NotEnrolled,
    Changed,
    LeaseBusy,
    SqlBusy,
    SqlUnconfirmed,
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Eq, PartialEq)]
struct Identity {
    dev: u64,
    ino: u64,
    uid: u32,
    mode: u32,
}

impl From<&Metadata> for Identity {
    fn from(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            uid: meta.uid(),
            mode: meta.mode(),
        }
    }
}

fn stat(file: &File) -> Result<Metadata> {
    file.metadata().map_err(|_| Error::Unavailable)
}

fn unprivileged_uid() -> Result<u32> {
    let status = fs::read_to_string("/proc/self/status").map_err(|_| Error::Unprotected)?;
    let uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|value| value.split_whitespace().nth(1))
        .and_then(|field| field.parse::<u32>().ok())
        .filter(|uid| *uid != 0)
        .ok_or(Error::Unprotected)?;
    let effective = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
        .ok_or(Error::Unprotected)?;
    if effective != 0 {
        return Err(Error::Unprotected);
    }
    Ok(uid)
}

fn open_root(path: &Path) -> Result<File> {
    let uid = unprivileged_uid()?;
    let tmp = env::temp_dir()
        .canonicalize()
        .map_err(|_| Error::Unprotected)?;
    if path.parent() != Some(tmp.as_path())
        || path.canonicalize().map_err(|_| Error::Unavailable)? != path
        || !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(PREFIX))
    {
        return Err(Error::Unprotected);
    }
    // Same trusted-ancestor rule as the existing private WAL reader.
    for ancestor in path.ancestors() {
        let meta = fs::symlink_metadata(ancestor).map_err(|_| Error::Unavailable)?;
        if !meta.is_dir()
            || (meta.uid() != 0 && meta.uid() != uid)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        {
            return Err(Error::Unprotected);
        }
    }
    let opened = File::from(
        open(
            path,
            OFlags::RDONLY
                | OFlags::DIRECTORY
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| Error::Unavailable)?,
    );
    let meta = stat(&opened)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
        return Err(Error::Unprotected);
    }
    Ok(opened)
}

fn file_at(root: &File, name: &str, write: bool) -> Result<File> {
    let access = if write { OFlags::RDWR } else { OFlags::RDONLY };
    let opened = File::from(
        openat(
            root,
            name,
            access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| {
            if error == Errno::NOENT && (name == LEASE || name == ENROLLMENT) {
                Error::NotEnrolled
            } else {
                Error::Unprotected
            }
        })?,
    );
    let meta = stat(&opened)?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != stat(root)?.uid()
        || meta.mode() & 0o777 != 0o600
    {
        return Err(Error::Unprotected);
    }
    Ok(opened)
}

fn new_file_at(root: &File, name: &str) -> Result<File> {
    openat(
        root,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map(File::from)
    .map_err(|_| Error::Unavailable)
}

fn enrollment_bytes(root: &File, files: &[File; 4]) -> Result<Vec<u8>> {
    let mut encoded = String::from("synthetic-only-no-production-authority-v1\n");
    for file in std::iter::once(root).chain(files.iter()) {
        let id = Identity::from(&stat(file)?);
        encoded.push_str(&format!("{}:{}:{}:{}\n", id.dev, id.ino, id.uid, id.mode));
    }
    Ok(encoded.into_bytes())
}

fn matches_enrollment(marker: &File, expected: &[u8]) -> Result<()> {
    let mut bytes = Vec::new();
    marker
        .take(512)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Unavailable)?;
    if bytes != expected {
        return Err(Error::Changed);
    }
    Ok(())
}

pub fn enroll_synthetic_fixture(path: &Path) -> Result<()> {
    let root = open_root(path)?;
    // Explicit fixture construction only. Acquire never creates or repairs
    // any lock, database, sidecar, or enrollment file.
    let _lease = new_file_at(&root, LEASE)?;
    let files = [
        file_at(&root, ARCHIVE, false)?,
        file_at(&root, LEASE, false)?,
        file_at(&root, WAL, false)?,
        file_at(&root, SHM, false)?,
    ];
    let mut marker = new_file_at(&root, ENROLLMENT)?;
    marker
        .write_all(&enrollment_bytes(&root, &files)?)
        .map_err(|_| Error::Unavailable)
}

pub struct Fence {
    path: PathBuf,
    directory: File,
    files: [File; 4],
    marker: File,
    enrolled: Vec<u8>,
}

impl Fence {
    pub fn acquire(path: &Path) -> Result<Self> {
        let directory = open_root(path)?;
        let marker = file_at(&directory, ENROLLMENT, false)?;
        let files = [
            file_at(&directory, ARCHIVE, false)?,
            file_at(&directory, LEASE, true)?,
            file_at(&directory, WAL, false)?,
            file_at(&directory, SHM, false)?,
        ];
        let enrolled = enrollment_bytes(&directory, &files)?;
        matches_enrollment(&marker, &enrolled)?;
        flock(&files[1], FlockOperation::NonBlockingLockExclusive).map_err(|error| {
            if error == Errno::WOULDBLOCK {
                Error::LeaseBusy
            } else {
                Error::Unavailable
            }
        })?;
        let lease = Self {
            path: path.to_owned(),
            directory,
            files,
            marker,
            enrolled,
        };
        lease.recheck()?;
        Ok(lease)
    }

    fn recheck(&self) -> Result<()> {
        let current = open_root(&self.path).map_err(|_| Error::Changed)?;
        if Identity::from(&stat(&current)?) != Identity::from(&stat(&self.directory)?) {
            return Err(Error::Changed);
        }
        for (name, held) in PINNED_NAMES
            .into_iter()
            .zip(self.files.iter().chain([&self.marker]))
        {
            let live = file_at(&self.directory, name, false).map_err(|_| Error::Changed)?;
            if Identity::from(&stat(&live)?) != Identity::from(&stat(held)?) {
                return Err(Error::Changed);
            }
            if name == ENROLLMENT {
                matches_enrollment(&live, &self.enrolled)?;
            }
        }
        match openat(
            &self.directory,
            DIRTY,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Err(Errno::NOENT) => Ok(()),
            _ => Err(Error::Changed),
        }
    }

    pub fn start(&mut self) -> Result<FencedWrite<'_>> {
        self.recheck()?;
        // SQLite's VFS must see the consistent absolute archive basename for
        // sidecars. FD checks surround this open; this does not pin an
        // untrusted same-UID race or adopt another SQLite connection.
        let db = Connection::open_with_flags(
            self.path.join(ARCHIVE),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql_failure)?;
        self.recheck()?;
        db.busy_timeout(Duration::ZERO).map_err(sql_failure)?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;
             PRAGMA synchronous=FULL; PRAGMA wal_autocheckpoint=0;",
        )
        .map_err(sql_failure)?;
        let journal: String = db
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .map_err(sql_failure)?;
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(sql_failure)?;
        let synthetic: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key='synthetic-baseline' AND value='committed')",
            [],
            |r| r.get(0),
        ).map_err(sql_failure)?;
        if journal != "wal" || version != 3 || !synthetic {
            return Err(Error::NotEnrolled);
        }
        // Keep the process fence *and* SQLite's distinct writer exclusion.
        db.execute_batch("BEGIN IMMEDIATE").map_err(sql_failure)?;
        self.recheck()?;
        Ok(FencedWrite { lease: self, db })
    }
}

fn sql_failure(error: rusqlite::Error) -> Error {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Error::SqlBusy,
        _ => Error::Unavailable,
    }
}

pub struct FencedWrite<'a> {
    lease: &'a mut Fence,
    db: Connection,
}

impl FencedWrite<'_> {
    pub fn connection(&self) -> &Connection {
        &self.db
    }

    pub fn commit(self) -> Result<()> {
        self.lease.recheck()?;
        self.db
            .execute_batch("COMMIT")
            .map_err(|_| Error::SqlUnconfirmed)
    }
}
