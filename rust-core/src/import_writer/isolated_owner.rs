//! Building block for a future Linux service; no ordinary CLI opens this writer.
//!
//! The service administrator provisions a *new* archive inode in a service-UID
//! private directory. Importing an old inode, chmod/chown, and moving an existing
//! path here are not equivalent: they do not revoke old file descriptors.
//! No helper opens the user's archive or constitutes authorization to cut over.

use super::{DetachedBrowserReceipt, DetachedImportError, Result, browser_packet, storage};
use rusqlite::{Connection, OpenFlags};
use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open},
    net::sockopt::socket_peercred,
    process::geteuid,
};
use serde_json::Value;
use std::{
    fs::{self, File},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    time::Duration,
};

mod bound_read;
mod conversation_metadata;
mod provision;
mod transport;
pub use provision::{assess_portable, provision_portable};
pub use transport::BrowserWriterListener;

const DB: &str = "archive.sqlite";
const MAX_PACKET: usize = 16 * 1024 * 1024;

// Root remains trusted, not an allowed peer. Reject the usual overflow UID too:
// a credential translated this way is not evidence of a distinct mapped user.
fn distinct_unprivileged(service: u32, peer: u32) -> bool {
    let overflow = fs::read_to_string("/proc/sys/kernel/overflowuid")
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok());
    overflow.is_some_and(|overflow| {
        service != 0 && peer != 0 && service != peer && service != overflow && peer != overflow
    })
}

#[derive(Copy, Clone, Eq, PartialEq)]
struct Inode(u64, u64);

impl Inode {
    fn of(meta: &fs::Metadata) -> Self {
        Self(meta.dev(), meta.ino())
    }
}

struct Paths {
    root: PathBuf,
    uid: u32,
    dir: File,
    dir_inode: Inode,
    archive_inode: Inode,
}

fn valid_file(meta: &fs::Metadata, uid: u32) -> bool {
    meta.is_file() && meta.uid() == uid && meta.nlink() == 1 && meta.mode() & 0o7777 == 0o600
}

impl Paths {
    fn check_ancestors(root: &Path, uid: u32) -> Result<()> {
        if !root.is_absolute() {
            return Err(DetachedImportError::OwnerRequired);
        }
        for parent in root.ancestors().skip(1) {
            let meta =
                fs::symlink_metadata(parent).map_err(|_| DetachedImportError::OwnerRequired)?;
            // Even 0700 at the leaf does not stop a caller from swapping that
            // leaf if one of its ancestors is caller-owned or writable.
            if !meta.is_dir()
                || !matches!(meta.uid(), 0) && meta.uid() != uid
                || meta.mode() & 0o022 != 0
            {
                return Err(DetachedImportError::OwnerRequired);
            }
        }
        Ok(())
    }

    fn open(root: &Path, uid: u32) -> Result<Self> {
        Self::check_ancestors(root, uid)?;
        if root.canonicalize().ok().as_deref() != Some(root) {
            return Err(DetachedImportError::OwnerRequired);
        }
        let invalid = |_| DetachedImportError::OwnerRequired;
        let dir = File::from(
            open(
                root,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(invalid)?,
        );
        // Keep this lock through connection destruction. The lock is on the
        // existing directory inode, not an unlinkable, separate lock file.
        flock(&dir, FlockOperation::NonBlockingLockExclusive).map_err(|error| {
            if error == rustix::io::Errno::WOULDBLOCK {
                DetachedImportError::Busy
            } else {
                DetachedImportError::OwnerRequired
            }
        })?;
        let dir_inode = Inode::of(
            &dir.metadata()
                .map_err(|_| DetachedImportError::OwnerRequired)?,
        );
        let archive_inode = Inode::of(
            &fs::symlink_metadata(root.join(DB)).map_err(|_| DetachedImportError::OwnerRequired)?,
        );
        let paths = Self {
            root: root.to_owned(),
            uid,
            dir,
            dir_inode,
            archive_inode,
        };
        paths.check()?;
        Ok(paths)
    }

    fn check(&self) -> Result<()> {
        let invalid = |_| DetachedImportError::OwnerRequired;
        Self::check_ancestors(&self.root, self.uid)?;
        let leaf = fs::symlink_metadata(&self.root).map_err(invalid)?;
        let file = fs::symlink_metadata(self.root.join(DB)).map_err(invalid)?;
        let held_dir = self.dir.metadata().map_err(invalid)?;
        if [&leaf, &held_dir].into_iter().any(|meta| {
            !meta.is_dir()
                || meta.uid() != self.uid
                || meta.mode() & 0o7777 != 0o700
                || Inode::of(meta) != self.dir_inode
        }) || !valid_file(&file, self.uid)
            || Inode::of(&file) != self.archive_inode
        {
            return Err(DetachedImportError::OwnerRequired);
        }
        for (name, allowed) in [
            ("archive.sqlite-wal", true),
            ("archive.sqlite-shm", true),
            ("archive.sqlite-journal", false),
        ] {
            match fs::symlink_metadata(self.root.join(name)) {
                Ok(meta) if allowed && valid_file(&meta, self.uid) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(DetachedImportError::OwnerRequired),
            }
        }
        Ok(())
    }
}

fn supported_identity(db: &Connection) -> Result<String> {
    let encoded: String = db
        .query_row(
            "SELECT value FROM settings WHERE key='archive_instance_id'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows | rusqlite::Error::InvalidColumnType(..) => {
                DetachedImportError::UnsupportedArchive
            }
            other => storage(other),
        })?;
    serde_json::from_str::<String>(&encoded)
        .ok()
        .filter(|value| valid_identity(value))
        .ok_or(DetachedImportError::UnsupportedArchive)
}

