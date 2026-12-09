#![forbid(unsafe_code)]
use memory_rust_catalog::{
    storage::{ChronologicalChat, ChronologicalPage},
    terminal_chat::{ArchiveCommand, ChatNavigator, Key},
    terminal_preview::render,
    tui_progress::{ProgressView, render_progress},
};
use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Stdio},
};
use unicode_width::UnicodeWidthStr;

// Execute only pure Python oracle definitions, never Mem startup or a provider.
fn oracle(request: &Value) -> Value {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let mut child = Command::new("python3")
        .current_dir(root)
        .args([
            "-I",
            "-c",
            r#"
import ast, json, math, sys
from dataclasses import dataclass
source = ast.parse(open('mem.py', encoding='utf-8').read())
names = {'Cmd', 'find_cmd', '_payload_size', '_upload_payload_line',
         'sync_progress_lines', '_sync_phase_label'}
nodes = [n for n in source.body if
         (isinstance(n, (ast.FunctionDef, ast.ClassDef)) and n.name in names)
         or (isinstance(n, ast.Assign) and any(isinstance(t, ast.Name) and
             t.id in {'COMMANDS', 'SYNC_PHASES'} for t in n.targets))]
exec(compile(ast.Module(body=nodes, type_ignores=[]), 'mem.py', 'exec'))
request = json.load(sys.stdin)
if 'commands' in request:
    results = []
    for raw in request['commands']:
        text = raw.strip()
        if not text.startswith('/'):
            results.append(None)
            continue
        name, _, args = text[1:].partition(' ')
        cmd = find_cmd(name)
        results.append(cmd.name if cmd else 'unknown')
    print(json.dumps(results))
else:
    print(json.dumps([[_sync_phase_label(e, compact=c),
                       sync_progress_lines(e, show_batch=b)]
                      for e,c,b in request['progress']]))
"#,
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn archive_command_matches_textual_whitespace_and_aliases() {
    let inputs = [
        "/archive",
        "//ChAtS",
        "/chatgpt",
        "/quit",
        "/nonsense",
        "\u{1c}/archive\u{1f}",
        "\u{1d}/archive Straße\u{1e}",
        "\u{1f}/help",
        "/archive\tquery",
        "plain text",
    ];
    let expected = oracle(&json!({"commands": inputs}));
    for (index, input) in inputs.iter().enumerate() {
        let actual = match ArchiveCommand::decode(input.as_bytes()) {
            None => Value::Null,
            Some(ArchiveCommand::Chats) => json!("chats"),
            Some(ArchiveCommand::Search(search)) => {
                assert!(search.matches("CG-0000000000000001", "STRASSE", "ChatGPT", ""));
                json!("chats")
            }
            Some(ArchiveCommand::Provider(provider)) => json!(provider.platform()),
            Some(ArchiveCommand::Help) => json!("help"),
            Some(ArchiveCommand::Exit) => json!("exit"),
            Some(ArchiveCommand::Unknown) => json!("unknown"),
        };
        assert_eq!(actual, expected[index], "input {input:?}");
    }
}

fn assert_no_nonfinite_rate(metrics: &[String]) {
    for metric in metrics {
        let lowered = metric.to_ascii_lowercase();
        assert!(
            !lowered.contains("inf") && !lowered.contains("nan"),
            "non-finite rate leaked into {metric:?}"
        );
    }
}

#[test]
fn sync_progress_matches_python_in_both_layouts() {
    let mut cases = Vec::new();
    for compact in [false, true] {
        for batch in [false, true] {
            for event in [
                json!({"phase":"upload","segment_id":"SEG-001","tasks_processed":1,"tasks_total":3,"tasks_completed":0,"upload_bytes_acknowledged":1536,"upload_seconds":2}),
                json!({"phase":"readiness","tasks_processed":3,"tasks_total":3,"docs_write_bytes_acknowledged":1024,"docs_write_seconds":0}),
                json!({"phase":"upload","tasks_processed":true,"tasks_total":3}),
                json!({"phase":"cleanup","tasks_processed":2,"tasks_total":5,"tasks_completed":2,"docs_write_bytes_acknowledged":256,"docs_write_seconds":512}),
            ] {
                cases.push((event, compact, batch));
            }
        }
    }
    let expected = oracle(&json!({"progress":cases}));
    for (i, (event, compact, batch)) in cases.iter().enumerate() {
        let view = render_progress(event, *compact, *batch);
        assert_eq!(json!([view.phase_label, view.metrics]), expected[i]);
    }

    // Deliberate divergence: a positive elapsed sample whose rate is non-finite
    // retains the verified acknowledged-bytes line and omits only the rate
    // suffix. The Python oracle drops the byte line and shows the waiting rate
    // instead, so this input asserts the native contract directly.
    let nonfinite =
        json!({"phase":"upload","upload_bytes_acknowledged":1024,"upload_seconds":1e-320});
    for (compact, batch, label, metrics) in [
        (
            false,
            false,
            "Шинэ хувилбарыг илгээж байна",
            vec!["Markdown · 1.0 KiB"],
        ),
        (
            false,
            true,
            "Шинэ хувилбарыг илгээж байна",
            vec!["Багцын нийт хэмжээ тодорхойгүй", "Markdown · 1.0 KiB"],
        ),
        (true, false, "Илгээж байна", vec!["Markdown · 1.0 KiB"]),
        (
            true,
            true,
            "Илгээж байна",
            vec!["Багцын нийт хэмжээ тодорхойгүй", "Markdown · 1.0 KiB"],
        ),
    ] {
        let view = render_progress(&nonfinite, compact, batch);
        assert_eq!(view.phase_label, label, "compact={compact} batch={batch}");
        assert_eq!(view.metrics, metrics, "compact={compact} batch={batch}");
        assert_no_nonfinite_rate(&view.metrics);
    }
}

#[test]
fn sync_progress_rejects_nonfinite_rates_like_textual() {
    // Zero-elapsed samples have no measurable rate in either renderer, so the
    // retained acknowledged-bytes lines still match the Python oracle exactly.
    let oracle_cases = [
        (
            json!({"phase":"upload", "upload_bytes_acknowledged":1024, "upload_seconds":0}),
            false,
            true,
        ),
        (
            json!({"phase":"upload", "docs_write_bytes_acknowledged":2048, "docs_write_seconds":0.0}),
            true,
            false,
        ),
    ];
    let expected = oracle(&json!({"progress":oracle_cases}));
    for (i, (event, compact, batch)) in oracle_cases.iter().enumerate() {
        let view = render_progress(event, *compact, *batch);
        assert_eq!(
            json!([view.phase_label, view.metrics]),
            expected[i],
            "case {i}"
        );
    }

    // Deliberate divergence: unlike the Python oracle, the native renderer
    // keeps the verified acknowledged-bytes line for a non-finite rate and
    // omits only the rate suffix.
    for (event, compact, batch, label, metrics) in [
        (
            json!({"phase":"upload", "upload_bytes_acknowledged":1024, "upload_seconds":1e-320}),
            false,
            true,
            "Шинэ хувилбарыг илгээж байна",
            vec!["Багцын нийт хэмжээ тодорхойгүй", "Markdown · 1.0 KiB"],
        ),
        (
            json!({"phase":"upload", "docs_write_bytes_acknowledged":2048, "docs_write_seconds":1e-320}),
            true,
            true,
            "Илгээж байна",
            vec!["Багцын нийт хэмжээ тодорхойгүй", "Docs · 2.0 KiB"],
        ),
    ] {
        let view = render_progress(&event, compact, batch);
        assert_eq!(view.phase_label, label, "compact={compact} batch={batch}");
        assert_eq!(view.metrics, metrics, "compact={compact} batch={batch}");
        assert_no_nonfinite_rate(&view.metrics);
    }
}

#[test]
fn narrow_preview_counts_display_cells_not_codepoints() {
    let page = ChronologicalPage {
        items: vec![],
        has_more: false,
    };
    let progress = ProgressView {
        phase_label: "進捗".repeat(24),
        metrics: vec!["測定".repeat(24)],
    };
    for width in [32, 54, 100] {
        let text = render(&page, width, Some(&progress));
        assert!(text.lines().all(|line| line.width() <= width), "{text}");
        assert_eq!(text.chars().filter(|c| *c == '進').count(), 24);
    }
}

#[test]
fn narrow_chat_selection_remains_visible_with_large_counts() {
    let page = ChronologicalPage {
        items: (0..12)
            .map(|i| ChronologicalChat {
                id: format!("CG-{i:016X}"),
                epoch_seconds: 1.0,
                message_count: i64::MAX,
                revision: 1,
            })
            .collect(),
        has_more: false,
    };
    let mut view = ChatNavigator::new(&page).unwrap();
    for _ in 0..11 {
        view.key(Key::Down);
    }
    let screen = view.render(32, 10);
    assert!(screen.contains("> CG-000000000000000B"), "{screen}");
    assert!(screen.lines().all(|line| line.width() <= 32));
}

#[test]
fn narrow_reader_keeps_scroll_footer_and_last_line_visible() {
    let id = "CG-0000000000000001";
    let page = ChronologicalPage {
        items: vec![ChronologicalChat {
            id: id.into(),
            epoch_seconds: 1.0,
            message_count: 1,
            revision: 1,
        }],
        has_more: false,
    };
    let mut view = ChatNavigator::new(&page).unwrap();
    view.key(Key::Open);
    let text = (0..20)
        .map(|i| format!("fixture line {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    view.load_messages(&json!({
        "page_version":1,"schema_version":3,"conversation_id":id,
        "includes_body":true,"next_after_sequence":null,
        "items":[{"id":format!("{:064x}",1),"sequence":1,"role":"user","kind":"text","text":text}]
    }))
    .unwrap();
    for width in [32, 54, 100] {
        for _ in 0..10 {
            view.key(Key::ScrollDown);
        }
        let screen = view.render(width, 10);
        assert!(screen.contains("fixture line 19"), "{screen}");
        assert!(screen.contains("Scroll for more"), "{screen}");
        assert!(screen.lines().count() <= 10);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ordinary_unconfigured_chat_stays_native_on_real_pty() {
    let result = Command::new("python3")
        .args(["-I", "-c", r#"
import ast, fcntl, os, pty, select, shutil, sqlite3, struct, subprocess, sys, tempfile, termios, time
from pathlib import Path
root, binary = map(Path, sys.argv[1:])
source = ast.parse((root / 'mem.py').read_text())
messages = next(ast.literal_eval(n.value) for n in source.body
    if isinstance(n, ast.Assign) and any(isinstance(t, ast.Name)
    and t.id == 'ASK_ERROR_MESSAGES' for t in n.targets))
expected = messages['not_configured'].encode()
# Execute the actual Python command handlers in an inert local state.
from types import SimpleNamespace
mem = next(n for n in source.body if isinstance(n, ast.ClassDef) and n.name == 'Mem')
methods = [n for n in mem.body if isinstance(n, ast.FunctionDef)
           and n.name in {'cmd_sync', 'stop_job'}]
oracle = {}
exec(compile(ast.Module(body=methods, type_ignores=[]), 'mem.py', 'exec'), oracle)
actions = []
state = SimpleNamespace(job=None, sync_activity={}, archive_error_code='',
    archive_loading=False, archive_error=False, archive_status={'notebook_configured': False},
    cmd_setup=lambda: actions.append('setup'), toast=lambda msg: actions.append(msg))
oracle['cmd_sync'](state)
assert actions == ['setup']
oracle['stop_job'](state)
stop_message = actions[-1].encode()
with tempfile.TemporaryDirectory(prefix='lane11-', dir='/tmp') as tmp:
    directory = Path(tmp)
    launcher = directory / 'mem'
    shutil.copy2(binary, launcher)
    db = directory / 'fixture.sqlite'
    conn = sqlite3.connect(db)
    for schema in ['archive-schema-v1.sql', 'archive-schema-revisions.sql']:
        conn.executescript((root / 'src/ai_memory' / schema).read_text())
    conn.execute('PRAGMA journal_mode=WAL')
    conn.execute('PRAGMA user_version=3')
    conn.execute('INSERT INTO settings (key,value) VALUES (?,?)',
                 ('archive_instance_id', '"0123456789abcdef0123456789abcdef"'))
    conn.commit()
    before = list(conn.iterdump())
    db.chmod(0o600)
    conn.close()
    shim = directory / 'mem-python'
    shim.write_text('#!/bin/sh\n: > shim-called\nexit 17\n')
    shim.chmod(0o700)
    for width, with_shim in [(54, True), (100, True), (32, False), (100, False)]:
        if not with_shim:
            shim.unlink(missing_ok=True)
        master, slave = pty.openpty()
        initial = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, width, 0, 0))
        proc = subprocess.Popen([launcher, '--db', db], cwd=directory,
            env={'TERM': 'xterm-256color', 'HOME': tmp, 'PATH': '/usr/bin:/bin'},
            stdin=slave, stdout=slave, stderr=slave)
        def expect(needle):
            output = bytearray()
            deadline = time.monotonic() + 5
            while needle not in output and time.monotonic() < deadline:
                if select.select([master], [], [], .05)[0]:
                    output.extend(os.read(master, 8192))
                assert len(output) < 2 * 1024 * 1024
                if proc.poll() is not None:
                    break
            assert needle in output, (width, with_shim, bytes(output[-3000:]), proc.poll())
            assert os.readlink(f'/proc/{proc.pid}/exe') == str(launcher)
            assert not (directory / 'shim-called').exists()
        try:
            expect(b'> ')
            os.write(master, 'synthetic 質問'.encode() + b'\x7f?\r')
            expect(b' '.join(expected.split()[:2]))
            os.write(master, b'/stop\r')
            expect(stop_message)
            os.write(master, b'/sync\r')
            expect(b'Memory | /setup')
            os.write(master, b'\r')
            expect(b'AI Memory')
            os.write(master, ' 質問'.encode() + b'\x7f')
            expect('AI Memory 質'.encode())
            os.write(master, b'\x18')
            expect('Тохиргоо цуцлагдлаа.'.encode())
            os.write(master, b'/provider\r')
            expect('Provider шүүлтүүр'.encode())
            os.write(master, b'\x1b')
            expect(b'Provider selection cancelled.')
            os.write(master, b'/exit\r')
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(slave) == initial
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            os.close(master)
            os.close(slave)
        conn = sqlite3.connect(db)
        assert list(conn.iterdump()) == before
        conn.close()
"#])
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())
        .arg(env!("CARGO_BIN_EXE_memory-rust-terminal"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
