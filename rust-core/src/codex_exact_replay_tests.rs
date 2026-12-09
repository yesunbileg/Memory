//! Replay-only synthetic WAL tests. Seed already committed rows with SQL;
//! never invoke the first-import or append path.
use super::*;
use std::{
    fs::{DirBuilder, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    sync::atomic::{AtomicU64, Ordering},
};

const DONOR: &str = concat!(
    r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"replay-fixture","timestamp":"2026-01-01T00:00:00Z","cwd":"/synthetic"}}"#,
    "\n",
    r#"{"timestamp":"2026-01-01T00:00:01Z","type":"turn_context","payload":{"model":"synthetic-model"}}"#,
    "\n",
    r#"{"timestamp":"2026-01-01T00:00:02Z","type":"response_item","payload":{"type":"message","id":"u1","role":"user","content":[{"type":"input_text","text":"Монгол"}]}}"#,
    "\n",
    r#"{"timestamp":"2026-01-01T00:00:03Z","type":"response_item","payload":{"type":"message","id":"a1","role":"assistant","channel":"final","content":[{"type":"output_text","text":"reply"}]}}"#,
    "\n",
);

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    writer: Connection,
    reader: Connection,
    source: ClosedSource,
    binding: (String, String),
    records: Vec<Value>,
    file_key: String,
    metadata_key: String,
    scratch: Scratch,
}

fn fixture() -> Fixture {
    let dir = env::temp_dir().join(format!(
        "memory-codex-replay-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let scratch = Scratch(dir);
    let donor = scratch.0.join("rollout.jsonl");
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&donor)
        .unwrap()
        .write_all(DONOR.as_bytes())
        .unwrap();
    let mut source = ClosedSource::open(donor).unwrap();
    let (binding, raw) = snapshot_rollout(&mut source).unwrap();
    let records = super::super::codex_rollout_decode::decode(&raw).unwrap();
    let file_key = format!("codex:local:{}", source.path.to_str().unwrap());
    let metadata_key = format!("codex-source-conversations:{file_key}");
    let db = scratch.0.join("synthetic.sqlite");
    let writer = Connection::open(&db).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
        .unwrap();
    writer
        .execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
        .unwrap();
    writer
        .execute_batch(include_str!(
            "../../src/ai_memory/archive-schema-revisions.sql"
        ))
        .unwrap();
    writer
        .execute_batch(
            "PRAGMA user_version=3; INSERT INTO settings VALUES('import_failures','[]'); BEGIN IMMEDIATE;",
        )
        .unwrap();
    let c = reviewed(&records).unwrap();
    let (rank, order) = ranks(&c).unwrap();
    writer.execute(
        "INSERT INTO conversations(id,external_id,platform,account,title,project,models,created_at,updated_at,source_url)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![c.id,c.external_id,c.platform,c.account,c.title,c.project,model_bytes(&c.models),c.created_at,c.updated_at,c.source_url],
    ).unwrap();
    let checkpoint = |key: &str, value: &str| {
        writer
            .execute("INSERT INTO checkpoints VALUES(?1,?2)", params![key, value])
            .unwrap();
    };
    checkpoint(&file_key, &binding.0);
    checkpoint(
        &metadata_key,
        &python_json(&json!([c.external_id]), false).unwrap(),
    );
    checkpoint(&format!("codex-order:{}", c.id), &order);
    checkpoint(&format!("codex-meta-rank:{}", c.id), &rank);
    for m in &c.messages {
        writer.execute(
            "INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![m.id,c.id,m.native_id,m.sequence,m.role,m.kind,m.text,m.timestamp,m.model,m.content_hash],
        ).unwrap();
        checkpoint(&format!("codex-message-rank:{}", m.id), &rank);
        if let Some(clock) = version(&c, m) {
            checkpoint(&format!("message-version:{}", m.id), clock);
        }
    }
    writer.execute_batch("COMMIT;").unwrap();
    let reader = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    reader
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
        .unwrap();
    Fixture {
        writer,
        reader,
        source,
        binding,
        records,
        file_key,
        metadata_key,
        scratch,
    }
}

fn state(db: &Connection) -> (String, String, String, String) {
    db.query_row(
        "SELECT
         (SELECT json_group_array(json_array(id,external_id,platform,account,title,project,models,created_at,updated_at,source_url,revision))
          FROM (SELECT * FROM conversations ORDER BY id)),
         (SELECT json_group_array(json_array(id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash))
          FROM (SELECT * FROM messages ORDER BY id)),
         (SELECT json_group_array(json_array(key,value)) FROM (SELECT * FROM checkpoints ORDER BY key)),
         (SELECT json_group_array(json_array(key,value)) FROM (SELECT * FROM settings ORDER BY key))",
        [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))
    ).unwrap()
}

fn probe(f: &mut Fixture) -> ExactCodexReplay {
    probe_open_codex_replay(&mut f.reader, &mut f.source, &f.binding.0, &f.binding.1).unwrap()
}

#[test]
fn repeat_exact_replay_never_changes_messages_or_checkpoints() {
    let mut f = fixture();
    let initial = state(&f.writer);
    let before = replay_data_version(&f.reader).unwrap();
    for _ in 0..3 {
        assert_eq!(probe(&mut f), ExactCodexReplay::VerifiedUnchanged);
        assert_eq!(state(&f.writer), initial);
        assert_eq!(f.reader.total_changes(), 0);
        assert!(f.reader.is_autocommit());
        assert_eq!(replay_data_version(&f.reader).unwrap(), before);
    }
}

