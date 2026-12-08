/// Synthetic-only rehearsal of SQLite candidate selection, with verified
/// inventory/journals supplied to the Python oracle. This is not provider,
/// journal, or mutation parity. Never wired into the package or application.
use rusqlite::{Connection, OpenFlags, Transaction};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

fn plan(db: &Transaction<'_>, attested_sql: &str, limit: u32) -> Option<Vec<Value>> {
    // SQL here comes only from the pinned Python test oracle. A production
    // binary must instead share a compile-time, parameterized query.
    if limit > 1024 {
        return None;
    }
    let sql = format!(
        "WITH attested AS ({attested_sql})
         SELECT p.segment_id,p.part,p.source_id,p.document_id,p.written_hash,a.revision,
                count(*) OVER (PARTITION BY p.segment_id,p.part)
         FROM google_docs_parts p JOIN google_docs_publications d USING(segment_id)
         JOIN attested a ON a.source_id=p.source_id AND a.segment_id=p.segment_id
         WHERE d.updating=0 AND p.part<d.part_count AND p.document_id IS NOT NULL
           AND p.written_hash=p.indexed_hash AND a.content_hash <> ''
           AND a.source_revision=a.revision AND NOT EXISTS(
              SELECT 1 FROM sync_jobs j WHERE j.segment_id=p.segment_id
                AND j.stage NOT IN ('done','superseded','missing')
                AND j.error='docs_web_reconciliation_required')
         ORDER BY p.segment_id,p.part LIMIT ?1"
    );
    let mut query = db.prepare(&sql).ok()?;
    let mut rows = query.query([limit + 1]).ok()?;
    let mut result = Vec::new();
    while let Some(row) = rows.next().ok()? {
        if result.len() >= limit as usize || row.get::<_, i64>(6).ok()? != 1 {
            return None; // overflow/ambiguity is unavailable, never empty/partial
        }
        let fields = [
            row.get::<_, String>(0).ok()?,
            row.get(2).ok()?,
            row.get(3).ok()?,
            row.get(4).ok()?,
        ];
        if fields.iter().any(|value| value.len() > 512) {
            return None;
        }
        result.push(json!([
            fields[0],
            row.get::<_, i64>(1).ok()?,
            fields[1],
            fields[2],
            fields[3],
            row.get::<_, i64>(5).ok()?
        ]));
    }
    Some(result)
}

#[test]
#[ignore = "requires Python 3.12 with the Memory package dependencies"]
fn docs_candidate_plan_matches_pinned_python_oracle() {
    use std::{env, fs, io, path::PathBuf, process::Command, time::SystemTime};

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let python = env::var_os("AI_MEMORY_DOCS_PLAN_TEST_PYTHON")
        .expect("set AI_MEMORY_DOCS_PLAN_TEST_PYTHON to Python with Memory dependencies");
    let parent = env::temp_dir();
    let time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut attempt = 0;
    let scratch = loop {
        let path = parent.join(format!(
            "memory-docs-plan-{}-{time}-{attempt}",
            std::process::id()
        ));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => break Scratch(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
            Err(error) => panic!("could not allocate a synthetic fixture directory: {error}"),
        }
    };
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let result = Command::new(python)
        .arg(core.join("tests/fixtures/docs_reconcile_plan_oracle.py"))
        .arg(&scratch.0)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONPATH", core.parent().unwrap().join("src"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let path = scratch.0.join("oracle.json");
    let cases: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for case in cases.as_array().unwrap() {
        let archive = path
            .parent()
            .unwrap()
            .join(case["name"].as_str().unwrap())
            .with_extension("sqlite");
        let before = std::fs::read(&archive).unwrap();
        let writer = Connection::open(&archive).unwrap();
        writer
            .execute_batch("BEGIN IMMEDIATE; UPDATE google_docs_publications SET updating=1;")
            .unwrap();
        let wal_path = archive.with_extension("sqlite-wal");
        let wal_before = std::fs::read(&wal_path).unwrap();
        let mut conn =
            Connection::open_with_flags(&archive, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        conn.busy_timeout(Duration::from_millis(150)).unwrap();
        conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
            .unwrap();
        let db = conn.transaction().unwrap();
        let sql = case["attested"].as_str().unwrap();
        let expected = case["expected"].as_array().unwrap();
        assert_eq!(
            plan(&db, sql, 128).as_ref(),
            Some(expected),
            "{}",
            case["name"]
        );
        assert_eq!(
            plan(&db, sql, 0),
            if expected.is_empty() {
                Some(vec![])
            } else {
                None
            }
        );
        assert_eq!(plan(&db, "SELECT * FROM missing_fixture_table", 128), None);
        if !expected.is_empty() {
            let duplicate = format!(
                "WITH originals AS ({sql}) SELECT * FROM originals UNION ALL SELECT * FROM originals"
            );
            assert_eq!(plan(&db, &duplicate, 128), None);
        }
        drop(db);
        drop(conn);
        assert_eq!(std::fs::read(&archive).unwrap(), before);
        assert_eq!(std::fs::read(&wal_path).unwrap(), wal_before);
        writer.execute_batch("ROLLBACK;").unwrap();
    }
}
