//! No installed dispatch yet: a one-shot independently authenticated SDK
//! cannot prove continuity with the adapter that returned strict inventory.
use super::{
    Claim, claim_with, notebook_digest, read_request, settle_body_with, unbound, valid_id,
};
use crate::register_upload_wire::register_first_claim;
use memory_rust_catalog::{
    sync_registered_completion::TrackedCompletionScope,
    tracked_sdk_upload::{InventoryWitness, Outcome as Transfer, ResidentReady, ResidentUpload},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Instant};

const MAX_SNAPSHOT: usize = 128 * 1024 * 1024;

/// Evidence from the existing authoritative approval gateway, not merely
/// a digest provided by the caller of an arbitrary new CLI flag. The future
/// resident worker must match the exact strict listing under its own active
/// session, keep that session through transfer, and never relaunch to recover.
pub(crate) struct Approved<'a> {
    pub(crate) snapshot: &'a [u8],
    pub(crate) notebook_id: &'a str,
    pub(crate) archive_instance_json: &'a str,
    pub(crate) storage_path_json: Option<&'a str>,
    pub(crate) inventory: &'a [String],
    pub(crate) replacement:
        Option<&'a memory_rust_catalog::first_publication_baseline::ReplacementPrior>,
}

#[cfg(test)]
trait ResidentSdk {
    fn still_owns(&self, approval: &Approved<'_>) -> bool;
    fn upload(
        &self,
        approval: &Approved<'_>,
        title: &str,
        sha256: &str,
        grant: &mut dyn FnMut(&str) -> bool,
    ) -> Transfer;
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Declined,
    Confirmed(String),
    Held,
}

fn first_claim(fd: &str, approved: &Approved<'_>) -> Option<Claim> {
    let input: Claim = read_request(fd, "/memfd:memory-claim-markdown (deleted)")?;
    if input.version != 1
        || input.attempt_binding.is_some()
        || match approved.replacement {
            Some(old) => {
                old.segment != input.segment
                    || old.fresh_revision != input.revision
                    || old.fresh_job_id != input.job_id
                    || approved.inventory.len() != 1
                    || approved.inventory[0] != old.source_id
                    || serde_json::from_str::<Vec<String>>(&input.old_sources)
                        .ok()?
                        .as_slice()
                        != [old.source_id.as_str()]
            }
            None => input.old_sources != "[]",
        }
        || approved.inventory.len() >= 49
        || serde_json::from_str::<Vec<String>>(&input.prior_sources)
            .ok()
            .as_deref()
            != Some(approved.inventory)
        || !(1..=MAX_SNAPSHOT).contains(&approved.snapshot.len())
        || format!("{:x}", Sha256::digest(approved.snapshot)) != input.snapshot_sha256
    {
        return None;
    }
    Some(input)
}

fn epoch(database: &Connection) -> Option<i64> {
    database
        .query_row("PRAGMA main.data_version", [], |r| r.get(0))
        .ok()
}

fn exact_approval(
    tx: &Transaction<'_>,
    input: &Claim,
    approved: &Approved<'_>,
    expected: &str,
    expected_epoch: i64,
) -> Option<bool> {
    if epoch(tx)? != expected_epoch {
        return Some(false);
    }
    let setting = |key| {
        tx.query_row("SELECT value FROM main.settings WHERE key=?1", [key], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .ok()
    };
    if setting("archive_instance_id")?.as_deref() != Some(approved.archive_instance_json)
        || setting("storage_path")?.as_deref() != approved.storage_path_json
        || serde_json::from_str::<String>(&setting("notebook_id")??)
            .ok()
            .as_deref()
            != Some(approved.notebook_id)
        || notebook_digest(tx)? != input.notebook_sha256
        || !unbound(tx, input.job_id)?
        || approved.replacement.is_some_and(|old| {
            if expected == "pending" {
                !old.verify_unchanged(tx)
            } else {
                !old.verify_old(tx) || !old.matches_fresh(tx, &input.snapshot_sha256, &input.title)
            }
        })
    {
        return Some(false);
    }
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sync_jobs j
           JOIN main.outbound_revisions o ON o.segment_id=j.segment_id
            AND o.revision=j.revision
         WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
         AND j.stage=?5 AND j.old_source_ids=?9 AND o.masking_policy=?6
         AND o.sha256=?7 AND o.snapshot=?8)",
        params![
            input.job_id,
            input.segment,
            input.revision,
            input.title,
            expected,
            input.masking_policy,
            input.snapshot_sha256,
            approved.snapshot,
            if expected == "pending" {
                "[]"
            } else {
                input.old_sources.as_str()
            }
        ],
        |r| r.get::<_, bool>(0),
    )
    .ok()
}

