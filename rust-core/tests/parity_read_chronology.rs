//! Real Python Backend._chats oracle, using only disposable SQLite fixtures.
use memory_rust_catalog::storage::{ChronologicalPage, chronological_first_page};
use rusqlite::{Connection, OpenFlags, Transaction, params};
use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Command, time::Instant};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const ORACLE: &str = r#"
import json, sqlite3, sys, time
from pathlib import Path
repo, path, limit, repeats = sys.argv[1:]
sys.path[:0] = [repo, str(Path(repo) / "src")]
from mem_backend import Backend
db = sqlite3.connect(Path(path).as_uri() + "?mode=ro", uri=True)
db.execute("PRAGMA trusted_schema=OFF")
samples = []
for _ in range(int(repeats)):
    start = time.perf_counter_ns()
    db.execute("BEGIN")
    db.execute("SELECT count(*) FROM main.conversations").fetchone()
    rows = Backend._chats(db, {})
    page = {"items": [{"id": r["id"], "epoch_seconds": r["ts"],
                       "revision": r["revision"], "message_count": r["message_count"]}
                      for r in rows[:int(limit)]],
            "has_more": len(rows) > int(limit)}
    db.commit()
    samples.append((time.perf_counter_ns() - start) / 1e6)
print(json.dumps({"page": page, "ms": samples}))
"#;

struct Fixture {
    dir: PathBuf,
    writer: Connection,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "memory-parity-read-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let writer = Connection::open(dir.join("synthetic.sqlite")).unwrap();
        writer.execute_batch(SCHEMA).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        Self { dir, writer }
    }
    fn insert(&self, n: i64, created: Option<&str>, updated: Option<&str>) {
        self.writer.execute(
            "INSERT INTO conversations(id,external_id,platform,account,models,created_at,updated_at,revision)
             VALUES(?1,?1,'codex','synthetic','[]',?2,?3,?4)",
            params![format!("CX-{n:016X}"), created, updated, n + 1],
        ).unwrap();
    }
    fn reader(&self) -> Connection {
        let reader = Connection::open_with_flags(
            self.dir.join("synthetic.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader.execute_batch("PRAGMA trusted_schema=OFF;").unwrap();
        reader
    }
    fn oracle(&self, limit: usize, repeats: usize) -> Value {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let python = std::env::var_os("MEMORY_PARITY_PYTHON")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let venv = repo.join(".venv/bin/python");
                if venv.is_file() {
                    venv
                } else {
                    PathBuf::from("python3")
                }
            });
        let result = Command::new(python)
            .arg("-I")
            .arg("-c")
            .arg(ORACLE)
            .arg(repo)
            .arg(self.dir.join("synthetic.sqlite"))
            .arg(limit.to_string())
            .arg(repeats.to_string())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "Python oracle failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice(&result.stdout).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn pin(tx: &Transaction<'_>) {
    tx.query_row("SELECT count(*) FROM main.conversations", [], |row| {
        row.get::<_, i64>(0)
    })
    .unwrap();
}
fn projection(page: ChronologicalPage) -> Value {
    json!({"has_more": page.has_more, "items": page.items.into_iter().map(|item| {
        json!({"id": item.id, "epoch_seconds": item.epoch_seconds,
            "message_count": item.message_count, "revision": item.revision})
    }).collect::<Vec<_>>()})
}

#[test]
fn explicit_offset_legacy_iso_forms_match_python_under_pinned_wal() {
    let fixture = Fixture::new();
    for (n, created, updated) in [
        (
            1,
            Some("2026-01-01T00:00:00Z"),
            Some("2026-01-02 08:00:00.123456789+08:00"),
        ),
        (2, None, Some("2026-01-02T00:00:00,123456Z")),
        (3, None, Some("2026-01-02T02:00:00+0200")),
        (
            4,
            Some("1969-12-31 23:59:59.9999999Z"),
            Some("1970-01-01T00:00:00+00"),
        ),
        (5, None, None),
        (6, None, Some("2026-01-02T00:00:00.123457Z")),
        (8, None, Some("2026-01-02T00:00:30.623456+00:00:30.5")),
        (9, None, Some("2026-01-02🐍00:00:00.123456+00:00")),
    ] {
        fixture.insert(n, created, updated);
    }
    fixture.writer.execute("INSERT INTO messages VALUES(?1,?2,'synthetic',1,'user','text','synthetic body',NULL,NULL,'synthetic')",
        params!["a".repeat(64), "CX-0000000000000001"]).unwrap();
    let before = fixture.oracle(10, 1)["page"].clone();
    let mut reader = fixture.reader();
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(
        projection(chronological_first_page(&tx, 10).unwrap()),
        before
    );
    fixture.insert(7, None, Some("2026-01-03T00:00:00Z"));
    assert_eq!(
        projection(chronological_first_page(&tx, 10).unwrap()),
        before
    );
    tx.commit().unwrap();
    let after = fixture.oracle(10, 1)["page"].clone();
    assert_ne!(before, after);
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(
        projection(chronological_first_page(&tx, 10).unwrap()),
        after
    );
}

#[test]
#[ignore = "explicit synthetic latency benchmark; run in release with --ignored --nocapture"]
fn chronology_p50_p95_against_python() {
    let sizes =
        std::env::var("MEMORY_PARITY_SIZES").unwrap_or_else(|_| "1000,100000,1000000".into());
    let repeats = 21;
    for size in sizes.split(',').map(|s| s.parse::<i64>().unwrap()) {
        let mut fixture = Fixture::new();
        let tx = fixture.writer.transaction().unwrap();
        tx.execute(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<?1)
             INSERT INTO conversations(id,external_id,platform,account,models,created_at,revision)
             SELECT printf('CX-%016X',n),printf('synthetic-%d',n),'codex','synthetic','[]',
                    '2026-01-01T00:00:00Z',1 FROM seq",
            [size],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
             SELECT printf('%064X',rowid),id,'synthetic',1,'user','text','synthetic','synthetic'
             FROM conversations", []).unwrap();
        tx.commit().unwrap();
        let python = fixture.oracle(50, repeats);
        let mut reader = fixture.reader();
        let mut timings = Vec::new();
        for _ in 0..repeats {
            let start = Instant::now();
            let tx = reader.transaction().unwrap();
            pin(&tx);
            let page = projection(chronological_first_page(&tx, 50).unwrap());
            tx.commit().unwrap();
            timings.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(page, python["page"]);
        }
        let mut py: Vec<f64> = python["ms"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        py.sort_by(f64::total_cmp);
        timings.sort_by(f64::total_cmp);
        let percentile =
            |samples: &[f64], percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
        println!(
            "rows={size} samples={repeats} Python p50={:.3}ms p95={:.3}ms Rust p50={:.3}ms p95={:.3}ms",
            percentile(&py, 50),
            percentile(&py, 95),
            percentile(&timings, 50),
            percentile(&timings, 95)
        );
        assert!(
            percentile(&timings, 50) < percentile(&py, 50),
            "Rust p50 regression at {size}"
        );
        assert!(
            percentile(&timings, 95) < percentile(&py, 95),
            "Rust p95 regression at {size}"
        );
    }
}
