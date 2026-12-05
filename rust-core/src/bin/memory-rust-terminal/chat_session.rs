//! Native, read-only browse mode for the existing closed-backup terminal.

use crate::{fallback_width, messages};
use memory_rust_catalog::{
    storage::{ChronologicalPage, inspect_detached_chronology},
    terminal_chat::{ChatNavigator, Effect, Key, MAX_ITEMS, MessageRequest},
};
use rusqlite::Transaction;
use rustix::termios::tcgetwinsize;
use serde_json::Value;
use std::{
    env,
    ffi::OsString,
    io::{self, BufRead, IsTerminal, Write},
    path::Path,
};

pub fn interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub fn run(path: &Path, limit: usize, width: Option<usize>) -> Result<(), &'static str> {
    inspect_detached_chronology(path, limit.min(MAX_ITEMS), |tx, chats| {
        let mut navigator = ChatNavigator::new(&chats)?;
        load_labels(tx, &chats, &mut navigator);
        let mut input = io::stdin().lock();
        let mut out = io::stdout().lock();
        let repaint = env::var("TERM").is_ok_and(|term| !term.is_empty() && term != "dumb");
        loop {
            let tty = tcgetwinsize(&out).ok();
            let width = width
                .or(tty.map(|size| usize::from(size.ws_col)).filter(|w| *w > 0))
                .unwrap_or_else(fallback_width);
            let height = tty
                .map(|size| usize::from(size.ws_row).saturating_sub(1))
                .filter(|h| *h > 0)
                .unwrap_or(23);
            if repaint {
                // Only these fixed controls are emitted by this session.
                out.write_all(b"\x1b[H\x1b[2J")
                    .map_err(|_| "output_unavailable")?;
            }
            let frame = navigator.render(width, height);
            out.write_all(frame.as_bytes())
                .map_err(|_| "output_unavailable")?;
            out.write_all(b"Type a key, then Enter.\n")
                .map_err(|_| "output_unavailable")?;
            out.flush().map_err(|_| "output_unavailable")?;
            let Some(key) = read_key(&mut input).map_err(|_| "input_unavailable")? else {
                return Ok(());
            };
            match navigator.key(key) {
                Some(Effect::Quit) => return Ok(()),
                Some(Effect::LoadMessages(request)) => {
                    if load_page(tx, request)
                        .and_then(|page| navigator.load_messages(&page))
                        .is_err()
                    {
                        navigator.fail_messages();
                    }
                }
                None => {}
            }
        }
    })
}

fn load_labels(tx: &Transaction<'_>, chats: &ChronologicalPage, nav: &mut ChatNavigator) {
    // Select only local display fields for the already-bounded chronology page.
    // SQLite bounds the fields before materializing them in Rust; a missing or
    // malformed projection falls back to the existing ID view.
    let Ok(mut query) = tx.prepare(
        "SELECT
            CASE WHEN typeof(title)='text' THEN substr(title, 1, 256) ELSE '' END,
            CASE WHEN typeof(platform)='text' THEN substr(platform, 1, 48) ELSE '' END,
            CASE WHEN typeof(account)='text' THEN substr(account, 1, 96) ELSE '' END
         FROM main.conversations WHERE id=?1",
    ) else {
        return;
    };
    for chat in &chats.items {
        if let Ok((title, platform, account)) = query.query_row([&chat.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        }) {
            nav.set_labels(&chat.id, &title, &platform, &account);
        }
    }
}

fn load_page(tx: &Transaction<'_>, request: MessageRequest) -> Result<Value, &'static str> {
    let args = [
        OsString::from(request.chat_id),
        OsString::from("--after-sequence"),
        OsString::from(request.after_sequence.to_string()),
        OsString::from("--limit"),
        OsString::from(MAX_ITEMS.to_string()),
        OsString::from("--include-body"),
    ];
    let query = messages::request(&args).ok_or("invalid_message_request")?;
    messages::page(tx, query)
}

/// Accept complete commands in the terminal's normal line mode. Never change
/// terminal flags, require raw input, or allocate based on a pasted command.
fn read_key(input: &mut impl BufRead) -> io::Result<Option<Key>> {
    let mut command = [0; 8];
    let mut used = 0;
    let mut oversized = false;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(None);
        }
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let data = &chunk[..newline.unwrap_or(chunk.len())];
        if !oversized {
            if used + data.len() <= command.len() {
                command[used..used + data.len()].copy_from_slice(data);
                used += data.len();
            } else {
                oversized = true;
            }
        }
        let consumed = data.len() + usize::from(newline.is_some());
        input.consume(consumed);
        if newline.is_none() {
            continue;
        }
        if !oversized {
            let bytes = &command[..used];
            let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
            let key = if bytes.is_empty() {
                Some(Key::Open)
            } else {
                Key::decode(bytes)
            };
            if key.is_some() {
                return Ok(key);
            }
        }
        used = 0;
        oversized = false;
    }
}