fn valid_identity(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn read_snapshot<T>(
    paths: &Paths,
    project: impl FnOnce(&rusqlite::Transaction<'_>, String) -> T,
) -> Result<T> {
    read_snapshot_with(paths, super::offline_state, project)
}

fn read_snapshot_with<T>(
    paths: &Paths,
    admit: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<()>,
    project: impl FnOnce(&rusqlite::Transaction<'_>, String) -> T,
) -> Result<T> {
    paths.check()?;
    let mut db = Connection::open_with_flags(
        paths.root.join(DB),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(storage)?;
    db.busy_timeout(Duration::from_millis(250))
        .map_err(storage)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
        .map_err(storage)?;
    let tx = db.transaction().map_err(storage)?;
    let journal: String = tx
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(storage)?;
    if journal != "wal" {
        return Err(DetachedImportError::OwnerRequired);
    }
    admit(&tx)?;
    let projected = project(&tx, supported_identity(&tx)?);
    tx.rollback().map_err(storage)?;
    paths.check()?;
    Ok(projected)
}

/// A prospective installed service must provision a new private storage inode
/// out of band, before giving clients a socket. This API cannot enroll an
/// old Store, verify source migration, or validate a deployment's provisioning.
pub struct IsolatedOwner {
    // Field drop order keeps the directory lock until after SQLite is closed.
    db: Connection,
    paths: Paths,
    peer_uid: u32,
    bound_read: Option<bound_read::Scope>,
    live_scope: Option<super::canonical_live::Scope>,
}

impl IsolatedOwner {
    pub fn open_preprovisioned(root: &Path, peer_uid: u32) -> Result<Self> {
        let uid = geteuid().as_raw();
        if !distinct_unprivileged(uid, peer_uid) {
            return Err(DetachedImportError::OwnerRequired);
        }
        Self::open_owned(root, uid, peer_uid)
    }

    /// Shipping browser listener admission. Keep the directory fence from
    /// the read-only eligibility check through opening the write connection.
    /// Bound archives still require a separately reviewed production route.
    pub fn open_browser_service(root: &Path, peer_uid: u32) -> Result<Self> {
        let uid = geteuid().as_raw();
        if !distinct_unprivileged(uid, peer_uid) {
            return Err(DetachedImportError::OwnerRequired);
        }
        Self::open_browser_service_owned(root, uid, peer_uid)
    }

    /// Explicit local ingestion service for a preprovisioned, canonical WAL
    /// archive, including existing publication history. Does not authorize
    /// provider work, legacy-writer takeover, or ordinary browser dispatch.
    pub fn open_live_writer_service(root: &Path, peer_uid: u32, expected: &str) -> Result<Self> {
        let uid = geteuid().as_raw();
        if !distinct_unprivileged(uid, peer_uid) || !valid_identity(expected) {
            return Err(DetachedImportError::OwnerRequired);
        }
        let paths = Paths::open(root, uid)?;
        let scope = read_snapshot_with(
            &paths,
            |_| Ok(()),
            |tx, _| super::canonical_live::Scope::capture(tx, expected),
        )??;
        let mut owner = Self::open_owned_paths(paths, peer_uid)?;
        owner.live_scope = Some(scope);
        Ok(owner)
    }

    /// The caller must independently authenticate the source and normalize a
    /// default Store packet. Kernel peer credentials and the provisioned
    /// owner lease are checked here; no generic transport route is enabled.
    pub fn live_packet(
        &mut self,
        peer: &UnixStream,
        archive_instance: &str,
        normalized: &[Value],
    ) -> Result<DetachedBrowserReceipt> {
        self.authenticate_peer(peer)?;
        let scope = self
            .live_scope
            .as_ref()
            .ok_or(DetachedImportError::OwnerRequired)?;
        if !scope.matches(archive_instance) || self.bound_read.is_some() {
            return Err(DetachedImportError::UnsupportedArchive);
        }
        self.paths.check()?;
        super::write_settings(&self.db, "wal")?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage)?;
        let result = (|| {
            scope.verify(&tx)?;
            let receipt = super::apply_admitted_live_rows(&tx, archive_instance, normalized)?;
            scope.verify(&tx)?;
            self.paths.check()?;
            Ok(receipt)
        })();
        let receipt = match result {
            Ok(value) => value,
            Err(error) => {
                tx.rollback()
                    .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
                return Err(error);
            }
        };
        tx.commit()
            .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
        self.paths
            .check()
            .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
        Ok(receipt)
    }

    fn open_browser_service_owned(root: &Path, uid: u32, peer_uid: u32) -> Result<Self> {
        let paths = Paths::open(root, uid)?;
        read_snapshot(&paths, |_, _| ())?;
        Self::open_owned_paths(paths, peer_uid)
    }

    /// Explicit bound local read service; never opens a writable SQLite handle.
    pub fn open_bound_read_service(root: &Path, peer_uid: u32, expected: &str) -> Result<Self> {
        let uid = geteuid().as_raw();
        if !distinct_unprivileged(uid, peer_uid) || !valid_identity(expected) {
            return Err(DetachedImportError::OwnerRequired);
        }
        Self::open_bound_read_owned(root, uid, peer_uid, expected)
    }

    fn open_bound_read_owned(root: &Path, uid: u32, peer_uid: u32, expected: &str) -> Result<Self> {
        let paths = Paths::open(root, uid)?;
        let scope =
            read_snapshot_with(&paths, |_| Ok(()), |tx, _| bound_read::Scope::capture(tx))??;
        if !scope.matches_archive(expected) {
            return Err(DetachedImportError::UnsupportedArchive);
        }
        let db = Connection::open_with_flags(
            paths.root.join(DB),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(storage)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
            .map_err(storage)?;
        paths.check()?;
        Ok(Self {
            db,
            paths,
            peer_uid,
            bound_read: Some(scope),
            live_scope: None,
        })
    }

    fn local_read<T>(
        &self,
        project: impl FnOnce(&rusqlite::Transaction<'_>, String) -> T,
    ) -> Result<T> {
        match &self.bound_read {
            Some(scope) => read_snapshot_with(&self.paths, |tx| scope.verify(tx), project),
            None => read_snapshot(&self.paths, project),
        }
    }

    /// Check the explicit layout, schema and identity without binding a
    /// listener or committing any archive changes. This cannot prove that
    /// the selected client can connect, that provisioning used a fresh inode,
    /// or that all legacy writers are fenced.
    pub fn check_preprovisioned(root: &Path, socket: &Path, peer_uid: u32) -> Result<()> {
        let uid = geteuid().as_raw();
        if !distinct_unprivileged(uid, peer_uid) {
            return Err(DetachedImportError::OwnerRequired);
        }
        Self::check_layout(root, socket, uid)
    }

    fn check_layout(root: &Path, socket: &Path, uid: u32) -> Result<()> {
        transport::validate_location(root, uid, socket)
            .map_err(|_| DetachedImportError::OwnerRequired)?;
        let paths = Paths::open(root, uid)?;
        read_snapshot(&paths, |_, _| ())
    }

    fn open_owned(root: &Path, uid: u32, peer_uid: u32) -> Result<Self> {
        let paths = Paths::open(root, uid)?;
        Self::open_owned_paths(paths, peer_uid)
    }

    fn open_owned_paths(paths: Paths, peer_uid: u32) -> Result<Self> {
        let db = Connection::open_with_flags(
            paths.root.join(DB),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(storage)?;
        db.busy_timeout(Duration::from_millis(250))
            .map_err(storage)?;
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
        )
        .map_err(storage)?;
        paths.check()?;
        super::write_settings(&db, "wal")?;
        Ok(Self {
            paths,
            db,
            peer_uid,
            bound_read: None,
            live_scope: None,
        })
    }

    /// The service must pass the accepted end of a connected Unix socket in
    /// the same namespace, and bounded records it has already authenticated
    /// and normalized. A peer UID authorizes access to this method, not the
    /// browser-level claims in the records. A committed result is returned to
    /// the service only; no ambiguous failure permits another writer.
    pub fn browser_packet(
        &mut self,
        peer: &UnixStream,
        archive_instance: &str,
        normalized: &[Value],
    ) -> Result<DetachedBrowserReceipt> {
        self.authenticate_peer(peer)?;
        self.commit_browser(archive_instance, normalized)
    }

    // Only reached after SO_PEERCRED. No write-capable handle is exposed
    // to this route; the owner retains the directory fence for the read.
    fn describe_archive(&self) -> Result<String> {
        if self.bound_read.is_some() {
            return Err(DetachedImportError::UnsupportedState);
        }
        read_snapshot(&self.paths, |_, identity| identity)
    }

    fn read_projection(
        &self,
        expected: &str,
        chat_id: Option<&str>,
    ) -> Result<crate::CatalogResult<Vec<u8>>> {
        if self.bound_read.is_some() && chat_id.is_none() {
            return Err(DetachedImportError::UnsupportedState);
        }
        self.local_read(|tx, identity| {
            if expected != identity {
                return Err("archive_changed");
            }
            match chat_id {
                Some(id) => crate::show::live_show_pretty(tx, id),
                None => crate::archive_status::cli_pretty(tx, true),
            }
        })
    }

    fn read_conversation_metadata(
        &self,
        expected: &str,
        chat_id: &str,
    ) -> Result<crate::CatalogResult<Vec<u8>>> {
        self.local_read(|tx, identity| {
            if expected != identity {
                return Err("archive_changed");
            }
            conversation_metadata::project(tx, chat_id)
        })
    }

    /// The MCP local-only projection is narrower than CLI status. Keep the
    /// archive instance check and all provider/mode admission in one read.
    fn read_mcp_local_status(&self, expected: &str) -> Result<crate::CatalogResult<Vec<u8>>> {
        if self.bound_read.is_some() {
            return Err(DetachedImportError::UnsupportedState);
        }
        read_snapshot(&self.paths, |tx, identity| {
            if expected != identity {
                return Err("archive_changed");
            }
            let plan = crate::archive_status::optional_setting(tx, "cold_archive_plan")
                .ok_or("projection_unsupported")?;
            if plan.as_ref().is_some_and(crate::archive_status::truthy) {
                return Err("projection_unsupported");
            }
            let status = crate::archive_status::snapshot(tx, crate::live_counts(tx)?)
                .ok_or("projection_unsupported")?;
            let mut bytes = serde_json::to_vec(&status).map_err(|_| "projection_unsupported")?;
            bytes.push(b'\n');
            Ok(bytes)
        })
    }

    fn authenticate_peer(&self, peer: &UnixStream) -> Result<()> {
        let peer_uid = socket_peercred(peer)
            .map_err(|_| DetachedImportError::OwnerRequired)?
            .uid
            .as_raw();
        if peer_uid != self.peer_uid || !distinct_unprivileged(self.paths.uid, peer_uid) {
            return Err(DetachedImportError::OwnerRequired);
        }
        Ok(())
    }

    fn commit_browser(
        &mut self,
        archive_instance: &str,
        normalized: &[Value],
    ) -> Result<DetachedBrowserReceipt> {
        self.commit_browser_checked(archive_instance, normalized, || {})
    }

    fn commit_browser_checked(
        &mut self,
        archive_instance: &str,
        normalized: &[Value],
        before_path_recheck: impl FnOnce(),
    ) -> Result<DetachedBrowserReceipt> {
        if self.bound_read.is_some() || self.live_scope.is_some() {
            return Err(DetachedImportError::UnsupportedState);
        }
        self.paths.check()?;
        if normalized.len() > 100
            || serde_json::to_vec(normalized)
                .map_err(|_| DetachedImportError::RequiresReconciliation)?
                .len()
                > MAX_PACKET
        {
            return Err(DetachedImportError::RequiresReconciliation);
        }
        let paths = &self.paths;
        let result = browser_packet(&mut self.db, archive_instance, normalized, "wal", || {
            before_path_recheck();
            paths.check()
        })?;
        paths
            .check()
            .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
        Ok(result)
    }
}

// Test fixtures may live outside a shared checkout, but must pass the
// same ancestor checks as production owner storage.
#[cfg(test)]
fn checked_test_fixture_parent(path: &Path) -> Option<PathBuf> {
    let parent = path.canonicalize().ok()?;
    let uid = geteuid().as_raw();
    Paths::check_ancestors(&parent.join("synthetic-fixture"), uid).ok()?;
    // The parent need not itself be 0700: each fixture atomically creates
    // its own 0700 leaf. Require a directory writable by this test UID.
    let meta = parent.symlink_metadata().ok()?;
    (meta.uid() == uid && meta.mode() & 0o300 == 0o300).then_some(parent)
}

#[cfg(test)]
pub(crate) fn test_fixture_parent(preferred: &Path) -> PathBuf {
    if let Some(root) = std::env::var_os("MEMORY_TEST_PRIVATE_ROOT") {
        return checked_test_fixture_parent(Path::new(&root))
            .expect("MEMORY_TEST_PRIVATE_ROOT must have verified private ancestors");
    }
    // Shared checkouts and temporary HOME directories can be under writable
    // ancestors. A Linux per-UID runtime directory provides an independent
    // trusted parent, even if HOME is unset or deliberately isolated by CI.
    // A normal 0755 home is also eligible if its ancestors pass the exact
    // production check. Never use /tmp merely because the leaf is private.
    let runtime = PathBuf::from("/run/user").join(geteuid().as_raw().to_string());
    let home = std::env::home_dir();
    let build_home = option_env!("HOME").map(Path::new);
    [
        Some(preferred),
        home.as_deref(),
        Some(runtime.as_path()),
        build_home,
    ]
    .into_iter()
    .flatten()
    .find_map(checked_test_fixture_parent)
    .expect("no trusted writable parent for private synthetic fixture")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
        sync::atomic::{AtomicUsize, Ordering},
    };

    const INSTANCE: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "abcdef0123456789abcdef0123456789";
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let parent = test_fixture_parent(Path::new(env!("CARGO_MANIFEST_DIR")));
            let path = loop {
                let path = parent.join(format!(
                    ".isolated-owner-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => break path,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create private fixture: {e}"),
                }
            };
            let fixture = Self(path);
            let db = Connection::open(fixture.0.join(DB)).unwrap();
            fs::set_permissions(fixture.0.join(DB), fs::Permissions::from_mode(0o600)).unwrap();
            db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
                .unwrap();
            db.execute(
                "INSERT INTO settings VALUES ('archive_instance_id', ?1)",
                [json!(INSTANCE).to_string()],
            )
            .unwrap();
            db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
            fixture
        }

        // Only bypass the distinct-UID deployment check for private
        // test storage. Exercise the exact production file/SQLite checks.
        #[track_caller]
        fn owner(&self) -> IsolatedOwner {
            let uid = geteuid().as_raw();
            IsolatedOwner::open_owned(&self.0, uid, uid.wrapping_add(1)).unwrap()
        }

        #[track_caller]
        fn reopen_after_drop(&self) -> IsolatedOwner {
            let uid = geteuid().as_raw();
            let limit = std::time::Instant::now() + Duration::from_secs(1);
            loop {
                match IsolatedOwner::open_owned(&self.0, uid, uid.wrapping_add(1)) {
                    Ok(owner) => return owner,
                    // The test runner may fork another test child concurrently.
                    // Its inherited descriptor can hold the same flock until
                    // exec closes it. Only a restart after dropping our owner
                    // tolerates that bounded Busy; production still never waits.
                    Err(DetachedImportError::Busy) if std::time::Instant::now() < limit => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("could not reopen isolated test archive: {error:?}"),
                }
            }
        }

        fn state(&self) -> (usize, usize) {
            let db = Connection::open_with_flags(self.0.join(DB), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
            db.query_row(
                "SELECT (SELECT count(*) FROM conversations), (SELECT count(*) FROM messages)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn packet() -> Vec<Value> {
        serde_json::from_str::<Value>(include_str!(
            "../../tests/fixtures/import_writer_oracle.json"
        ))
        .unwrap()["input"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn writable_ancestor_is_not_an_eligible_fixture_or_owner_root() {
        let fixture = Fixture::new();
        let shared = fixture.0.join("shared");
        fs::DirBuilder::new().mode(0o700).create(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        let private = shared.join("private");
        fs::DirBuilder::new().mode(0o700).create(&private).unwrap();
        assert!(checked_test_fixture_parent(&private).is_none());
        assert_eq!(
            Paths::check_ancestors(&private, geteuid().as_raw()),
            Err(DetachedImportError::OwnerRequired)
        );
        assert!(checked_test_fixture_parent(&fixture.0).is_some());
    }

    #[test]
    fn trusted_nonprivate_parent_can_host_restrictive_fixture() {
        let fixture = Fixture::new();
        let parent = fixture.0.join("normal-home");
        fs::DirBuilder::new().mode(0o700).create(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(checked_test_fixture_parent(&parent), Some(parent.clone()));
        let private = parent.join("private");
        fs::DirBuilder::new().mode(0o700).create(&private).unwrap();
        assert_eq!(private.symlink_metadata().unwrap().mode() & 0o7777, 0o700);
        assert_eq!(Paths::check_ancestors(&private, geteuid().as_raw()), Ok(()));
    }

    #[test]
    fn peer_credentials_deny_same_uid_before_ingest_even_on_private_wal() {
        let fixture = Fixture::new();
        let uid = geteuid().as_raw();
        assert!(matches!(
            IsolatedOwner::open_preprovisioned(&fixture.0, uid),
            Err(DetachedImportError::OwnerRequired)
        ));
        let mut owner = fixture.owner();
        let (peer, _client) = UnixStream::pair().unwrap();
        assert_eq!(
            owner.browser_packet(&peer, INSTANCE, &packet()),
            Err(DetachedImportError::OwnerRequired)
        );
        assert_eq!(fixture.state(), (0, 0));
    }

    #[test]
    fn browser_transaction_is_fenced_and_replay_idempotent() {
        let fixture = Fixture::new();
        let mut owner = fixture.owner();
        assert!(matches!(
            Paths::open(&fixture.0, geteuid().as_raw()),
            Err(DetachedImportError::Busy)
        ));
        let mut packet = packet();
        assert_eq!(
            owner.commit_browser(OTHER, &packet),
            Err(DetachedImportError::RequiresReconciliation)
        );
        assert_eq!(fixture.state(), (0, 0));
        let first = owner.commit_browser(INSTANCE, &packet[..1]).unwrap();
        assert_eq!((first.created, first.updated, first.unchanged), (1, 0, 0));
        let before = fixture.state();
        let count = owner.db.total_changes();
        packet.reverse();
        packet[1]["messages"][0]["text"] = json!("synthetic competing text");
        assert_eq!(
            owner.commit_browser(INSTANCE, &packet),
            Err(DetachedImportError::RequiresReconciliation)
        );
        assert!(owner.db.total_changes() > count);
        assert_eq!(fixture.state(), before);
        let replay = owner
            .commit_browser(INSTANCE, &self::packet()[..1])
            .unwrap();
        assert_eq!(
            (replay.created, replay.updated, replay.unchanged),
            (0, 0, 1)
        );
        assert_eq!(fixture.state(), before);
        drop(owner);
        let mut restarted = fixture.reopen_after_drop();
        assert_eq!(
            restarted
                .commit_browser(INSTANCE, &self::packet()[1..])
                .unwrap()
                .created,
            1
        );
        super::super::synthetic_wal_tests::assert_python_parity(&restarted.db);
    }

    #[test]
    fn path_swaps_hard_links_and_sidecar_symlinks_fail_closed() {
        let fixture = Fixture::new();
        let uid = geteuid().as_raw();
        let db_path = fixture.0.join(DB);
        fs::hard_link(&db_path, fixture.0.join("hard")).unwrap();
        assert!(matches!(
            Paths::open(&fixture.0, uid),
            Err(DetachedImportError::OwnerRequired)
        ));
        fs::remove_file(fixture.0.join("hard")).unwrap();
        let sidecar = fixture.0.join("archive.sqlite-wal");
        symlink(fixture.0.join("not-created"), &sidecar).unwrap();
        assert!(matches!(
            Paths::open(&fixture.0, uid),
            Err(DetachedImportError::OwnerRequired)
        ));
        fs::remove_file(sidecar).unwrap();

        let mut owner = fixture.owner();
        let original = fixture.0.join("original");
        fs::rename(&db_path, &original).unwrap();
        fs::copy(&original, &db_path).unwrap();
        assert_eq!(
            owner.commit_browser(INSTANCE, &packet()),
            Err(DetachedImportError::OwnerRequired)
        );
        fs::rename(original, db_path).unwrap();
        assert_eq!(fixture.state(), (0, 0));
    }

    const CRASH_TEST: &str = "import_writer::isolated_owner::tests::owner_crash_child";
    const CRASH_PATH: &str = "MEMORY_TEST_ISOLATED_OWNER_FIXTURE";
    const CRASH_POINT: &str = "MEMORY_TEST_ISOLATED_OWNER_CRASH_POINT";
    const MARKER: &str = "armed";
    const BIG_TEXT_REPEATS: usize = 110_000;

    #[test]
    fn killed_owner_rolls_back_before_commit_and_can_replay_after_lost_ack() {
        use std::{
            os::unix::process::ExitStatusExt,
            process::{Child, Command},
            time::Instant,
        };
        struct KillOnDrop(Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        for point in ["before", "after"] {
            let fixture = Fixture::new();
            let mut child = KillOnDrop(
                Command::new(std::env::current_exe().unwrap())
                    .args(["--ignored", "--exact", CRASH_TEST])
                    .env(CRASH_PATH, &fixture.0)
                    .env(CRASH_POINT, point)
                    .spawn()
                    .unwrap(),
            );
            let limit = Instant::now() + Duration::from_secs(10);
            while !fixture.0.join(MARKER).is_file() {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "writer exited before {point} marker"
                );
                assert!(
                    Instant::now() < limit,
                    "writer did not reach {point} marker"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(matches!(
                Paths::open(&fixture.0, geteuid().as_raw()),
                Err(DetachedImportError::Busy)
            ));
            let count = usize::from(point == "after");
            assert!(
                fs::metadata(fixture.0.join("archive.sqlite-wal"))
                    .unwrap()
                    .len()
                    > 32
            );
            assert_eq!(fixture.state().0, count);
            child.0.kill().unwrap();
            assert_eq!(child.0.wait().unwrap().signal(), Some(9));

            assert_eq!(fixture.state().0, count);
            let mut owner = fixture.owner();
            assert_eq!(
                owner
                    .db
                    .query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                "ok"
            );
            assert!(
                !owner
                    .db
                    .prepare("PRAGMA foreign_key_check")
                    .unwrap()
                    .exists([])
                    .unwrap()
            );
            let receipt = owner.commit_browser(INSTANCE, &big_packet()).unwrap();
            assert_eq!((receipt.created, receipt.unchanged), (1 - count, count));
            assert_eq!(fixture.state().0, 1);
        }
    }

    fn big_packet() -> [Value; 1] {
        let mut record = packet().remove(0);
        record["messages"][0]["text"] = json!("synthetic browser text ".repeat(BIG_TEXT_REPEATS));
        [record]
    }

    #[test]
    #[ignore = "only launched on a controlled private fixture by owner SIGKILL test"]
    fn owner_crash_child() {
        let dir = PathBuf::from(std::env::var_os(CRASH_PATH).unwrap());
        assert_eq!(dir.canonicalize().unwrap(), dir);
        assert_eq!(
            dir.parent().unwrap(),
            test_fixture_parent(Path::new(env!("CARGO_MANIFEST_DIR")))
        );
        assert!(
            dir.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".isolated-owner-test-")
        );
        // The parent owns fixture cleanup, including after SIGKILL.
        let uid = geteuid().as_raw();
        let mut owner = IsolatedOwner::open_owned(&dir, uid, uid.wrapping_add(1)).unwrap();
        owner
            .db
            .execute_batch(
                "PRAGMA cache_size=8; PRAGMA cache_spill=ON; PRAGMA wal_autocheckpoint=0;",
            )
            .unwrap();
        let pause = || {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(MARKER))
                .unwrap();
            std::thread::sleep(Duration::from_secs(20));
            panic!("owner was not killed");
        };
        match std::env::var(CRASH_POINT).unwrap().as_str() {
            "before" => {
                let _ = owner.commit_browser_checked(INSTANCE, &big_packet(), pause);
            }
            "after" => {
                assert_eq!(
                    owner
                        .commit_browser(INSTANCE, &big_packet())
                        .unwrap()
                        .created,
                    1
                );
                pause();
            }
            _ => panic!("unknown controlled crash point"),
        }
    }

    #[test]
    #[ignore = "requires filesystem AF_UNIX bind/connect; restricted execution sandbox denies socket()"]
    fn listener_denies_actual_same_uid_before_processing() {
        use std::io::{Read, Write};
        let fixture = Fixture::new();
        let mut owner = fixture.owner();
        let runtime = Fixture::new();
        fs::set_permissions(&runtime.0, fs::Permissions::from_mode(0o711)).unwrap();
        let name = runtime.0.join("s");
        let listener = BrowserWriterListener::bind(&owner, &name).unwrap();
        assert!(BrowserWriterListener::bind(&owner, &name).is_err());
        let mut peer = UnixStream::connect(&name).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        peer.write_all(&1_u32.to_be_bytes()).unwrap();
        listener.serve_once(&mut owner).unwrap();
        let result = peer.read(&mut [0; 1]);
        assert!(
            matches!(result, Ok(0))
                || result.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset)
        );
        assert_eq!(fixture.state(), (0, 0));
        drop(listener);
        assert!(!name.exists());
    }

    #[test]
    fn preflight_checks_without_binding_or_changing_archive_rows() {
        let fixture = Fixture::new();
        let runtime = Fixture::new();
        fs::set_permissions(&runtime.0, fs::Permissions::from_mode(0o711)).unwrap();
        let socket = runtime.0.join("s");
        let uid = geteuid().as_raw();
        assert_eq!(
            IsolatedOwner::check_preprovisioned(&fixture.0, &socket, uid),
            Err(DetachedImportError::OwnerRequired)
        );
        IsolatedOwner::check_layout(&fixture.0, &socket, uid).unwrap();
        assert!(!socket.exists());
        assert_eq!(fixture.state(), (0, 0));
        fs::write(&socket, b"preexisting sentinel").unwrap();
        assert_eq!(
            IsolatedOwner::check_layout(&fixture.0, &socket, uid),
            Err(DetachedImportError::OwnerRequired)
        );
        assert_eq!(fs::read(&socket).unwrap(), b"preexisting sentinel");
        fs::remove_file(&socket).unwrap();

        let db = Connection::open(fixture.0.join(DB)).unwrap();
        db.execute("DELETE FROM settings WHERE key='archive_instance_id'", [])
            .unwrap();
        assert_eq!(
            IsolatedOwner::check_layout(&fixture.0, &socket, uid),
            Err(DetachedImportError::UnsupportedArchive)
        );
        assert!(!socket.exists());
    }

    #[test]
    fn browser_service_startup_rejects_bound_and_missing_identity_before_admission() {
        let uid = geteuid().as_raw();
        let peer_uid = uid.wrapping_add(1);

        let eligible = Fixture::new();
        assert!(matches!(
            IsolatedOwner::open_browser_service(&eligible.0, uid),
            Err(DetachedImportError::OwnerRequired)
        ));
        let owner = IsolatedOwner::open_browser_service_owned(&eligible.0, uid, peer_uid).unwrap();
        assert_eq!(owner.describe_archive().unwrap(), INSTANCE);
        assert_eq!(eligible.state(), (0, 0));

        for (statement, expected) in [
            (
                "INSERT INTO settings VALUES ('notebook_id', '\"synthetic-notebook\"')",
                DetachedImportError::UnsupportedState,
            ),
            (
                "DELETE FROM settings WHERE key='archive_instance_id'",
                DetachedImportError::UnsupportedArchive,
            ),
        ] {
            let fixture = Fixture::new();
            let db = Connection::open(fixture.0.join(DB)).unwrap();
            db.execute(statement, []).unwrap();
            drop(db);
            assert!(matches!(
                IsolatedOwner::open_browser_service_owned(&fixture.0, uid, peer_uid),
                Err(error) if error == expected
            ));
            assert_eq!(fixture.state(), (0, 0));
        }
    }

    #[test]
    fn socketpair_transport_denies_kernel_verified_same_uid_before_processing() {
        use std::io::{Read, Write};
        let fixture = Fixture::new();
        let mut owner = fixture.owner();
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        peer.write_all(&1_u32.to_be_bytes()).unwrap();
        transport::serve_peer(&mut owner, server);
        let result = peer.read(&mut [0; 1]);
        assert!(
            matches!(result, Ok(0))
                || result.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
        );
        assert_eq!(fixture.state(), (0, 0));
    }

    #[test]
    fn lookup_wire_is_bound_read_only_and_cannot_be_combined_with_capture() {
        use std::{
            io::{Read, Write},
            net::Shutdown,
        };
        let fixture = Fixture::new();
        let mut owner = fixture.owner();
        let changes = owner.db.total_changes();
        for (data, answer) in [
            (
                json!({"version":1,"op":"identity"}),
                json!({"status":"ok","version":1,"archive_instance_id":INSTANCE}),
            ),
            (
                json!({"version":1,"op":"check","archive_instance_id":INSTANCE}),
                json!({"status":"ok","version":1,"archive_instance_id":INSTANCE}),
            ),
            (
                json!({"version":1,"op":"check","archive_instance_id":OTHER}),
                json!({"version":1,"error":"archive_changed"}),
            ),
            (
                json!({"version":1,"op":"check","archive_instance_id":"bad"}),
                json!({"version":1,"error":"invalid_request"}),
            ),
            (
                json!({"version":1,"op":"identity","archive_instance_id":INSTANCE,"conversations":packet()}),
                json!({"version":1,"error":"invalid_request"}),
            ),
        ] {
            let (server, mut client) = UnixStream::pair().unwrap();
            let payload = serde_json::to_vec(&data).unwrap();
            client
                .write_all(&(payload.len() as u32).to_be_bytes())
                .unwrap();
            client.write_all(&payload).unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            transport::serve_authenticated(server, &mut owner).unwrap();
            let mut length = [0_u8; 4];
            client.read_exact(&mut length).unwrap();
            let mut encoded = vec![0; u32::from_be_bytes(length) as usize];
            client.read_exact(&mut encoded).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&encoded).unwrap(), answer);
        }
        assert_eq!(fixture.state(), (0, 0));
        assert_eq!(owner.db.total_changes(), changes);
    }

    #[test]
    fn reviewed_mcp_scope_is_checked_again_on_every_read() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let raw = owner.read_mcp_local_status(INSTANCE).unwrap().unwrap();
        let payload: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(payload["notebook_configured"], false);
        assert_eq!(payload["messages"], 0);
        assert_eq!(
            owner.read_mcp_local_status(OTHER).unwrap().unwrap_err(),
            "archive_changed"
        );
        owner
            .db
            .execute(
                "INSERT INTO settings VALUES ('notebook_id', ?1)",
                [r#""synthetic-provider""#],
            )
            .unwrap();
        assert!(matches!(
            owner.read_mcp_local_status(INSTANCE),
            Err(DetachedImportError::UnsupportedState)
        ));
        owner
            .db
            .execute("DELETE FROM settings WHERE key='notebook_id'", [])
            .unwrap();
        owner
            .db
            .execute(
                "INSERT INTO settings VALUES ('cold_archive_plan', ?1)",
                [r#"{"held":true}"#],
            )
            .unwrap();
        assert_eq!(
            owner.read_mcp_local_status(INSTANCE).unwrap().unwrap_err(),
            "projection_unsupported"
        );
        assert_eq!(fixture.state(), (0, 0));
    }

    #[test]
    fn protected_projections_are_correlated_canonical_and_read_only() {
        use std::{
            io::{Read, Write},
            net::Shutdown,
        };
        let fixture = Fixture::new();
        let mut owner = fixture.owner();
        owner.commit_browser(INSTANCE, &packet()[..1]).unwrap();
        let id: String = owner
            .db
            .query_row("SELECT id FROM conversations", [], |r| r.get(0))
            .unwrap();
        let changes = owner.db.total_changes();
        for (data, operation, key, error) in [
            (
                json!({"version":1,"op":"status","archive_instance_id":INSTANCE}),
                Some("status"),
                None,
                None,
            ),
            (
                json!({"version":1,"op":"show","archive_instance_id":INSTANCE,"chat_id":id}),
                Some("show"),
                Some(id.as_str()),
                None,
            ),
            (
                json!({"version":1,"op":"status","archive_instance_id":OTHER}),
                None,
                None,
                Some("archive_changed"),
            ),
            (
                json!({"version":1,"op":"show","archive_instance_id":OTHER,"chat_id":id}),
                None,
                None,
                Some("archive_changed"),
            ),
            (
                json!({"version":1,"op":"show","archive_instance_id":INSTANCE,"chat_id":"missing"}),
                None,
                None,
                Some("chat_missing"),
            ),
        ] {
            let (server, mut client) = UnixStream::pair().unwrap();
            let payload = serde_json::to_vec(&data).unwrap();
            client
                .write_all(&(payload.len() as u32).to_be_bytes())
                .unwrap();
            client.write_all(&payload).unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            transport::serve_authenticated(server, &mut owner).unwrap();
            let mut len = [0_u8; 4];
            client.read_exact(&mut len).unwrap();
            let mut encoded = vec![0; u32::from_be_bytes(len) as usize];
            client.read_exact(&mut encoded).unwrap();
            let answer: Value = serde_json::from_slice(&encoded).unwrap();
            if let Some(code) = error {
                assert_eq!(answer, json!({"version":1,"error":code}));
            } else {
                assert_eq!(answer["archive_instance_id"], INSTANCE);
                assert_eq!(answer["projection"], operation.unwrap());
                assert_eq!(answer.get("chat_id").and_then(Value::as_str), key);
                let expected = read_snapshot(&owner.paths, |tx, _| match key {
                    Some(id) => crate::show::live_show_pretty(tx, id),
                    None => crate::archive_status::cli_pretty(tx, true),
                })
                .unwrap()
                .unwrap();
                assert_eq!(answer["payload"].as_str().unwrap().as_bytes(), expected);
            }
        }
        assert_eq!(owner.db.total_changes(), changes);
        assert_eq!(fixture.state().0, 1);
    }

    #[test]
    fn bound_read_service_reuses_native_client_and_denies_all_write_routes() {
        use crate::isolated_service_read::{Kind, test_exchange};
        use std::{
            io::{Read, Write},
            net::Shutdown,
        };
        let fixture = Fixture::new();
        let mut seed = fixture.owner();
        seed.commit_browser(INSTANCE, &packet()[..1]).unwrap();
        let id: String = seed
            .db
            .query_row("SELECT id FROM conversations", [], |r| r.get(0))
            .unwrap();
        seed.db
            .execute(
                "INSERT INTO settings VALUES ('notebook_id','\"synthetic-bound\"')",
                [],
            )
            .unwrap();
        seed.db
            .execute("INSERT INTO settings VALUES ('tui_auto_sync','false')", [])
            .unwrap();
        drop(seed);
        let uid = geteuid().as_raw();
        let peer = uid.wrapping_add(1);
        assert!(matches!(
            IsolatedOwner::open_browser_service_owned(&fixture.0, uid, peer),
            Err(DetachedImportError::UnsupportedState)
        ));
        assert!(matches!(
            IsolatedOwner::open_bound_read_owned(&fixture.0, uid, peer, OTHER),
            Err(DetachedImportError::UnsupportedArchive)
        ));
        let keeper = Connection::open(fixture.0.join(DB)).unwrap();
        keeper
            .execute_batch("PRAGMA wal_autocheckpoint=0; BEGIN; SELECT * FROM settings; COMMIT;")
            .unwrap();
        let mut owner =
            IsolatedOwner::open_bound_read_owned(&fixture.0, uid, peer, INSTANCE).unwrap();
        assert!(owner.db.is_readonly(rusqlite::DatabaseName::Main).unwrap());
        assert!(owner.db.execute("DELETE FROM conversations", []).is_err());
        assert!(matches!(
            Paths::open(&fixture.0, uid),
            Err(DetachedImportError::Busy)
        ));
        let state = fixture.state();

        // Real client framing and shipping owner dispatch. Only the admission
        // of the private same-UID test socketpair is simulated.
        let call = |owner: &mut IsolatedOwner, instance: &str, kind: Kind<'_>| {
            let (server, client) = UnixStream::pair().unwrap();
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| transport::serve_authenticated(server, owner));
                let reply = test_exchange(client, instance, kind);
                worker.join().unwrap().unwrap();
                reply
            })
        };
        let raw = call(&mut owner, INSTANCE, Kind::ConversationMetadata(&id)).unwrap();
        let metadata: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(metadata["id"], id);
        // Existing sidecars are held by a fixture-only connection; compare
        // all three files after a warm read, while the WAL remains open.
        let fingerprint = || {
            ["archive.sqlite", "archive.sqlite-wal", "archive.sqlite-shm"]
                .map(|name| fs::read(fixture.0.join(name)).unwrap())
        };
        let before = fingerprint();
        assert_eq!(
            call(&mut owner, INSTANCE, Kind::ConversationMetadata(&id)).unwrap(),
            raw
        );
        let show: Value =
            serde_json::from_str(&call(&mut owner, INSTANCE, Kind::Show(&id)).unwrap()).unwrap();
        assert!(show["messages"].is_array());
        let mut projected = show.clone();
        projected.as_object_mut().unwrap().remove("messages");
        projected
            .as_object_mut()
            .unwrap()
            .remove("snapshot_conflicts");
        assert_eq!(projected, metadata);
        if let Some(python) = std::env::var_os("MEMORY_METADATA_ORACLE_PYTHON") {
            let result = std::process::Command::new(python)
                .args(["-c", "import json,sqlite3,sys; from pathlib import Path; from ai_memory.store import Store; s=Store.__new__(Store); s.connection=sqlite3.connect(Path(sys.argv[1]).as_uri()+'?mode=ro',uri=True); s.connection.row_factory=sqlite3.Row; print(json.dumps(s.conversation_metadata(sys.argv[2]))); s.connection.close()"])
                .arg(fixture.0.join(DB)).arg(&id)
                .env("PYTHONPATH", Path::new(env!("CARGO_MANIFEST_DIR")).join("../src"))
                .env("PYTHONDONTWRITEBYTECODE","1").output().unwrap();
            assert!(result.status.success(), "{:?}", result.stderr);
            assert_eq!(
                serde_json::from_slice::<Value>(&result.stdout).unwrap(),
                metadata
            );
            eprintln!("BOUND_STORE_METADATA_PARITY_PASS");
        }
        assert_eq!(
            call(&mut owner, OTHER, Kind::ConversationMetadata(&id)),
            Err("archive_changed")
        );
        assert_eq!(
            call(&mut owner, INSTANCE, Kind::ConversationMetadata("missing")),
            Err("chat_missing")
        );
        assert_eq!(
            call(&mut owner, INSTANCE, Kind::Status),
            Err("isolated_writer_unavailable")
        );
        assert_eq!(
            call(&mut owner, INSTANCE, Kind::McpLocalStatus),
            Err("isolated_writer_unavailable")
        );
        let raw_call = |owner: &mut IsolatedOwner, request: Value| {
            let (server, mut client) = UnixStream::pair().unwrap();
            let payload = serde_json::to_vec(&request).unwrap();
            client
                .write_all(&(payload.len() as u32).to_be_bytes())
                .unwrap();
            client.write_all(&payload).unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            transport::serve_authenticated(server, owner).unwrap();
            let mut size = [0; 4];
            client.read_exact(&mut size).unwrap();
            let mut reply = vec![0; u32::from_be_bytes(size) as usize];
            client.read_exact(&mut reply).unwrap();
            serde_json::from_slice::<Value>(&reply).unwrap()
        };
        for request in [
            json!({"version":1,"op":"identity"}),
            json!({"version":1,"op":"check","archive_instance_id":INSTANCE}),
            json!({"version":1,"archive_instance_id":INSTANCE,"conversations":packet()}),
        ] {
            assert_eq!(
                raw_call(&mut owner, request),
                json!({"version":1,"error":"unsupported_state"})
            );
        }
        assert_eq!(fixture.state(), state);
        assert_eq!(fingerprint(), before);
        eprintln!("BOUND_READ_DB_WAL_SHM_UNCHANGED");
        keeper
            .execute(
                "UPDATE settings SET value='true' WHERE key='tui_auto_sync'",
                [],
            )
            .unwrap();
        let after_change = fingerprint();
        assert_eq!(
            call(&mut owner, INSTANCE, Kind::ConversationMetadata(&id)),
            Err("isolated_writer_unavailable")
        );
        // SQLite can update SHM read marks when an external writer advances
        // the WAL; durable DB and WAL bytes must remain unchanged.
        let refused = fingerprint();
        assert_eq!(refused[0], after_change[0]);
        assert_eq!(refused[1], after_change[1]);
        keeper
            .execute(
                "UPDATE settings SET value='false' WHERE key='tui_auto_sync'",
                [],
            )
            .unwrap();
        keeper
            .execute(
                "UPDATE settings SET value='\"different-notebook\"' WHERE key='notebook_id'",
                [],
            )
            .unwrap();
        let after_change = fingerprint();
        assert_eq!(
            call(&mut owner, INSTANCE, Kind::Show(&id)),
            Err("isolated_writer_unavailable")
        );
        let refused = fingerprint();
        assert_eq!(refused[0], after_change[0]);
        assert_eq!(refused[1], after_change[1]);
        keeper
            .execute(
                "UPDATE settings SET value='\"synthetic-bound\"' WHERE key='notebook_id'",
                [],
            )
            .unwrap();
        assert_eq!(
            call(&mut owner, INSTANCE, Kind::ConversationMetadata(&id)).unwrap(),
            raw
        );
        keeper.execute("INSERT INTO settings VALUES ('notebook_login_profile','\"synthetic-other-profile\"')", []).unwrap();
        let after_change = fingerprint();
        assert_eq!(
            call(&mut owner, INSTANCE, Kind::ConversationMetadata(&id)),
            Err("isolated_writer_unavailable")
        );
        let refused = fingerprint();
        assert_eq!(refused[0], after_change[0]);
        assert_eq!(refused[1], after_change[1]);
        assert_eq!(fixture.state(), state);
        drop(owner);
        drop(keeper);
    }

    #[test]
    fn protected_metadata_matches_store_without_reading_messages() {
        use std::{
            io::{Read, Write},
            net::Shutdown,
        };
        let fixture = Fixture::new();
        let mut owner = fixture.owner();
        owner.commit_browser(INSTANCE, &packet()[..1]).unwrap();
        let id: String = owner
            .db
            .query_row("SELECT id FROM conversations", [], |r| r.get(0))
            .unwrap();
        let mut expected = read_snapshot(&owner.paths, |tx, _| crate::show::live_show(tx, &id))
            .unwrap()
            .unwrap();
        expected.as_object_mut().unwrap().remove("messages");
        expected
            .as_object_mut()
            .unwrap()
            .remove("snapshot_conflicts");
        if let Some(python) = std::env::var_os("MEMORY_METADATA_ORACLE_PYTHON") {
            let output = std::process::Command::new(python)
                .args(["-c", "import json,sqlite3,sys; from pathlib import Path; from ai_memory.store import Store; s=Store.__new__(Store); s.connection=sqlite3.connect(Path(sys.argv[1]).as_uri()+'?mode=ro',uri=True); s.connection.row_factory=sqlite3.Row; print(json.dumps(s.conversation_metadata(sys.argv[2]))); s.connection.close()"])
                .arg(fixture.0.join(DB)).arg(&id)
                .env("PYTHONPATH", Path::new(env!("CARGO_MANIFEST_DIR")).join("../src"))
                .env("PYTHONDONTWRITEBYTECODE", "1").output().unwrap();
            assert!(
                output.status.success(),
                "Python metadata oracle failed: {:?}",
                output.stderr
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                expected
            );
            eprintln!("STORE_METADATA_ORACLE_PASS");
        }
        owner
            .db
            .execute("UPDATE messages SET text=x'ff'", [])
            .unwrap();
        assert!(
            read_snapshot(&owner.paths, |tx, _| crate::show::live_show(tx, &id))
                .unwrap()
                .is_err()
        );
        let changes = owner.db.total_changes();
        let exchange = |owner: &mut IsolatedOwner, data: Value| {
            let (server, mut client) = UnixStream::pair().unwrap();
            let payload = serde_json::to_vec(&data).unwrap();
            client
                .write_all(&(payload.len() as u32).to_be_bytes())
                .unwrap();
            client.write_all(&payload).unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            transport::serve_authenticated(server, owner).unwrap();
            let mut len = [0_u8; 4];
            client.read_exact(&mut len).unwrap();
            let mut encoded = vec![0; u32::from_be_bytes(len) as usize];
            client.read_exact(&mut encoded).unwrap();
            serde_json::from_slice::<Value>(&encoded).unwrap()
        };
        let request = |instance: &str, chat: &str| json!({"version":1,"op":"conversation_metadata","archive_instance_id":instance,"chat_id":chat});
        let answer = exchange(&mut owner, request(INSTANCE, &id));
        assert_eq!(answer["archive_instance_id"], INSTANCE);
        assert_eq!(answer["projection"], "conversation_metadata");
        assert_eq!(answer["chat_id"], id);
        let parsed: Value = serde_json::from_str(answer["payload"].as_str().unwrap()).unwrap();
        assert_eq!(parsed, expected);
        assert!(parsed.get("messages").is_none());
        assert_eq!(exchange(&mut owner, request(INSTANCE, &id)), answer);
        for (archive, chat, error) in [
            (OTHER, id.as_str(), "archive_changed"),
            (INSTANCE, "missing", "chat_missing"),
            (INSTANCE, "", "invalid_request"),
        ] {
            assert_eq!(
                exchange(&mut owner, request(archive, chat)),
                json!({"version":1,"error":error})
            );
        }
        assert_eq!(owner.db.total_changes(), changes);
        owner
            .db
            .execute("UPDATE conversations SET models='not-json'", [])
            .unwrap();
        assert_eq!(
            exchange(&mut owner, request(INSTANCE, &id)),
            json!({"version":1,"error":"projection_unsupported"})
        );
        owner
            .db
            .execute(
                "UPDATE conversations SET models='[]',title=printf('%.*c',1048577,'x')",
                [],
            )
            .unwrap();
        assert_eq!(
            exchange(&mut owner, request(INSTANCE, &id)),
            json!({"version":1,"error":"projection_too_large"})
        );
        owner
            .db
            .execute(
                "INSERT INTO settings VALUES ('notebook_id','\"synthetic-bound\"')",
                [],
            )
            .unwrap();
        assert_eq!(
            exchange(&mut owner, request(INSTANCE, &id)),
            json!({"version":1,"error":"unsupported_state"})
        );
    }

    #[test]
    fn framed_transport_commits_exact_packet_never_applies_bad_or_trailing_data() {
        use std::{
            io::{Read, Write},
            net::Shutdown,
        };
        let fixture = Fixture::new();
        let mut owner = fixture.owner();
        let message =
            json!({"version":1, "archive_instance_id":INSTANCE, "conversations":packet()});
        let payload = serde_json::to_vec(&message).unwrap();
        for case in ["oversized", "trailing", "unknown", "valid", "replay"] {
            let malformed = [br#"{"unexpected":true,"#.as_slice(), &payload[1..]].concat();
            let content = if case == "unknown" {
                &malformed
            } else {
                &payload
            };
            let (server, mut client) = UnixStream::pair().unwrap();
            let response = std::thread::scope(|scope| {
                let worker = scope.spawn(|| transport::serve_authenticated(server, &mut owner));
                let size = if case == "oversized" {
                    MAX_PACKET + 1
                } else {
                    content.len()
                };
                client.write_all(&(size as u32).to_be_bytes()).unwrap();
                if case != "oversized" {
                    client.write_all(content).unwrap();
                }
                if case == "trailing" {
                    client.write_all(b"x").unwrap();
                }
                client.shutdown(Shutdown::Write).unwrap();
                let mut length = [0_u8; 4];
                client.read_exact(&mut length).unwrap();
                let mut answer = vec![0; u32::from_be_bytes(length) as usize];
                client.read_exact(&mut answer).unwrap();
                worker.join().unwrap().unwrap();
                serde_json::from_slice::<Value>(&answer).unwrap()
            });
            match case {
                "valid" => {
                    assert_eq!(response["archive_instance_id"], INSTANCE);
                    assert_eq!(response["receipt"]["created"], 2);
                    assert_eq!(fixture.state().0, 2);
                }
                "replay" => {
                    assert_eq!(response["receipt"]["unchanged"], 2);
                    assert_eq!(fixture.state().0, 2);
                }
                _ => {
                    assert_eq!(response["error"], "invalid_request");
                    assert_eq!(fixture.state(), (0, 0));
                }
            }
        }
        super::super::synthetic_wal_tests::assert_python_parity(&owner.db);
    }

    #[test]
    #[ignore = "requires MEMORY_WRITER_ORACLE_PYTHON with Memory runtime dependencies"]
    fn real_python_client_crosses_process_boundary_to_rust_wal_writer() {
        use std::{
            os::fd::OwnedFd,
            process::{Command, Stdio},
        };
        let fixture = Fixture::new();
        let mut owner = fixture.owner();
        let (server, client) = UnixStream::pair().unwrap();
        let client: OwnedFd = client.into();
        let interpreter = std::env::var_os("MEMORY_WRITER_ORACLE_PYTHON")
            .expect("set MEMORY_WRITER_ORACLE_PYTHON");
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("src");
        let child = Command::new(interpreter)
            .arg("-c")
            .arg(
                r#"
import json, os, socket, sys
from pathlib import Path
from ai_memory.isolated_browser_writer import save_browser_packet
from ai_memory import isolated_browser_writer as client

# Use the already-connected socketpair inherited on stdin; only the
# deployment UID check is bypassed in this cross-process synthetic test.
peer = socket.socket(fileno=os.dup(0))
class Connected:
    def __enter__(self): return self
    def __exit__(self, *args): peer.close()
    def __getattr__(self, name): return getattr(peer, name)
    def connect(self, path): assert path == "/synthetic/already-connected"
client.socket.socket = lambda *_: Connected()
client._verified_peer = lambda _, uid: uid == 1234
packet = {"archive_instance_id":sys.argv[1], "adapter":"chatgpt-web", "source":"browser",
          "conversations":[{"externalId":"fixture","title":"Монгол 🦀",
                            "messages":[{"id":"one","role":"user","content":"Synthetic"}]}]}
print(json.dumps(save_browser_packet(Path("/synthetic/already-connected"), 1234, packet)))
"#,
            )
            .arg(INSTANCE)
            .env("PYTHONPATH", source)
            .stdin(Stdio::from(client))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        transport::serve_authenticated(server, &mut owner).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({
                "conversations": 1, "created": 1, "updated": 0, "unchanged": 0,
            })
        );
        let title: String = owner
            .db
            .query_row("SELECT title FROM conversations", [], |row| row.get(0))
            .unwrap();
        assert_eq!(title, "Монгол 🦀");
        assert_eq!(fixture.state(), (1, 1));
    }
}
