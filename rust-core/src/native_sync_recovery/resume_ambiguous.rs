//! Narrow journal transition for known-ID ambiguous Markdown recovery.
//! Include in the existing sync-clock writer, not as a new CLI or uploader.
//! A02 supplies an authenticated, session-pinned read-only inventory callback,
//! the existing owner_transaction and binding-aware atomic ready-link writer.
use rusqlite::{
    Connection, DatabaseName, OptionalExtension, Transaction, TransactionState, named_params,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const GUARD: &str = include_str!("resume_ambiguous_guard.sql");
const UPDATE: &str = include_str!("resume_ambiguous_update.sql");

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Session {
    pub issuer: String,
    pub subject: String,
    pub notebook: String,
    pub account_email: String,
}

#[derive(Debug)]
pub(super) struct Attempt<'a> {
    pub archive_instance: &'a str,
    pub job: i64,
    pub segment: &'a str,
    pub revision: i64,
    pub title: &'a str,
    pub source: &'a str,
    pub stage: &'a str,
    pub phase: Option<&'a str>,
    pub error: Option<&'a str>,
    pub attempts: i64,
    pub retry: f64,
    pub prior: &'a str,
    pub sha: &'a str,
    pub bytes: &'a [u8],
    pub adopted: bool,
}

// The synthetic in-process observer is only exercised by tests.
// Production consumes the sealed ResumeProof below.
#[cfg(test)]
pub(super) struct Source {
    pub id: String,
    pub title: String,
    pub ready: bool,
    pub bytes: Option<Vec<u8>>,
}

#[cfg(test)]
pub(super) struct Inventory {
    pub complete: bool,
    pub session: Session,
    pub sources: Vec<Source>,
}

// Non-cloneable, only minted by the read-only observation path. No transfer
// permission. An adapter must prove the authoritative session, not synthesize
// a subject from the mutable email/settings. Callbacks run outside SQLite.
pub(super) struct Observed<'a> {
    attempt: &'a Attempt<'a>,
    session: Session,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Held,
    Prepared,
    AlreadyPrepared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Error {
    Owner,
    Storage,
}

fn valid_id(value: &str) -> bool {
    let mut b = value.bytes();
    value.len() <= 128
        && b.next().is_some_and(|x| x.is_ascii_alphanumeric())
        && b.all(|x| x.is_ascii_alphanumeric() || matches!(x, b'-' | b'_'))
}
fn bounded(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}
fn session_valid(s: &Session) -> bool {
    s.issuer == "https://accounts.google.com"
        && bounded(&s.subject, 256)
        && valid_id(&s.notebook)
        && bounded(&s.account_email, 254)
        && s.account_email.contains('@')
}
fn eligible(a: &Attempt<'_>, now: f64) -> bool {
    let stage = match (a.stage, a.phase, a.adopted) {
        ("uploading" | "uncertain", None | Some("finalize_uncertain"), false) => true,
        ("processing", Some("finalize_uncertain"), _) => true,
        ("ready", None, true) | ("processing", Some("readiness"), true) => true,
        _ => false,
    };
    let Ok(prior) = serde_json::from_str::<Vec<String>>(a.prior) else {
        return false;
    };
    stage
        && a.job > 0
        && a.revision > 0
        && a.attempts >= 0
        && now.is_finite()
        && a.retry.is_finite()
        && a.retry >= 0.0
        && now >= a.retry
        && bounded(a.archive_instance, 256)
        && valid_id(a.source)
        && a.segment
            .strip_prefix("SEG-")
            .is_some_and(|n| (3..=20).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
        && prior.len() < 49
        && prior.iter().all(|id| valid_id(id) && id != a.source)
        && prior.iter().collect::<HashSet<_>>().len() == prior.len()
        && !a.bytes.is_empty()
        && std::str::from_utf8(a.bytes).is_ok()
        && format!("{:x}", Sha256::digest(a.bytes)) == a.sha
        && a.title == format!("{}-r{}-{}.md", a.segment, a.revision, &a.sha[..16])
}

/// Complete current inventory, unique globally valid IDs, one exact target
/// title/content and ready. An empty prebody registration is not enough.
/// The caller must authenticate this same session before and after its await.
#[cfg(test)]
pub(super) fn observe<'a>(
    db: &Connection,
    attempt: &'a Attempt<'a>,
    expected: &Session,
    now: f64,
    inventory: impl FnOnce(&Session, &str) -> Option<Inventory>,
) -> Result<Option<Observed<'a>>, Error> {
    if !db.is_autocommit() {
        return Err(Error::Owner);
    }
    if !eligible(attempt, now) || !session_valid(expected) {
        return Ok(None);
    }
    // Refuse legacy/unbound or stale attempts BEFORE the callback as well as
    // inside the later immediate owner transaction.
    if !guard(db, attempt, expected)? {
        return Ok(None);
    }
    let Some(result) = inventory(expected, attempt.source) else {
        return Ok(None);
    };
    if !result.complete || result.session != *expected || result.sources.len() > 50 {
        return Ok(None);
    }
    let mut ids = HashSet::new();
    let mut matches = false;
    for source in &result.sources {
        if !valid_id(&source.id) || !ids.insert(source.id.as_str()) {
            return Ok(None);
        }
        if source.id == attempt.source {
            matches = source.ready
                && source.title == attempt.title
                && source.bytes.as_deref() == Some(attempt.bytes);
        }
    }
    if !matches {
        return Ok(None);
    }
    Ok(Some(Observed {
        attempt,
        session: result.session,
    }))
}

