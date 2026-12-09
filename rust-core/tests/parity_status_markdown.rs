//! Differential local-only Markdown status; Python is the oracle.
use memory_rust_catalog::archive_status::cli_pretty;
use rusqlite::{Connection, OpenFlags};
use std::{fs, path::PathBuf, process::Command};

const ORACLE: &str = r#"
import json, sys
from pathlib import Path
repo, path, scenario = sys.argv[1:]
sys.path.insert(0, str(Path(repo) / 'src'))
from ai_memory.store import Store
from ai_memory.segments import SegmentBuilder
with Store(Path(path)) as store:
    store.set_setting('notebook_id', 'synthetic-notebook')
    for i in range(2):
        store.ingest({'platform':'chatgpt','account':'synthetic',
                      'external_id':f'chat-{i}', 'title':f'Chat {i} — Straße İ Монгол 🐈',
                      'messages':[{'native_id':'one','sequence':1,'role':'user',
                                   'text':f'Synthetic body {i}'}]})
    builder = SegmentBuilder(store)
    builder.build()
    db = store.connection
    if scenario == 'naive_timestamp':
        db.execute("UPDATE messages SET timestamp='2026-12-09T01:23:45'")
        db.commit()
    segment, revision = db.execute('SELECT id,revision FROM segments').fetchone()
    store.save_outbound(segment, revision, builder.render_outbound(segment, schema=1 if scenario in ('legacy_to_compact','legacy_pinned') else 2))
    store.attest_source('synthetic-source', segment, revision)
    db.execute('UPDATE source_receipts SET verified_at=123.125')
    db.execute('INSERT INTO source_map VALUES(?,?,?)',(segment,'synthetic-source',revision))
    db.execute('UPDATE segments SET revision=revision+1')
    if scenario == 'legacy_pinned':
        store.save_outbound(segment, revision+1, builder.render_outbound(segment, schema=1))
    elif scenario == 'edited':
        db.execute("UPDATE messages SET text='Edited body' WHERE text='Synthetic body 0'")
    elif scenario == 'dirty_metadata':
        db.execute("UPDATE segments SET content_hash=''")
        db.execute("UPDATE conversations SET title='Edited title' WHERE external_id='chat-0'")
    elif scenario == 'bad_digest':
        db.execute("UPDATE outbound_revisions SET snapshot=CAST('bad digest' AS BLOB)")
    elif scenario == 'future':
        db.execute('UPDATE segments SET revision=0')
    elif scenario == 'unready':
        db.execute("UPDATE source_receipts SET remote_state='unready'")
    elif scenario == 'unverified':
        db.execute('DELETE FROM source_receipts')
    db.commit()
    status = store.status()
    assert status['ready_conversations'] == {'unchanged':2,'edited':1,'dirty_metadata':1,
        'bad_digest':0,'future':0,'unready':0,'unverified':0,'legacy_to_compact':0,'legacy_pinned':2,'naive_timestamp':2}[scenario], status
    print(json.dumps(status, ensure_ascii=False, indent=2))
"#;

#[test]
fn historical_markdown_matches_python_status_under_read_only_wal() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned();
    let python = std::env::var_os("MEMORY_PARITY_PYTHON")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join(".venv/bin/python"));
    let root = std::env::temp_dir().join(format!(
        "memory-status-markdown-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    for scenario in [
        "unchanged",
        "edited",
        "dirty_metadata",
        "bad_digest",
        "future",
        "unready",
        "unverified",
        "legacy_to_compact",
        "legacy_pinned",
        "naive_timestamp",
    ] {
        let path = root.join(format!("{scenario}.sqlite"));
        let expected = Command::new(&python)
            .env_clear()
            .env("HOME", &root)
            .env("LC_ALL", "C.UTF-8")
            .env("PATH", "/usr/bin:/bin")
            .args(["-I", "-c", ORACLE])
            .arg(&repo)
            .arg(&path)
            .arg(scenario)
            .output()
            .unwrap();
        assert!(
            expected.status.success(),
            "{scenario}: {}",
            String::from_utf8_lossy(&expected.stderr)
        );
        let before = fs::read(&path).unwrap();
        let mut reader =
            Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader
            .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
            .unwrap();
        let tx = reader.transaction().unwrap();
        tx.query_row("SELECT count(*) FROM main.conversations", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
        let actual = cli_pretty(&tx, true);
        assert_eq!(actual, Ok(expected.stdout), "{scenario}");
        tx.commit().unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "{scenario}: changed database"
        );
    }
    fs::remove_dir_all(root).unwrap();
}