#[test]
fn incorrect_fingerprint_or_content_and_changed_donor_refuse_before_effects() {
    let mut f = fixture();
    let before = state(&f.writer);
    let wrong = "0".repeat(64);
    assert_eq!(
        probe_open_codex_replay(&mut f.reader, &mut f.source, &wrong, &f.binding.1).unwrap(),
        ExactCodexReplay::NeedsLegacy
    );
    assert_eq!(
        probe_open_codex_replay(&mut f.reader, &mut f.source, &f.binding.0, &wrong).unwrap(),
        ExactCodexReplay::NeedsLegacy
    );
    fs::write(&f.source.path, format!("{DONOR}\n")).unwrap();
    assert_eq!(probe(&mut f), ExactCodexReplay::NeedsLegacy);
    assert_eq!(state(&f.writer), before);
    assert_eq!(f.reader.total_changes(), 0);
}

#[test]
fn refusal_matrix_never_repairs_or_duplicates_committed_membership() {
    let changes = [
        "DELETE FROM checkpoints WHERE key GLOB 'codex:local:*'",
        "UPDATE checkpoints SET value='[]' WHERE key GLOB 'codex-source-conversations:*'",
        "UPDATE checkpoints SET value='[\"replay-fixture\",\"replay-fixture\"]' WHERE key GLOB 'codex-source-conversations:*'",
        "UPDATE checkpoints SET value='not-json' WHERE key GLOB 'codex-source-conversations:*'",
        "INSERT INTO checkpoints VALUES('codex:local:/other','other'),('codex-source-conversations:codex:local:/other','[\"replay-fixture\"]')",
        "DELETE FROM checkpoints WHERE key GLOB 'codex-order:*'",
        "UPDATE checkpoints SET value='[]' WHERE key GLOB 'codex-meta-rank:*'",
        "DELETE FROM checkpoints WHERE key GLOB 'codex-message-rank:*'",
        "DELETE FROM checkpoints WHERE key GLOB 'message-version:*'",
        "UPDATE messages SET text='changed' WHERE sequence=1",
        "UPDATE messages SET content_hash='changed' WHERE sequence=1",
        "DELETE FROM messages WHERE sequence=2",
        "INSERT INTO messages SELECT 'extra',conversation_id,'extra',3,role,kind,text,timestamp,model,content_hash FROM messages WHERE sequence=1",
        "INSERT INTO checkpoints VALUES('message-alias:synthetic','other')",
        "UPDATE conversations SET updated_at='2026-01-02T00:00:00.000Z'",
        "UPDATE settings SET value='[{}]' WHERE key='import_failures'",
        "INSERT INTO settings VALUES('notebook_id','\"synthetic\"')",
    ];
    for change in changes {
        let mut f = fixture();
        f.writer.execute_batch(change).unwrap();
        let before = state(&f.writer);
        assert_eq!(probe(&mut f), ExactCodexReplay::NeedsLegacy, "{change}");
        assert_eq!(state(&f.writer), before, "{change}");
        assert_eq!(f.reader.total_changes(), 0);
        assert!(f.reader.is_autocommit());
    }
}

#[test]
fn concurrent_archive_commit_invalidates_the_pinned_membership() {
    let mut f = fixture();
    let before = state(&f.writer);
    let result = read_exact_replay(&mut f.reader, &f.file_key, &f.binding.0, &f.records, || {
        f.writer
            .execute(
                "UPDATE checkpoints SET value='[]' WHERE key=?1",
                [&f.metadata_key],
            )
            .unwrap();
        Ok(())
    });
    assert_eq!(
        replay_verdict(result).unwrap(),
        ExactCodexReplay::NeedsLegacy
    );
    assert_ne!(state(&f.writer), before);
    assert_eq!(f.reader.total_changes(), 0);
    assert!(f.reader.is_autocommit());
    assert_eq!(probe(&mut f), ExactCodexReplay::NeedsLegacy);
}

#[test]
fn final_donor_witness_rejects_source_drift_without_archive_changes() {
    let mut f = fixture();
    let before = state(&f.writer);
    let result = read_exact_replay(&mut f.reader, &f.file_key, &f.binding.0, &f.records, || {
        fs::write(&f.source.path, format!("{DONOR}\n")).unwrap();
        if f.source.witness()? != f.binding {
            return Err(NO);
        }
        Ok(())
    });
    assert_eq!(
        replay_verdict(result).unwrap(),
        ExactCodexReplay::NeedsLegacy
    );
    assert_eq!(state(&f.writer), before);
    assert_eq!(f.reader.total_changes(), 0);
}

#[test]
fn rejects_writable_connection_and_already_active_transaction() {
    let mut f = fixture();
    let before = state(&f.writer);
    assert_eq!(
        probe_open_codex_replay(&mut f.writer, &mut f.source, &f.binding.0, &f.binding.1),
        Err(DetachedImportError::OwnerRequired)
    );
    f.reader.execute_batch("BEGIN").unwrap();
    assert_eq!(
        probe_open_codex_replay(&mut f.reader, &mut f.source, &f.binding.0, &f.binding.1),
        Err(DetachedImportError::OwnerRequired)
    );
    f.reader.execute_batch("ROLLBACK").unwrap();
    assert_eq!(state(&f.writer), before);
}

#[test]
fn absent_committed_rows_are_not_a_first_import() {
    let mut f = fixture();
    f.writer
        .execute_batch("DELETE FROM messages; DELETE FROM conversations; DELETE FROM checkpoints;")
        .unwrap();
    let before = state(&f.writer);
    assert_eq!(probe(&mut f), ExactCodexReplay::NeedsLegacy);
    assert_eq!(state(&f.writer), before);
    assert_eq!(f.reader.total_changes(), 0);
}
