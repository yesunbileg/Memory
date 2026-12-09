use memory_rust_catalog::docs::{
    error::Result,
    publication::{DocsPublisher, NotebookClient, NotebookSource, allowed_sources},
    transport::{DocsTransport, OperationOutput},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Stdio},
};
struct NoNetwork;
impl DocsTransport for NoNetwork {
    fn operation(&mut self, _: &str, _: Value) -> Result<OperationOutput> {
        panic!("unexpected provider call")
    }
}
impl NotebookClient for NoNetwork {
    fn list_sources(&mut self) -> Result<Vec<NotebookSource>> {
        panic!("unexpected provider call")
    }
    fn add_document(&mut self, _: &str, _: &str) -> Result<String> {
        panic!("unexpected provider call")
    }
    fn refresh_document(&mut self, _: &str, _: &str, _: bool) -> Result<()> {
        panic!("unexpected provider call")
    }
}
const SQL: &str = r#"
CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT);
CREATE TABLE segments(id TEXT PRIMARY KEY,revision INTEGER,content_hash TEXT,state TEXT);
CREATE TABLE source_map(segment_id TEXT,source_id TEXT,revision INTEGER);
CREATE TABLE source_receipts(source_id TEXT,segment_id TEXT,revision INTEGER,masking_policy INTEGER,sha256 TEXT,remote_state TEXT);
CREATE TABLE outbound_revisions(segment_id TEXT,revision INTEGER,masking_policy INTEGER,sha256 TEXT);
CREATE TABLE google_docs_publications(segment_id TEXT,ready_revision INTEGER,part_count INTEGER,updating INTEGER);
CREATE TABLE google_docs_parts(segment_id TEXT,part INTEGER,source_id TEXT);
CREATE TABLE sync_jobs(segment_id TEXT,stage TEXT);
INSERT INTO settings VALUES('docs_web_session','{"synthetic":true}'),('cold_archive_plan','{"children":["staged"]}');
INSERT INTO segments VALUES ('plain',2,'plain-current','active'),('legacy',1,'legacy-current','active'),('docs',1,'docs-current','active'),('partial',1,'partial-current','active'),('missing',1,'missing-current','active'),('staged',1,'staged-current','active'),('retired',1,'retired-current','retired');
INSERT INTO source_map VALUES ('plain','p',1),('legacy','l',1),('docs','d0',1),('partial','x0',1),('missing','m',1),('staged','s',1),('retired','r',1);
INSERT INTO outbound_revisions VALUES ('plain',1,4,'ph'),('legacy',1,3,'lh'),('docs',1,4,'dh'),('partial',1,4,'xh'),('missing',1,4,'mh'),('staged',1,4,'sh'),('retired',1,4,'rh');
INSERT INTO source_receipts VALUES ('p','plain',1,4,'ph','ready'),('l','legacy',1,3,'lh','ready'),('d0','docs',1,4,'dh','ready'),('d1','docs',1,4,'dh','ready'),('x0','partial',1,4,'xh','ready'),('m','missing',1,4,'mh','ready'),('s','staged',1,4,'sh','ready'),('r','retired',1,4,'rh','ready');
INSERT INTO google_docs_publications VALUES ('docs',1,2,0),('partial',1,2,0);
INSERT INTO google_docs_parts VALUES ('docs',0,'d0'),('docs',1,'d1'),('partial',0,'x0'),('partial',1,NULL);
INSERT INTO sync_jobs VALUES ('missing','missing');
"#;
#[test]
fn allowed_sources_matches_python_oracle() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let python = std::env::var_os("AI_MEMORY_PARITY_PYTHON")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| root.join(".venv/bin/python"));
    let mut child = Command::new(python)
        .args(["-c", r#"
import json, sqlite3, sys
from ai_memory.publication import allowed_sources
class Store:
    def get_setting(self, key):
        row = self.connection.execute('SELECT value FROM settings WHERE key=?',(key,)).fetchone()
        return json.loads(row[0]) if row else None
store=Store()
store.connection=sqlite3.connect(':memory:')
store.connection.row_factory=sqlite3.Row
store.connection.executescript(sys.stdin.read())
results=[]
for enabled in (True,False):
    store.connection.execute("UPDATE settings SET value=? WHERE key='docs_web_session'", (json.dumps({"synthetic":True} if enabled else None),))
    for staged in (False,True):
        results.append(allowed_sources(store, include_staged=staged))
print(json.dumps(results))
"#])
        .env_clear().env("HOME", std::env::temp_dir()).env("PATH", "/usr/bin:/bin")
        .env("PYTHONPATH", root.join("src")).env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().expect("synthetic Python oracle");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(SQL.as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let expected: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(expected[0].as_object().unwrap().len(), 4);
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(SQL).unwrap();
    let (mut notebook, mut docs) = (NoNetwork, NoNetwork);
    {
        let publisher = DocsPublisher::new(&mut db, &mut notebook, &mut docs);
        assert_eq!(json!(publisher.allowed_sources().unwrap()), expected[0]);
    }
    for (i, (enabled, staged)) in [(true, false), (true, true), (false, false), (false, true)]
        .into_iter()
        .enumerate()
    {
        let setting = if enabled {
            r#"{"synthetic":true}"#
        } else {
            "null"
        };
        db.execute(
            "UPDATE settings SET value=?1 WHERE key='docs_web_session'",
            [setting],
        )
        .unwrap();
        assert_eq!(json!(allowed_sources(&db, staged).unwrap()), expected[i]);
    }
}
