//! Exact Python CLI show bytes on a synthetic protected read-only WAL.
use memory_rust_catalog::show::live_show_pretty;
use rusqlite::{Connection, OpenFlags};
use std::{fs, path::PathBuf, process::Command};

const ORACLE: &str = r#"
import json, sys
from pathlib import Path
repo, path = sys.argv[1:]
sys.path.insert(0, str(Path(repo) / 'src'))
from ai_memory.store import Store
from ai_memory import cli, rust_cli_status
rust_cli_status.native_show = lambda *_: None
with Store(Path(path)) as store:
    store.ingest({'platform':'chatgpt','account':'synthetic','external_id':'show',
      'title':'Straße İ Монгол 🐈', 'messages':[
        {'native_id':'two','sequence':2,'role':'assistant','text':'wide 文' * 30},
        {'native_id':'one','sequence':1,'role':'user','text':'narrow\n\r\t\u0000'}]})
    db = store.connection
    cid = db.execute('SELECT id FROM conversations').fetchone()[0]
    alternate = {'models':['模型','Straße'], 'title':'İ Монгол', 'messages':[
        {'text':'raw 🐈', 'role':'user', 'sequence':1}], 'project':None}
    db.execute('INSERT INTO checkpoints VALUES(?,?)',
      (f'capture-conflict:{cid}:a', json.dumps(alternate, ensure_ascii=False)))
    db.commit()
raise SystemExit(cli.main(['--db',path,'show',cid]))
"#;

#[test]
fn stored_object_order_and_unicode_match_python_cli_at_narrow_and_wide_widths() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned();
    let python = std::env::var_os("MEMORY_PARITY_PYTHON")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join(".venv/bin/python"));
    let root = std::env::temp_dir().join(format!("memory-status-show-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    for width in ["40", "160"] {
        let path = root.join(format!("{width}.sqlite"));
        let expected = Command::new(&python)
            .env_clear()
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C.UTF-8")
            .env("COLUMNS", width)
            .args(["-I", "-c", ORACLE])
            .arg(&repo)
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            expected.status.success(),
            "{}",
            String::from_utf8_lossy(&expected.stderr)
        );
        let before = fs::read(&path).unwrap();
        let mut reader =
            Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader
            .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
            .unwrap();
        let tx = reader.transaction().unwrap();
        let id: String = tx
            .query_row("SELECT id FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            live_show_pretty(&tx, &id)
                .as_deref()
                .map(|b| String::from_utf8_lossy(b)),
            Ok(String::from_utf8_lossy(&expected.stdout)),
            "width {width}"
        );
        assert_eq!(live_show_pretty(&tx, "missing"), Err("chat_missing"));
        tx.commit().unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    fs::remove_dir_all(root).unwrap();
}

const PAGE_ORACLE: &str = r#"
import sqlite3, sys
from pathlib import Path
repo, root, binary = map(Path, sys.argv[1:])
sys.path.insert(0, str(repo / 'src'))
from ai_memory.store import Store
from ai_memory.rust_show import backup_message_page
snapshot = root / 'closed.sqlite'
with Store(root / 'live.sqlite') as store:
    store.ingest({'platform':'chatgpt','account':'synthetic','external_id':'page',
      'messages':[
        {'native_id':'one','sequence':1,'role':'user','text':'Straße İ Монгол 🐈\n\x00'},
        {'native_id':'two','sequence':2,'role':'assistant','kind':'progress','text':'文' * 100},
        {'native_id':'three','sequence':3,'role':'assistant','text':'x' * (256 * 1024 + 1)}]})
    db = store.connection
    cid = db.execute('SELECT id FROM conversations').fetchone()[0]
    rows = [dict(row) for row in db.execute('SELECT id,sequence,role,kind,text FROM messages ORDER BY sequence')]
    closed = sqlite3.connect(snapshot)
    try:
        db.backup(closed)
        closed.execute('PRAGMA journal_mode=DELETE')
    finally:
        closed.close()
before = snapshot.read_bytes()
def page(**kw):
    return backup_message_page(snapshot, binary, cid, **kw)
first = page(limit=1, include_body=True)
assert first == {'page_version':1,'schema_version':3,'conversation_id':cid,
                 'includes_body':True,'items':rows[:1],'next_after_sequence':1}, first
second = page(limit=2, after=1, include_body=True)
assert second['items'] == rows[1:2] and second['next_after_sequence'] == 2, second
assert page(after=2, include_body=True)['error']['code'] == 'message_page_too_large'
meta = page(after=2)
assert meta['items'] == [{k:v for k,v in rows[2].items() if k!='text'}] and meta['next_after_sequence'] is None
assert backup_message_page(snapshot,binary,cid.lower())['error']['code'] == 'invalid_page_request'
assert backup_message_page(snapshot,binary,cid,limit=0)['error']['code'] == 'invalid_page_request'
sidecar = Path(str(snapshot)+'-wal')
sidecar.touch()
try:
    assert page()['error']['code'] == 'snapshot_required'
finally:
    sidecar.unlink()
assert snapshot.read_bytes() == before
"#;

#[test]
fn closed_message_pages_match_python_bridge_and_fail_closed() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned();
    let python = std::env::var_os("MEMORY_PARITY_PYTHON")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join(".venv/bin/python"));
    let root = std::env::temp_dir().join(format!("memory-status-page-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let output = Command::new(python)
        .env_clear()
        .env("HOME", &root)
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C.UTF-8")
        .args(["-I", "-c", PAGE_ORACLE])
        .arg(repo)
        .arg(&root)
        .arg(env!("CARGO_BIN_EXE_memory-rust-catalog"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::remove_dir_all(root).unwrap();
}
