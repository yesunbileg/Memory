use memory_rust_catalog::{
    storage::{ChronologicalChat, ChronologicalPage},
    terminal_chat::{ChatNavigator, Effect, Key, MessageRequest},
};
use serde_json::json;
use unicode_width::UnicodeWidthStr;

fn chat(index: i64) -> ChronologicalChat {
    ChronologicalChat {
        id: format!("CG-{index:016X}"),
        epoch_seconds: 1_767_225_600.0,
        message_count: index + 1,
        revision: 1,
    }
}

fn page(count: i64) -> ChronologicalPage {
    ChronologicalPage {
        items: (0..count).map(chat).collect(),
        has_more: false,
    }
}

#[test]
fn keyboard_handles_browse_open_page_back_and_exit() {
    let mut view = ChatNavigator::new(&page(4)).unwrap();
    assert_eq!(Key::decode(b"\x1b[B"), Some(Key::Down));
    assert_eq!(Key::decode(b"\x1b[31m"), None);
    view.key(Key::Down);
    view.key(Key::Down);
    assert_eq!(
        view.key(Key::Open),
        Some(Effect::LoadMessages(MessageRequest {
            chat_id: chat(2).id,
            after_sequence: 0
        }))
    );
    assert!(view.render(54, 24).contains("Loading archived messages"));
    let mut response = json!({
        "page_version":1,"schema_version":3,"conversation_id":chat(2).id,
        "includes_body":true,"next_after_sequence":1,
        "items":[{"id":format!("{:064x}", 55),"sequence":1,"role":"user","kind":"text","text":"First page"}],
    });
    view.load_messages(&response).unwrap();
    assert!(view.render(54, 24).contains("First page"));
    assert_eq!(
        view.key(Key::NextPage),
        Some(Effect::LoadMessages(MessageRequest {
            chat_id: chat(2).id,
            after_sequence: 1
        }))
    );
    response["next_after_sequence"] = json!(null);
    response["items"][0]["sequence"] = json!(2);
    response["items"][0]["text"] = json!("Second page");
    view.load_messages(&response).unwrap();
    assert!(view.render(54, 24).contains("Second page"));
    assert_eq!(view.key(Key::NextPage), None);
    assert_eq!(
        view.key(Key::PreviousPage),
        Some(Effect::LoadMessages(MessageRequest {
            chat_id: chat(2).id,
            after_sequence: 0
        }))
    );
    view.key(Key::Back);
    assert!(view.load_messages(&response).is_err());
    assert_eq!(
        view.key(Key::Open),
        Some(Effect::LoadMessages(MessageRequest {
            chat_id: chat(2).id,
            after_sequence: 0
        }))
    );
    assert_eq!(view.key(Key::Quit), Some(Effect::Quit));
}

#[test]
fn widths_cap_cells_and_reject_output_controls_and_overflow() {
    assert!(ChatNavigator::new(&page(51)).is_err());
    let mut view = ChatNavigator::new(&page(50)).unwrap();
    let compact = view.render(54, 24);
    let wide = view.render(100, 24);
    assert!(compact.contains("1/50"));
    assert!(!compact.contains("UTC"));
    assert!(wide.contains("UTC"));
    assert!(wide.contains("2026-01-01T00:00:00.000000Z"));
    assert!(wide.lines().count() <= 24 && compact.lines().count() <= 24);
    for _ in 0..100 {
        view.key(Key::Down);
    }
    assert!(view.render(54, 24).contains("50/50"));
    view.key(Key::Open);
    view.load_messages(&json!({
        "page_version":1,"schema_version":3,"conversation_id":chat(49).id,
        "includes_body":true,"next_after_sequence":null,
        "items":[{"id":format!("{:064x}", 55),"sequence":1,"role":"assistant","kind":"text",
            "text":format!("\x1b]52;c;AAAA\x07\n\u{009b}\u{202e}\u{2066}{}",
                "高".repeat(2500))}],
    }))
    .unwrap();
    for width in [54, 100] {
        let text = view.render(width, 24);
        assert!(!text.contains(['\x1b', '\x07', '\u{009b}', '\u{202e}', '\u{2066}']));
        assert!(text.contains("高"));
        assert!(text.lines().count() <= 24);
        assert!(text.lines().all(|line| line.width() <= width));
        assert!(text.contains("excerpt"));
    }
}