pub(crate) enum FirstOutcome {
    /// No claim was committed. This is not transport retry authority.
    Declined,
    /// No further provider writes permitted, including across restart.
    Held,
    /// Exact registered body receipt and the original authenticated child,
    /// still paused before indexed observation. Completion uses same database.
    Body {
        resident: ResidentReady,
        scope: TrackedCompletionScope,
    },
}

/// Execute the already-authorized first publication using the same PRIMARY
/// connection which recorded the pre-SDK epoch. The caller still owns fd0's
/// exact borrowed flock. Never substitute a newly opened SQLite connection.
pub(crate) fn run_on(
    database: &mut Connection,
    fd: &str,
    approved: Approved<'_>,
    owner_generation: i64,
    session: ResidentUpload,
    witness: InventoryWitness,
    deadline: Instant,
) -> FirstOutcome {
    let Some(input) = first_claim(fd, &approved) else {
        return FirstOutcome::Declined;
    };
    let Some(archive_instance_id) = serde_json::from_str::<String>(approved.archive_instance_json)
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return FirstOutcome::Declined;
    };
    let storage_path = match approved.storage_path_json {
        Some(json) => match serde_json::from_str::<Option<String>>(json) {
            Ok(value) => value,
            Err(_) => return FirstOutcome::Declined,
        },
        None => None,
    };
    if database.path().map(Path::new) != Some(&input.archive)
        || epoch(database) != Some(owner_generation)
        || !session.matches_inventory(
            &witness,
            approved.notebook_id,
            storage_path.as_deref(),
            approved.inventory,
        )
        || Instant::now() >= deadline
    {
        return FirstOutcome::Declined;
    }
    let check = |tx: &Transaction<'_>, stage| {
        exact_approval(tx, &input, &approved, stage, owner_generation)
    };
    match claim_with(Some(database), &input, |tx| check(tx, "pending")) {
        Some("committed") => (),
        Some("conflict") => return FirstOutcome::Declined,
        _ => return FirstOutcome::Held,
    }
    let mut recorded = None;
    let transport = session.upload_for_readiness(
        witness,
        &input.title,
        approved.snapshot,
        &input.snapshot_sha256,
        deadline,
        |source| {
            if !valid_id(source) {
                return false;
            }
            if register_first_claim(database, &input, source, |tx| check(tx, "uploading"))
                != Some("committed")
            {
                return false;
            }
            recorded = Some(source.to_owned());
            true
        },
    );
    let Some(source) = recorded else {
        return FirstOutcome::Held;
    };
    let resident = match transport {
        Ok(resident) if resident.source_id() == source => resident,
        _ => {
            let _ = settle_body_with(
                Some(database),
                &input,
                &source,
                Some("UploadUncertain"),
                |tx| check(tx, "uploading"),
            );
            return FirstOutcome::Held;
        }
    };
    if settle_body_with(Some(database), &input, &source, None, |tx| {
        check(tx, "uploading")
    }) != Some("committed")
    {
        return FirstOutcome::Held;
    }
    FirstOutcome::Body {
        resident,
        scope: TrackedCompletionScope {
            job_id: input.job_id,
            segment: input.segment,
            revision: input.revision,
            title: input.title,
            snapshot_sha256: input.snapshot_sha256,
            notebook_id: approved.notebook_id.to_owned(),
            archive_instance_id,
            storage_path,
            owner_generation,
        },
    }
}