/// Private sealed ready-link packet from the already authenticated, pinned
/// publisher session. The parent compares the actual fetched UTF-8 bytes
/// with the immutable outbound snapshot before sending their SHA-256.
/// The child never receives provider credentials or invokes provider I/O.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResumeProof {
    pub archive_instance: String,
    pub adopted: bool,
    expected: Session,
    inventory_session: Session,
    content_session: Session,
    current: Session,
    complete: bool,
    ids: Vec<String>,
    target: String,
    target_title: String,
    target_ready: bool,
    target_sha256: String,
}

/// Reuse the same journal transition from the existing owner transaction.
/// A positive result is not a separate commit or an upload/body permit.
/// The caller must continue directly to atomic ready-link or roll back.
pub(super) fn prepare_sealed<'a>(
    tx: &Transaction<'_>,
    attempt: &'a Attempt<'a>,
    proof: &ResumeProof,
    now: f64,
) -> Result<Outcome, Error> {
    let mut ids = HashSet::new();
    if !proof.complete
        || !proof.target_ready
        || proof.ids.len() > 50
        || proof
            .ids
            .iter()
            .any(|id| !valid_id(id) || !ids.insert(id.as_str()))
        || !ids.contains(attempt.source)
        || proof.target != attempt.source
        || proof.target_title != attempt.title
        || proof.target_sha256 != attempt.sha
        || proof.archive_instance != attempt.archive_instance
        || proof.adopted != attempt.adopted
        || proof.expected != proof.inventory_session
        || proof.expected != proof.content_session
        || proof.expected != proof.current
        || !session_valid(&proof.expected)
    {
        return Ok(Outcome::Held);
    }
    let observed = Observed {
        attempt,
        session: proof.inventory_session.clone(),
    };
    prepare(tx, observed, &proof.current, now)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    version: u8,
    archive_instance: String,
    job_id: i64,
    segment: String,
    revision: i64,
    title: String,
    masking_policy: i64,
    snapshot_sha256: String,
    issuer: String,
    account_subject: String,
    notebook_id: String,
}
#[derive(Deserialize)]
struct NotebookIdentity {
    id: String,
    account: String,
    can_write: bool,
}
fn storage<T>(r: rusqlite::Result<T>) -> Result<T, Error> {
    r.map_err(|_| Error::Storage)
}
fn setting(db: &Connection, key: &str) -> Result<Option<String>, Error> {
    storage(
        db.query_row("SELECT value FROM main.settings WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional(),
    )
}
fn guard(db: &Connection, a: &Attempt<'_>, session: &Session) -> Result<bool, Error> {
    let marker_raw: Option<String> = storage(
        db.query_row(
            "SELECT value FROM main.checkpoints WHERE key='markdown-attempt-binding:'||?1",
            [a.job],
            |r| r.get(0),
        )
        .optional(),
    )?;
    let (Some(marker_raw), Some(instance), Some(notebook), Some(identity)) = (
        marker_raw,
        setting(db, "archive_instance_id")?,
        setting(db, "notebook_id")?,
        setting(db, "notebook_identity")?,
    ) else {
        return Ok(false);
    };
    if marker_raw.len() > 4096
        || instance.len() > 1024
        || notebook.len() > 1024
        || identity.len() > 8192
    {
        return Ok(false);
    }
    let (Ok(m), Ok(instance_value), Ok(notebook_value), Ok(i)) = (
        serde_json::from_str::<Marker>(&marker_raw),
        serde_json::from_str::<String>(&instance),
        serde_json::from_str::<String>(&notebook),
        serde_json::from_str::<NotebookIdentity>(&identity),
    ) else {
        return Ok(false);
    };
    if m.version != 1
        || m.archive_instance != a.archive_instance
        || instance_value != a.archive_instance
        || m.job_id != a.job
        || m.segment != a.segment
        || m.revision != a.revision
        || m.title != a.title
        || !matches!(m.masking_policy, 3 | 4)
        || m.snapshot_sha256 != a.sha
        || m.issuer != session.issuer
        || m.account_subject != session.subject
        || m.notebook_id != session.notebook
        || notebook_value != session.notebook
        || i.id != session.notebook
        || i.account != session.account_email
        || !i.can_write
    {
        return Ok(false);
    }
    storage(db.query_row(
        GUARD,
        named_params! {
            ":job": a.job, ":segment": a.segment, ":revision": a.revision, ":title": a.title,
            ":source": a.source, ":stage": a.stage, ":phase": a.phase, ":error": a.error,
            ":attempts": a.attempts, ":retry": a.retry, ":prior": a.prior, ":sha": a.sha,
            ":bytes": a.bytes, ":marker": marker_raw, ":instance": instance, ":notebook": notebook,
            ":identity": identity, ":adopted": a.adopted,
        },
        |r| r.get(0),
    ))
}

/// Call only from existing finish_cleanup_wire::owner_transaction closure,
/// with same borrowed publisher lock; it rechecks inode/fence before commit.
/// This function does not open, commit, map, attest, delete or send anything.
/// `current` is the authenticated session identity after the provider await.
/// A Prepared result still requires confirmed commit/readback AND the
/// existing binding-aware, fresh-inventory-gated atomic ready-link transition.
pub(super) fn prepare(
    tx: &Transaction<'_>,
    evidence: Observed<'_>,
    current: &Session,
    now: f64,
) -> Result<Outcome, Error> {
    if storage(tx.transaction_state(Some(DatabaseName::Main)))? != TransactionState::Write {
        return Err(Error::Owner);
    }
    memory_rust_catalog::valid_archive(tx).map_err(|_| Error::Owner)?;
    let a = evidence.attempt;
    if evidence.session != *current
        || !session_valid(current)
        || !eligible(a, now)
        || !guard(tx, a, current)?
    {
        return Ok(Outcome::Held);
    }
    if a.stage == "processing" && a.phase == Some("finalize_uncertain") {
        return Ok(Outcome::AlreadyPrepared);
    }
    let changed = storage(tx.execute(
        UPDATE,
        named_params! {
            ":job": a.job, ":stage": a.stage, ":phase": a.phase,
        },
    ))?;
    if changed != 1 {
        return Err(Error::Storage);
    }
    Ok(Outcome::Prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{TransactionBehavior, params};
    use serde_json::json;
    use std::{
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
    };

    const RAW: &[u8] = b"synthetic resume snapshot";
    fn session() -> Session {
        Session {
            issuer: "https://accounts.google.com".into(),
            subject: "synthetic-subject-A".into(),
            notebook: "notebook-A".into(),
            account_email: "a@example.invalid".into(),
        }
    }
    fn hash() -> String {
        format!("{:x}", Sha256::digest(RAW))
    }
    fn title() -> String {
        format!("SEG-001-r1-{}.md", &hash()[..16])
    }
    fn attempt<'a>(sha: &'a str, title: &'a str) -> Attempt<'a> {
        Attempt {
            archive_instance: "archive-A",
            job: 1,
            segment: "SEG-001",
            revision: 1,
            title,
            source: "source-A",
            stage: "uploading",
            phase: None,
            error: None,
            attempts: 0,
            retry: 0.0,
            prior: r#"["old-foreign"]"#,
            sha,
            bytes: RAW,
            adopted: false,
        }
    }
    fn open(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
        )
        .unwrap();
        db
    }
    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl Fixture {
        fn path(&self) -> PathBuf {
            self.0.join("archive.sqlite")
        }
    }
    fn fixture() -> Fixture {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "a17-resume-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let f = Fixture(dir);
        let db = open(&f.path());
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
            INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES('SEG-001','sealed',1,'fixture','local');
            INSERT INTO registered_sources VALUES('source-A');").unwrap();
        let s = session();
        for (key, value) in [
            ("archive_instance_id", json!("archive-A")),
            ("notebook_id", json!(s.notebook)),
            (
                "notebook_identity",
                json!({"id":s.notebook,"account":s.account_email,"can_write":true}),
            ),
        ] {
            db.execute(
                "INSERT INTO settings VALUES(?1,?2)",
                params![key, value.to_string()],
            )
            .unwrap();
        }
        db.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id,prior_source_ids) VALUES(1,'SEG-001',1,?1,'uploading','source-A',?2)", params![title(),r#"["old-foreign"]"#]).unwrap();
        db.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-001',1,3,?1,?2)",
            params![hash(), RAW],
        )
        .unwrap();
        let marker = json!({"version":1,"archive_instance":"archive-A","job_id":1,"segment":"SEG-001","revision":1,"title":title(),"masking_policy":3,"snapshot_sha256":hash(),"issuer":s.issuer,"account_subject":s.subject,"notebook_id":s.notebook});
        db.execute(
            "INSERT INTO checkpoints VALUES('markdown-attempt-binding:1',?1)",
            [marker.to_string()],
        )
        .unwrap();
        f
    }
    fn ready(s: &Session, _: &str) -> Option<Inventory> {
        Some(Inventory {
            complete: true,
            session: s.clone(),
            sources: vec![Source {
                id: "source-A".into(),
                title: title(),
                ready: true,
                bytes: Some(RAW.to_vec()),
            }],
        })
    }
    fn state(db: &Connection) -> (String, Option<String>, String, i64, i64, i64) {
        db.query_row("SELECT stage,failure_phase,new_source_id,(SELECT count(*) FROM registered_sources),
                      (SELECT count(*) FROM source_map),(SELECT count(*) FROM source_receipts) FROM sync_jobs WHERE id=1", [],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).unwrap()
    }
    #[test]
    fn actual_process_death_and_lost_ack() {
        const CHILD: &str = "A17_RESUME_SYNTHETIC_CHILD";
        if let Some(path) = std::env::var_os(CHILD) {
            let mut db = open(Path::new(&path));
            let (sha, name, s) = (hash(), title(), session());
            let a = attempt(&sha, &name);
            let evidence = observe(&db, &a, &s, 10.0, ready).unwrap().unwrap();
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(prepare(&tx, evidence, &s, 10.0), Ok(Outcome::Prepared));
            if std::env::var_os("A17_RESUME_SYNTHETIC_COMMIT").is_some() {
                tx.commit().unwrap();
                std::process::exit(72);
            }
            std::process::exit(71);
        }
        for commit in [false, true] {
            let f = fixture();
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            let module = module_path!().split_once("::").unwrap().1;
            let test = format!("{module}::actual_process_death_and_lost_ack");
            cmd.args(["--exact", &test])
                .env(CHILD, f.path())
                .env_remove("A17_RESUME_SYNTHETIC_COMMIT");
            if commit {
                cmd.env("A17_RESUME_SYNTHETIC_COMMIT", "1");
            }
            assert_eq!(
                cmd.status().unwrap().code(),
                Some(if commit { 72 } else { 71 })
            );
            let mut db = open(&f.path());
            let (sha, name, s) = (hash(), title(), session());
            let mut a = attempt(&sha, &name);
            if commit {
                assert_eq!(state(&db).0, "processing");
                assert!(
                    observe(&db, &a, &s, 10.0, |_, _| panic!("stale observation"))
                        .unwrap()
                        .is_none()
                );
                a.stage = "processing";
                a.phase = Some("finalize_uncertain");
            } else {
                assert_eq!(state(&db).0, "uploading");
            }
            let e = observe(&db, &a, &s, 10.0, ready).unwrap().unwrap();
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let before = tx.total_changes();
            assert_eq!(
                prepare(&tx, e, &s, 10.0),
                Ok(if commit {
                    Outcome::AlreadyPrepared
                } else {
                    Outcome::Prepared
                })
            );
            assert_eq!(tx.total_changes() - before, if commit { 0 } else { 1 });
            tx.commit().unwrap();
            assert_eq!(
                state(&db),
                (
                    "processing".into(),
                    Some("finalize_uncertain".into()),
                    "source-A".into(),
                    1,
                    0,
                    0
                )
            );
        }
    }
    #[test]
    fn empty_or_partial_or_duplicate_inventory_has_no_effect() {
        let f = fixture();
        let db = open(&f.path());
        let (sha, name, s) = (hash(), title(), session());
        let a = attempt(&sha, &name);
        let before = state(&db);
        for case in 0..4 {
            assert!(
                observe(&db, &a, &s, 10.0, |s, id| {
                    let mut result = ready(s, id).unwrap();
                    match case {
                        0 => result.sources[0].bytes = Some(Vec::new()),
                        1 => result.complete = false,
                        2 => result.sources.push(Source {
                            id: "source-A".into(),
                            title: "other".into(),
                            ready: true,
                            bytes: None,
                        }),
                        _ => result.sources.clear(),
                    }
                    Some(result)
                })
                .unwrap()
                .is_none()
            );
        }
        assert_eq!(state(&db), before);
    }
    #[test]
    fn legacy_and_rebind_hold_before_or_after_inventory() {
        let f = fixture();
        let mut db = open(&f.path());
        let (sha, name, s) = (hash(), title(), session());
        let a = attempt(&sha, &name);
        let mut wrong = s.clone();
        wrong.subject = "different-subject".into();
        assert!(
            observe(&db, &a, &wrong, 10.0, |_, _| panic!("wrong binding"))
                .unwrap()
                .is_none()
        );
        let e = observe(&db, &a, &s, 10.0, ready).unwrap().unwrap();
        db.execute(
            "UPDATE settings SET value=?1 WHERE key='notebook_identity'",
            [
                json!({"id":"notebook-A","account":"b@example.invalid","can_write":true})
                    .to_string(),
            ],
        )
        .unwrap();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(prepare(&tx, e, &s, 10.0), Ok(Outcome::Held));
        tx.rollback().unwrap();
        db.execute(
            "DELETE FROM checkpoints WHERE key='markdown-attempt-binding:1'",
            [],
        )
        .unwrap();
        assert!(
            observe(&db, &a, &s, 10.0, |_, _| panic!("legacy no marker"))
                .unwrap()
                .is_none()
        );
        assert_eq!(state(&db).0, "uploading");
    }
    #[test]
    fn adopted_ready_requires_fresh_inventory_before_repair() {
        let f = fixture();
        let mut db = open(&f.path());
        db.execute_batch("DELETE FROM registered_sources; INSERT INTO checkpoints VALUES('source-adoption:source-A','discovered'); UPDATE sync_jobs SET stage='ready',error='timeout';").unwrap();
        let (sha, name, s) = (hash(), title(), session());
        let mut a = attempt(&sha, &name);
        a.adopted = true;
        a.stage = "ready";
        a.error = Some("timeout");
        assert!(
            observe(&db, &a, &s, 10.0, |s, _| Some(Inventory {
                complete: true,
                session: s.clone(),
                sources: vec![]
            }))
            .unwrap()
            .is_none()
        );
        assert_eq!(state(&db).0, "ready");
        let e = observe(&db, &a, &s, 10.0, ready).unwrap().unwrap();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(prepare(&tx, e, &s, 10.0), Ok(Outcome::Prepared));
        tx.commit().unwrap();
        assert_eq!(
            state(&db),
            (
                "processing".into(),
                Some("finalize_uncertain".into()),
                "source-A".into(),
                0,
                0,
                0
            )
        );
    }
}