#[test]
fn empty_and_wrong_request_cannot_display_new_message_content() {
    let mut empty = ChatNavigator::new(&page(0)).unwrap();
    assert_eq!(empty.key(Key::Open), None);
    assert!(empty.render(54, 24).contains("No archived conversations."));
    let mut view = ChatNavigator::new(&page(3)).unwrap();
    view.key(Key::Open);
    assert!(view.load_messages(&json!({
        "page_version":1,"schema_version":3,"conversation_id":chat(1).id,
        "includes_body":true,"next_after_sequence":null,
        "items":[{"id":format!("{:064x}", 55),"sequence":1,"role":"user","kind":"text","text":"Wrong chat"}],
    })).is_err());
    assert!(!view.render(54, 24).contains("Wrong chat"));
    view.fail_messages();
    assert!(view.render(54, 24).contains("Could not read"));
}

#[test]
fn installed_projection_shape_drives_real_native_navigation() {
    use memory_rust_catalog::storage::detached_chronological_first_page;
    use rusqlite::Connection;
    use std::{fs, process::Command};

    let dir =
        std::env::temp_dir().join(format!("memory-chat-navigator-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let path = dir.join("closed.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA user_version=3;
         CREATE TABLE conversations(id TEXT PRIMARY KEY, created_at TEXT, updated_at TEXT, revision INTEGER NOT NULL);
         CREATE TABLE messages(id TEXT PRIMARY KEY, conversation_id TEXT, sequence INTEGER,
           role TEXT, kind TEXT, text TEXT, UNIQUE(conversation_id,sequence));
         CREATE TABLE segments(state TEXT);
         CREATE TABLE segment_messages(id TEXT);
         CREATE TABLE segment_metadata(id TEXT);
         CREATE TABLE segment_parents(id TEXT);
         CREATE TABLE source_map(id TEXT);
         CREATE TABLE sync_jobs(stage TEXT);
         CREATE TABLE checkpoints(key TEXT);
         CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT);
         CREATE TABLE outbound_revisions(id TEXT);
         CREATE TABLE source_receipts(id TEXT);
         CREATE TABLE legacy_job_snapshots(id TEXT);
         CREATE TABLE registered_sources(id TEXT);
         INSERT INTO settings VALUES ('receipt_key',json_quote(lower(hex(zeroblob(32)))));
         INSERT INTO conversations VALUES('CG-000000000000002A','2026-01-01T00:00:00Z',NULL,1);",
    )
    .unwrap();
    for seq in 1..=2 {
        db.execute(
            "INSERT INTO messages VALUES(?1,'CG-000000000000002A',?2,'user','text',?3)",
            rusqlite::params![
                format!("{seq:064x}"),
                seq,
                format!("Synthetic native text {seq}")
            ],
        )
        .unwrap();
    }
    drop(db);
    let initial = fs::read(&path).unwrap();
    let page = detached_chronological_first_page(&path, 50).unwrap();
    let mut view = ChatNavigator::new(&page).unwrap();
    for (key, seq) in [(Key::Open, 1), (Key::NextPage, 2)] {
        let Some(Effect::LoadMessages(request)) = view.key(key) else {
            panic!("native navigator did not request the message page");
        };
        let result = Command::new(env!("CARGO_BIN_EXE_memory-rust-catalog"))
            .arg("--snapshot")
            .arg(&path)
            .args([
                "--messages",
                &request.chat_id,
                "--after-sequence",
                &request.after_sequence.to_string(),
                "--limit",
                "1",
                "--include-body",
            ])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let packet = serde_json::from_slice(&result.stdout).unwrap();
        view.load_messages(&packet).unwrap();
        let rendered = view.render(100, 24);
        assert!(rendered.contains(&format!("Synthetic native text {seq}")));
    }
    assert_eq!(initial, fs::read(&path).unwrap());
    assert_eq!(1, fs::read_dir(&dir).unwrap().count());
}