#[cfg(test)]
fn run(fd: &str, approved: &Approved<'_>, sdk: &impl ResidentSdk) -> Outcome {
    let Some(input) = first_claim(fd, approved) else {
        return Outcome::Declined;
    };
    if !sdk.still_owns(approved) {
        return Outcome::Declined;
    }
    let mut database = super::super::finish_cleanup_wire::open_scoped_owner(
        &input.archive,
        input.device,
        input.inode,
    )
    .unwrap();
    let generation = epoch(&database).unwrap();
    let exact_approval =
        |tx: &Transaction<'_>, stage| exact_approval(tx, &input, approved, stage, generation);
    match claim_with(Some(&mut database), &input, |tx| {
        exact_approval(tx, "pending")
    }) {
        Some("committed") => (),
        Some("conflict") => return Outcome::Declined,
        // Losing a claim receipt and failure before claim are deliberately
        // indistinguishable at this boundary. Never ask another owner to send.
        _ => return Outcome::Held,
    }
    if !sdk.still_owns(approved) {
        return Outcome::Held;
    }
    let mut seen = false;
    let mut committed = None;
    let mut granted = false;
    let mut repeated = false;
    let transfer = sdk.upload(
        approved,
        &input.title,
        &input.snapshot_sha256,
        &mut |source| {
            if std::mem::replace(&mut seen, true) {
                repeated = true;
                return false;
            }
            if !valid_id(source) || !sdk.still_owns(approved) {
                return false;
            }
            if register_first_claim(&mut database, &input, source, |tx| {
                exact_approval(tx, "uploading")
            }) == Some("committed")
            {
                committed = Some(source.to_string());
                granted = sdk.still_owns(approved);
                granted
            } else {
                false
            }
        },
    );
    let Some(source) = committed else {
        return Outcome::Held;
    };
    if !sdk.still_owns(approved) {
        return Outcome::Held;
    }
    if granted
        && !repeated
        && transfer
            == (Transfer::Confirmed {
                source_id: source.clone(),
            })
    {
        if settle_body_with(Some(&mut database), &input, &source, None, |tx| {
            exact_approval(tx, "uploading")
        }) == Some("committed")
        {
            return Outcome::Confirmed(source);
        }
    } else {
        // Keep the exact durable registration. Any recovery must observe
        // readiness/content, not stream another body or allocate another ID.
        let _ = settle_body_with(
            Some(&mut database),
            &input,
            &source,
            Some("UploadUncertain"),
            |tx| exact_approval(tx, "uploading"),
        );
    }
    Outcome::Held
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use rustix::{
        fs::{self as rx, FlockOperation, MemfdFlags, SealFlags},
        io::{FdFlags, fcntl_setfd},
    };
    use serde_json::json;
    use std::{
        cell::Cell,
        env, fs,
        fs::{File, OpenOptions},
        io::Write,
        os::fd::AsRawFd,
        os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        path::{Path, PathBuf},
        process::{Command, Stdio},
    };

    const DATA: &[u8] = b"synthetic approved resident bytes\n";
    const NOTEBOOK: &str = "notebook-1";
    const INSTANCE: &str = r#""0123456789abcdef0123456789abcdef""#;
    const SOURCE: &str = "source-distinct";
    const ROLE: &str = "AI_MEMORY_TEST_TRACKED_OWNER_MODE";

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let mut salt = [0; 16];
            use std::io::Read;
            File::open("/dev/urandom")
                .unwrap()
                .read_exact(&mut salt)
                .unwrap();
            let path =
                env::temp_dir().join(format!("memory-tracked-owner-{:x}", Sha256::digest(salt)));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn stage(db: &Connection) -> (String, Option<String>, Option<String>) {
        db.query_row(
            "SELECT stage,new_source_id,failure_phase FROM main.sync_jobs WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }

    struct FakeResident<'a> {
        archive: &'a Path,
        mode: &'a str,
        count: Cell<usize>,
    }
    impl ResidentSdk for FakeResident<'_> {
        fn still_owns(&self, approved: &Approved<'_>) -> bool {
            self.mode != "changed-session"
                && approved.inventory.is_empty()
                && approved.notebook_id == NOTEBOOK
        }
        fn upload(
            &self,
            approval: &Approved<'_>,
            title: &str,
            sha256: &str,
            grant: &mut dyn FnMut(&str) -> bool,
        ) -> Transfer {
            assert_eq!(approval.snapshot, DATA);
            assert_eq!(title, format!("SEG-001-r1-{}.md", &sha256[..16]));
            let observer = Connection::open(self.archive).unwrap();
            assert_eq!(stage(&observer), ("uploading".into(), None, None));
            if self.mode == "rebound-storage" {
                observer
                    .execute(
                        "INSERT INTO settings VALUES('storage_path','\"/changed\"')",
                        [],
                    )
                    .unwrap();
            }
            if self.mode == "aba-epoch" {
                observer
                    .execute(
                        "UPDATE main.settings SET value=?1 WHERE key='notebook_id'",
                        [json!("external-rebind").to_string()],
                    )
                    .unwrap();
                observer
                    .execute(
                        "UPDATE main.settings SET value=?1 WHERE key='notebook_id'",
                        [json!(NOTEBOOK).to_string()],
                    )
                    .unwrap();
            }
            if !grant(SOURCE) {
                assert!(matches!(
                    self.mode,
                    "reserved" | "rebound-storage" | "aba-epoch"
                ));
                assert_eq!(stage(&observer), ("uploading".into(), None, None));
                return Transfer::Unconfirmed {
                    source_id: Some(SOURCE.into()),
                };
            }
            let count: i64 = observer
                .query_row(
                    "SELECT count(*) FROM registered_sources WHERE source_id=?1",
                    [SOURCE],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
            assert_eq!(
                stage(&observer),
                ("uploading".into(), Some(SOURCE.into()), None)
            );
            self.count.set(self.count.get() + 1);
            if self.mode == "duplicate-registration" {
                assert!(!grant(SOURCE));
            }
            if self.mode == "lost-finalize" {
                Transfer::Unconfirmed {
                    source_id: Some(SOURCE.into()),
                }
            } else {
                Transfer::Confirmed {
                    source_id: SOURCE.into(),
                }
            }
        }
    }

    // This entry exists only in the Rust test harness, never installed CLI.
    #[test]
    fn owner_worker() {
        let Ok(mode) = env::var(ROLE) else {
            return;
        };
        let path = PathBuf::from(env::var_os("AI_MEMORY_TEST_TRACKED_ARCHIVE").unwrap());
        let fd = env::var("AI_MEMORY_TEST_TRACKED_FD").unwrap();
        if mode == "real-pinned-sdk" {
            let python = PathBuf::from(env::var_os("AI_MEMORY_TEST_RESIDENT_PYTHON").unwrap());
            let meta = path.metadata().unwrap();
            let mut db =
                crate::finish_cleanup_wire::open_scoped_owner(&path, meta.dev(), meta.ino())
                    .unwrap();
            let generation = epoch(&db).unwrap();
            let deadline = Instant::now() + std::time::Duration::from_secs(8);
            let session = ResidentUpload::open(&python, NOTEBOOK, None, deadline).unwrap();
            let (inventory, witness) = session.inventory();
            assert!(inventory.is_empty());
            let approved = Approved {
                snapshot: DATA,
                archive_instance_json: INSTANCE,
                storage_path_json: None,
                inventory: &[],
                replacement: None,
                notebook_id: NOTEBOOK,
            };
            let FirstOutcome::Body { resident, scope } = run_on(
                &mut db, &fd, approved, generation, session, witness, deadline,
            ) else {
                panic!(
                    "production borrowed owner did not settle the body: {:?}",
                    stage(&db)
                );
            };
            assert_eq!(scope.owner_generation, generation);
            assert_eq!(epoch(&db), Some(generation));
            let lock = File::from(rustix::io::dup(std::io::stdin()).unwrap());
            let completed = memory_rust_catalog::sync_registered_completion::complete_tracked(
                &mut db, &path, &lock, scope, resident, deadline,
            );
            assert!(
                completed.is_ok(),
                "same owner failed completion: {completed:?}"
            );
            assert_eq!(
                stage(&db),
                (
                    "done".into(),
                    Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into()),
                    None
                )
            );
            assert_eq!(epoch(&db), Some(generation));
            return;
        }
        let owner = FakeResident {
            archive: &path,
            mode: &mode,
            count: Cell::new(0),
        };
        let approved = Approved {
            snapshot: DATA,
            archive_instance_json: INSTANCE,
            storage_path_json: None,
            inventory: &[],
            replacement: None,
            notebook_id: NOTEBOOK,
        };
        let result = run(&fd, &approved, &owner);
        assert_eq!(
            result,
            match mode.as_str() {
                "success" => Outcome::Confirmed(SOURCE.into()),
                "changed-session" => Outcome::Declined,
                _ => Outcome::Held,
            }
        );
        assert_eq!(
            owner.count.get(),
            usize::from(matches!(
                mode.as_str(),
                "success" | "lost-finalize" | "duplicate-registration"
            ))
        );
        // Re-entry after granting or holding a claim must not invoke the SDK.
        if mode != "changed-session" {
            assert_eq!(run(&fd, &approved, &owner), Outcome::Declined);
            assert_eq!(
                owner.count.get(),
                usize::from(matches!(
                    mode.as_str(),
                    "success" | "lost-finalize" | "duplicate-registration"
                ))
            );
        }
    }

    #[test]
    fn native_first_publication_commits_before_body_and_never_replays_uncertain() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let mut modes = vec![
            "success",
            "lost-finalize",
            "reserved",
            "changed-session",
            "rebound-storage",
            "duplicate-registration",
            "aba-epoch",
        ];
        if env::var_os("AI_MEMORY_TEST_RESIDENT_PYTHON").is_some() {
            modes.push("real-pinned-sdk");
        }
        for mode in modes {
            let fixture = Fixture::new();
            let path = fixture.0.join("archive.sqlite");
            let db = Connection::open(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            db.execute_batch("PRAGMA journal_mode=WAL").unwrap();
            db.execute_batch(include_str!(
                "../../../../src/ai_memory/archive-schema-v1.sql"
            ))
            .unwrap();
            db.execute_batch(include_str!(
                "../../../../src/ai_memory/archive-schema-revisions.sql"
            ))
            .unwrap();
            db.execute_batch("PRAGMA user_version=3").unwrap();
            db.execute(
                "INSERT INTO settings VALUES('archive_instance_id',?1),('notebook_id',?2)",
                params![INSTANCE, json!(NOTEBOOK).to_string()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO segments(id,state,revision,created_at,content_hash)
                        VALUES('SEG-001','sealed',1,'synthetic','content')",
                [],
            )
            .unwrap();
            let sha = format!("{:x}", Sha256::digest(DATA));
            let title = format!("SEG-001-r1-{}.md", &sha[..16]);
            db.execute(
                "INSERT INTO outbound_revisions VALUES('SEG-001',1,3,?1,?2)",
                params![sha, DATA],
            )
            .unwrap();
            db.execute(
                "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(1,'SEG-001',1,?1)",
                [&title],
            )
            .unwrap();
            if mode == "reserved" {
                db.execute("INSERT INTO registered_sources VALUES(?1)", [SOURCE])
                    .unwrap();
            }
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path.with_extension("sqlite.sync.lock"))
                .unwrap();
            rx::flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
            let meta = path.metadata().unwrap();
            let mut claim_fd = File::from(
                rx::memfd_create(
                    "memory-claim-markdown",
                    MemfdFlags::ALLOW_SEALING | MemfdFlags::CLOEXEC,
                )
                .unwrap(),
            );
            let request = json!({
                "version":1, "archive":path,"device":meta.dev(),"inode":meta.ino(),
                "job_id":1,"segment":"SEG-001","revision":1,"title":title,
                "prior_sources":"[]","old_sources":"[]","snapshot_sha256":sha,
                "notebook_sha256":notebook_digest(&db).unwrap(),"masking_policy":3,
            });
            claim_fd.write_all(request.to_string().as_bytes()).unwrap();
            rx::fcntl_add_seals(
                &claim_fd,
                SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
            )
            .unwrap();
            fcntl_setfd(&claim_fd, FdFlags::empty()).unwrap();
            let result = Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "claim_markdown_wire::first_publication_tracked::tests::owner_worker",
                    "--nocapture",
                ])
                .env(ROLE, mode)
                .env("AI_MEMORY_TEST_TRACKED_ARCHIVE", &path)
                .env("AI_MEMORY_TEST_RESIDENT_ARCHIVE", &path)
                .env(
                    "AI_MEMORY_TEST_TRACKED_FD",
                    claim_fd.as_raw_fd().to_string(),
                )
                .stdin(Stdio::from(lock.try_clone().unwrap()))
                .output()
                .unwrap();
            assert!(
                result.status.success() && result.stdout.windows(13).any(|w| w == b"1 passed; 0 f"),
                "{mode}: {:?}\n{:?}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            let (state, registered, failure) = stage(&db);
            assert_eq!(
                (state.as_str(), registered.as_deref(), failure.as_deref()),
                match mode {
                    "success" => ("registered", Some(SOURCE), None),
                    "real-pinned-sdk" =>
                        ("done", Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"), None),
                    "lost-finalize" | "duplicate-registration" =>
                        ("processing", Some(SOURCE), Some("finalize_uncertain")),
                    "changed-session" => ("pending", None, None),
                    _ => ("uploading", None, None),
                },
                "mode: {mode}"
            );
        }
    }
}
