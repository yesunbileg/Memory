#![cfg(target_os = "linux")]
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn native_plan_matches_python_and_never_unlinks() {
    let root = Fixture(std::env::temp_dir().join(format!(
            "prune-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    fs::create_dir(&root.0).unwrap();
    fs::set_permissions(&root.0, fs::Permissions::from_mode(0o700)).unwrap();
    let db = root.0.join("archive.sqlite");
    let dir = root.0.join("sync");
    let oracle = root.0.join("oracle");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&oracle).unwrap();
    let c = Connection::open(&db).unwrap();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
    c.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    c.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA wal_autocheckpoint=0;",
    )
    .unwrap();
    let mut expected = vec![];
    for (i, stage) in [
        "done",
        "superseded",
        "pending",
        "done",
        "done",
        "done",
        "done",
        "done",
    ]
    .iter()
    .enumerate()
    {
        let segment = format!("SEG-{:03}", i + 1);
        let bytes = format!("Synthetic Монгол 🦀 {i}\r\n").into_bytes();
        let sha = format!("{:x}", Sha256::digest(&bytes));
        let title = format!("{segment}-r1-{}.md", &sha[..16]);
        c.execute(
            "INSERT INTO segments(id,state,created_at) VALUES(?1,'sealed','fixture')",
            [&segment],
        )
        .unwrap();
        if i != 5 {
            let stored_sha = if i == 4 {
                format!("{}{}", &sha[..16], "0".repeat(48))
            } else {
                sha
            };
            c.execute(
                "INSERT INTO outbound_revisions VALUES(?1,1,3,?2,?3)",
                params![segment, stored_sha, bytes],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?1,1,?2,?3)",
            params![segment, title, stage],
        )
        .unwrap();
        for folder in [&dir, &oracle] {
            let path = folder.join(&title);
            match i {
                3 => fs::write(path, vec![b'x'; bytes.len()]).unwrap(),
                6 => {
                    fs::write(folder.join("target"), &bytes).unwrap();
                    symlink("target", path).unwrap();
                }
                7 => fs::create_dir(path).unwrap(),
                _ => fs::write(path, &bytes).unwrap(),
            }
        }
        if i < 2 {
            expected.push(title);
        }
    }
    for folder in [&dir, &oracle] {
        fs::write(folder.join("notes.md"), "unrelated").unwrap();
    }
    let run = |mode: &str, archive: &std::path::Path, folder: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_memory-rust-maintenance"))
            .arg(mode)
            .arg(archive)
            .arg(folder)
            .output()
            .unwrap()
    };
    let output = run("--owner-prune-plan", &db, &dir);
    assert!(output.status.success(), "{output:?}");
    let actual: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        actual,
        serde_json::json!({"candidates":expected,"destructive":false})
    );
    let python = Command::new("python3").args(["-I","-c",r#"
import ast, hashlib, json, re, sqlite3, sys
from pathlib import Path
from types import SimpleNamespace
root=Path(sys.argv[1])
for name, names in [('archive_files.py', {'_valid_title','prune_completed_snapshots'}), ('privacy.py', {'snapshot_sha256'})]:
    tree=ast.parse((root/name).read_text())
    tree.body=[node for node in tree.body if isinstance(node,ast.FunctionDef) and node.name in names]
    exec(compile(tree, name, 'exec'))
with sqlite3.connect(sys.argv[2]) as db:
    print(json.dumps(sorted(prune_completed_snapshots(SimpleNamespace(connection=db), sys.argv[3]))))
"#]).arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../src/ai_memory")).arg(&db).arg(&oracle).output().unwrap();
    assert!(python.status.success(), "{python:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&python.stdout).unwrap(),
        actual["candidates"]
    );
    for name in &expected {
        assert!(dir.join(name).is_file());
        assert!(!oracle.join(name).exists());
    }
    let detached = root.0.join("backup.sqlite");
    let mut copy = Connection::open(&detached).unwrap();
    {
        let backup = rusqlite::backup::Backup::new(&c, &mut copy).unwrap();
        backup.step(-1).unwrap();
    }
    copy.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
    drop(copy);
    let output = run("--snapshot-prune-plan", &detached, &dir);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        actual
    );
    assert!(!run("--snapshot-prune-plan", &db, &dir).status.success());
    let link = root.0.join("symlink");
    symlink(&dir, &link).unwrap();
    let output = run("--snapshot-prune-plan", &detached, &link);
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["candidates"],
        serde_json::json!([])
    );
    let corrupt = Connection::open(&detached).unwrap();
    corrupt.execute_batch("PRAGMA foreign_keys=OFF; INSERT INTO outbound_revisions VALUES('missing',1,3,'bad',X'00');").unwrap();
    drop(corrupt);
    assert!(
        !run("--snapshot-prune-plan", &detached, &dir)
            .status
            .success()
    );
    assert!(expected.iter().all(|name| dir.join(name).is_file()));
}
