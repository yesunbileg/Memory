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
