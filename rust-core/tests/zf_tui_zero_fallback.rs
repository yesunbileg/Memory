#![forbid(unsafe_code)]
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn unsupported_installed_startup_never_executes_interpreter() {
    let root = std::env::temp_dir().join(format!(
        "zf-tui-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let mem = root.join("mem");
    fs::copy(env!("CARGO_BIN_EXE_memory-rust-terminal"), &mem).unwrap();
    let marker = root.join("interpreter-marker");
    for name in ["python", "python3"] {
        let path = root.join(name);
        fs::write(
            &path,
            "#!/bin/sh\nprintf '%s' invoked > \"$ZF_MARKER\"\nexit 99\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let shim = root.join("mem-python");
    fs::write(&shim, "#!/bin/sh\nexec python3 \"$@\"\n").unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
    let out = Command::new(mem)
        .arg("--zf-unsupported-test")
        .env_clear()
        .env("PATH", &root)
        .env("HOME", &root)
        .env("ZF_MARKER", &marker)
        .output()
        .unwrap();
    assert!(
        !marker.exists(),
        "interpreter child was invoked: {:?}",
        out.status
    );
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).is_empty());
    assert_ne!(out.status.code(), Some(99));
}

#[test]
fn poisoned_path_native_prompt_and_handoff() {
    // The absolute interpreter is only the test's PTY driver. The installed
    // candidate runs with a poisoned PATH and no ambient configuration.
    let result = Command::new("/usr/bin/python3")
        .args(["-I", "-c", r#"
import fcntl, os, pathlib, pty, select, shutil, sqlite3, struct, subprocess, sys, tempfile, time
root = pathlib.Path(sys.argv[1])
with tempfile.TemporaryDirectory(prefix='zf-tui-pty-') as tmp:
    base = pathlib.Path(tmp)
    mem = base / 'mem'
    shutil.copy2(sys.argv[2], mem)
    poison = base / 'poison'
    poison.mkdir()
    marker = base / 'interpreter-marker'
    for p in (poison / 'python', poison / 'python3', base / 'mem-python', base / 'ai-memory'):
        p.write_text('#!/bin/sh\nprintf "%s\\n" "$0" >> "' + str(marker) + '"\nexit 99\n')
        p.chmod(0o700)
    db = base / 'archive.sqlite'
    conn = sqlite3.connect(db)
    for schema in ('archive-schema-v1.sql','archive-schema-revisions.sql'):
        conn.executescript((root/'src'/'ai_memory'/schema).read_text())
    conn.execute('PRAGMA journal_mode=WAL')
    conn.execute('PRAGMA user_version=3')
    conn.execute("INSERT INTO settings VALUES('archive_instance_id', '\"0123456789abcdef0123456789abcdef\"')")
    conn.commit()
    db.chmod(0o600)
    conn.close()
    def run(command, needle, expected_code):
        master, slave = pty.openpty()
        fcntl.ioctl(slave, 0x5414, struct.pack('HHHH', 30, 100, 0, 0))
        proc = subprocess.Popen([mem,'--db',db], stdin=slave,stdout=slave,stderr=slave,
            cwd=base, env={'HOME':tmp,'TERM':'xterm-256color','PATH':str(poison)})
        output = bytearray()
        def read_until(expected):
            deadline = time.monotonic()+8
            while expected not in output and time.monotonic()<deadline:
                if select.select([master],[],[],.1)[0]:
                    try:
                        output.extend(os.read(master,8192))
                    except OSError:
                        break
            assert expected in output, (expected, bytes(output[-6000:]))
        try:
            read_until(b'> ')
            assert pathlib.Path(f'/proc/{proc.pid}/exe').resolve() == mem
            assert not pathlib.Path(f'/proc/{proc.pid}/task/{proc.pid}/children').read_text().strip()
            os.write(master, command+b'\r')
            if needle:
                read_until(needle)
            code = proc.wait(timeout=8)
            assert code == expected_code, (code, bytes(output[-6000:]))
            assert not marker.exists(), marker.read_text() if marker.exists() else ''
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            os.close(master)
            os.close(slave)
    run(b'/exit', None, 0)
    run(b'/textual', b'native_action_unsupported', 1)
    conn = sqlite3.connect(db)
    conn.execute("INSERT INTO settings VALUES('notebook_id', '\"synthetic-notebook\"')")
    conn.execute("INSERT INTO segments(id,state,created_at) VALUES('SEG-0000000000000001','open','2026-01-01T00:00:00Z')")
    conn.commit()
    conn.close()
    run(b'/sync', b'native_sync_worker_unavailable', 1)
"#])
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())
        .arg(env!("CARGO_BIN_EXE_memory-rust-terminal"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
