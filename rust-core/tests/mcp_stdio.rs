use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = loop {
            let path = std::env::temp_dir().join(format!(
                "memory-rust-mcp-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot make synthetic fixture: {error}"),
            }
        };
        let path = dir.join("PRIVATE_PATH β.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA user_version=3;
             CREATE TABLE conversations(id TEXT PRIMARY KEY, title TEXT);
             CREATE TABLE messages(id TEXT PRIMARY KEY, text TEXT);
             CREATE TABLE segments(state TEXT);
             CREATE TABLE segment_messages(id TEXT);
             CREATE TABLE segment_metadata(id TEXT);
             CREATE TABLE segment_parents(id TEXT);
             CREATE TABLE source_map(id TEXT);
             CREATE TABLE sync_jobs(stage TEXT);
             CREATE TABLE checkpoints(key TEXT);
             CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE outbound_revisions(id TEXT);
             CREATE TABLE source_receipts(id TEXT);
             CREATE TABLE legacy_job_snapshots(id TEXT);
             CREATE TABLE registered_sources(id TEXT);
             INSERT INTO settings VALUES ('receipt_key', json_quote(lower(hex(zeroblob(32)))));
             INSERT INTO conversations VALUES ('chat', 'PRIVATE_TITLE');
             INSERT INTO messages VALUES ('m1', 'PRIVATE_BODY');
             INSERT INTO segments VALUES ('open'),('retired');
             INSERT INTO source_map VALUES ('source');
             INSERT INTO sync_jobs VALUES ('missing'),('done');",
        )
        .unwrap();
        drop(db);
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

fn run(path: &Path, stdin: &[u8]) -> Output {
    let mut server = Command::new(env!("CARGO_BIN_EXE_memory-rust-mcp"))
        .arg("--snapshot")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch MCP subprocess");
    let input = server.stdin.take().unwrap().write_all(stdin);
    if let Err(error) = input {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    server.wait_with_output().unwrap()
}

fn frames(values: &[Value]) -> Vec<u8> {
    values
        .iter()
        .map(|v| format!("{v}\n"))
        .collect::<String>()
        .into_bytes()
}

fn req(id: i32, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn initialize(id: i32) -> Value {
    req(
        id,
        "initialize",
        json!({"protocolVersion":"2025-06-18","capabilities":{},
         "clientInfo":{"name":"synthetic fixture","version":"1.0.0"}}),
    )
}

fn parse(output: Output) -> Vec<Value> {
    assert!(output.stderr.is_empty(), "{output:?}");
    let data = String::from_utf8(output.stdout).unwrap();
    assert!(!data.contains("PRIVATE_"), "{data}");
    data.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn real_stdio_lifecycle_and_readonly_tool_projection() {
    let f = Fixture::new();
    let before = fs::read(&f.0).unwrap();
    let output = run(
        &f.0,
        &frames(&[
            req(1, "tools/list", json!({})),
            initialize(2),
            req(3, "tools/list", json!({})),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            req(4, "tools/list", json!({})),
            req(
                5,
                "tools/call",
                json!({"name":"memory_snapshot_counts","arguments":{}}),
            ),
            req(
                6,
                "tools/call",
                json!({"name":"PRIVATE_UNKNOWN","arguments":{}}),
            ),
            req(
                7,
                "tools/call",
                json!({"name":"memory_snapshot_counts","arguments":{"question":"PRIVATE_ARG"}}),
            ),
        ]),
    );
    assert!(output.status.success(), "{output:?}");
    let payload = parse(output);
    assert_eq!(
        payload
            .iter()
            .map(|x| x["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6, 7]
    );
    assert_eq!(payload[0]["error"]["code"], -32002);
    assert_eq!(payload[1]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(payload[2]["error"]["code"], -32002);
    let list = payload[3]["result"]["tools"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "memory_snapshot_counts");
    assert_eq!(list[0]["inputSchema"]["additionalProperties"], false);
    assert_eq!(list[0]["annotations"]["readOnlyHint"], true);
    let result = &payload[4]["result"];
    let wanted = json!({"schema_version":3,"conversations":1,"messages":1,
                         "active_segments":1,"mapped_sources":1,"pending_jobs":1});
    assert_eq!(result["structuredContent"], wanted);
    assert_eq!(
        serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        wanted
    );
    assert_eq!(payload[5]["error"]["code"], -32602);
    assert_eq!(payload[6]["error"]["code"], -32602);
    assert_eq!(fs::read(&f.0).unwrap(), before);
    assert_eq!(fs::read_dir(f.0.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn malformed_unknown_and_oversized_frames_have_bounded_safe_errors() {
    let f = Fixture::new();
    let mut input = b"{\"PRIVATE_MALFORMED\"\n".to_vec();
    input.extend(frames(&[
        req(
            3,
            "PRIVATE_UNKNOWN_METHOD",
            json!({"PRIVATE_NAME":"PRIVATE_DATA"}),
        ),
        req(4, "ping", json!({})),
    ]));
    input.extend(vec![b'X'; 66_000]);
    input.push(b'\n');
    let output = run(&f.0, &input);
    assert!(
        !output.status.success(),
        "oversized input must end the session"
    );
    let payload = parse(output);
    assert_eq!(payload.len(), 4);
    assert_eq!(payload[0]["id"], Value::Null);
    assert_eq!(payload[0]["error"]["code"], -32700);
    assert_eq!(payload[1]["error"]["code"], -32601);
    assert_eq!(payload[2]["result"], json!({}));
    assert_eq!(payload[3]["error"]["code"], -32700);
}

#[test]
fn a_live_wal_archive_is_rejected_before_serving() {
    let f = Fixture::new();
    let db = Connection::open(&f.0).unwrap();
    db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
        .unwrap();
    drop(db);
    let output = run(&f.0, b"");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"snapshot_required\n");
    assert_eq!(fs::read_dir(f.0.parent().unwrap()).unwrap().count(), 1);
}
