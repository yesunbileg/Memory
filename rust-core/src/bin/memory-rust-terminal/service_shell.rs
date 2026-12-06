//! Interactive no-write reader for explicitly selected chats on the existing
//! authenticated isolated archive service. This service does not enumerate
//! conversations; the caller supplies the exact reviewed list of IDs.

use crate::{
    inline_reader::{Key, Reader, Terminal, frame, key, layout, size},
    valid_id,
};
use memory_rust_catalog::isolated_service_read::{Kind, request};
use serde::Deserialize;
use std::{
    collections::HashSet,
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::Path,
    time::Duration,
};

const MAX_CHATS: usize = 32;
const MAX_MESSAGES: usize = 500;
const MAX_TRANSCRIPT: usize = 256 * 1024;
const BUDGET: Duration = Duration::from_secs(2);
const BAD_ARGS: &str = "invalid_isolated_terminal_configuration";
const BAD_PROJECTION: &str = "isolated_terminal_projection_unsupported";

struct Binding<'a> {
    path: &'a Path,
    uid: u32,
    archive: &'a str,
    chats: Vec<&'a str>,
}

fn parse(args: &[OsString]) -> Result<Binding<'_>, &'static str> {
    let [path, uid_flag, uid, archive_flag, archive, chats @ ..] = args else {
        return Err(BAD_ARGS);
    };
    if uid_flag != "--isolated-service-uid"
        || archive_flag != "--isolated-archive-id"
        || !(2..=MAX_CHATS * 2).contains(&chats.len())
        || chats.len() % 2 != 0
    {
        return Err(BAD_ARGS);
    }
    let uid = uid.to_str().and_then(|v| v.parse().ok()).ok_or(BAD_ARGS)?;
    let archive = archive.to_str().ok_or(BAD_ARGS)?;
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for pair in chats.chunks_exact(2) {
        let id = pair[1].to_str().ok_or(BAD_ARGS)?;
        if pair[0] != "--chat-id" || !valid_id(id) || !seen.insert(id) {
            return Err(BAD_ARGS);
        }
        ids.push(id);
    }
    Ok(Binding {
        path: Path::new(path),
        uid,
        archive,
        chats: ids,
    })
}

#[derive(Deserialize)]
struct WireTranscript {
    id: String,
    title: Option<String>,
    platform: String,
    messages: Vec<WireMessage>,
}

#[derive(Deserialize)]
struct WireMessage {
    conversation_id: String,
    sequence: u64,
    role: String,
    text: String,
}

fn decode(id: &str, json: &str) -> Result<Reader, &'static str> {
    // The service client's checked envelope already ties the response to the
    // archive and requested chat. Refuse a partial or inconsistent reader view.
    if json.len() > MAX_TRANSCRIPT {
        return Err(BAD_PROJECTION);
    }
    let wire: WireTranscript = serde_json::from_str(json).map_err(|_| BAD_PROJECTION)?;
    if wire.id != id
        || wire.title.as_ref().is_some_and(|s| s.len() > 4096)
        || wire.platform.len() > 256
        || wire.messages.len() > MAX_MESSAGES
    {
        return Err(BAD_PROJECTION);
    }
    let mut last = None;
    let mut messages = Vec::with_capacity(wire.messages.len());
    for message in wire.messages {
        if message.conversation_id != id
            || !matches!(message.role.as_str(), "assistant" | "user")
            || last.is_some_and(|seq| seq >= message.sequence)
        {
            return Err(BAD_PROJECTION);
        }
        last = Some(message.sequence);
        messages.push((message.role == "user", message.text));
    }
    Ok(Reader {
        version: 1,
        title: wire.title.filter(|s| !s.is_empty()).unwrap_or(wire.id),
        provider: wire.platform,
        messages,
    })
}

fn read(binding: &Binding<'_>, kind: Kind<'_>) -> Result<String, &'static str> {
    request(binding.path, binding.uid, binding.archive, kind, BUDGET)
}

pub fn probe(args: &[OsString]) -> Result<(), &'static str> {
    let binding = parse(args)?;
    read(&binding, Kind::McpLocalStatus)?;
    println!("memory-rust-isolated-terminal 1");
    Ok(())
}

pub fn run(args: &[OsString]) -> Result<(), &'static str> {
    let binding = parse(args)?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("isolated_terminal_requires_tty");
    }
    // This existing projection attests a local-only archive at the observed
    // read. Recheck at each selection; Show is always an owner-side read even
    // if the provider state changes between these two bounded requests.
    read(&binding, Kind::McpLocalStatus)?;
    browse(&binding.chats, |id| {
        read(&binding, Kind::McpLocalStatus)?;
        let body = read(&binding, Kind::Show(id))?;
        decode(id, &body)
    })
}

fn paint_list(
    ids: &[&str],
    cursor: usize,
    width: usize,
    height: usize,
    missing: bool,
) -> io::Result<()> {
    let mut out = io::stdout().lock();
    write!(out, "\x1b[H\x1b[2JMemory | isolated archive\r\n")?;
    write!(
        out,
        "{}\r\n",
        if width >= 48 {
            "↑/↓: choose  Enter: open  Esc/q: close"
        } else {
            "↑/↓  Enter  Esc/q"
        }
    )?;
    let shown = height - 4;
    let offset = cursor
        .saturating_sub(shown - 1)
        .min(ids.len().saturating_sub(shown));
    for (i, id) in ids.iter().enumerate().skip(offset).take(shown) {
        write!(out, "{} {id}\r\n", if i == cursor { ">" } else { " " })?;
    }
    if missing {
        write!(
            out,
            "{}",
            if width >= 35 {
                "Transcript unavailable for this ID."
            } else {
                "Transcript unavailable."
            }
        )?;
    }
    out.flush()
}

fn browse(
    ids: &[&str],
    mut show: impl FnMut(&str) -> Result<Reader, &'static str>,
) -> Result<(), &'static str> {
    let mut dimensions = size()?;
    let _terminal = Terminal::enter()?;
    let mut input = io::stdin().lock();
    let mut cursor = 0;
    let mut opened = None;
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut dirty = true;
    let mut missing = false;
    loop {
        let (width, height) = dimensions;
        let page = height - 3;
        let end = lines.len().saturating_sub(page);
        start = start.min(end);
        if dirty {
            match &opened {
                Some(reader) => frame(reader, &lines, width, height, start),
                None => paint_list(ids, cursor, width, height, missing),
            }
            .map_err(|_| "isolated_terminal_output_unavailable")?;
        }
        let pressed = key(&mut input).map_err(|_| "isolated_terminal_input_unavailable")?;
        if opened.is_some() {
            match pressed {
                Key::Quit => {
                    opened = None;
                    lines.clear();
                }
                Key::Down => start = start.saturating_add(1).min(end),
                Key::Up => start = start.saturating_sub(1),
                Key::PageDown => start = start.saturating_add(page).min(end),
                Key::PageUp => start = start.saturating_sub(page),
                Key::Home => start = 0,
                Key::End => start = end,
                _ => {}
            }
        } else {
            match pressed {
                Key::Quit => return Ok(()),
                Key::Down => cursor = (cursor + 1) % ids.len(),
                Key::Up => cursor = (cursor + ids.len() - 1) % ids.len(),
                Key::PageDown => cursor = (cursor + height - 4).min(ids.len() - 1),
                Key::PageUp => cursor = cursor.saturating_sub(height - 4),
                Key::Home => cursor = 0,
                Key::End => cursor = ids.len() - 1,
                Key::Open => match show(ids[cursor]) {
                    Ok(reader) => {
                        lines = layout(&reader, width);
                        opened = Some(reader);
                        start = 0;
                        missing = false;
                    }
                    Err(_) => missing = true,
                },
                _ => {}
            }
        }
        let changed = size()?;
        if changed.0 != width {
            if let Some(reader) = &opened {
                lines = layout(reader, changed.0);
            }
        }
        dirty = pressed != Key::Skip || dimensions != changed;
        dimensions = changed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "CX-000000000000000A";
    const SECOND: &str = "CX-000000000000000B";

    fn payload(id: &str, body: &str) -> String {
        serde_json::json!({
            "id": id,
            "title": "Selected service fixture",
            "platform": "codex",
            "account": "PRIVATE_ACCOUNT_MUST_NOT_APPEAR",
            "messages": [{"conversation_id": id, "sequence": 1, "role": "assistant", "text": body}]
        })
        .to_string()
    }

    #[test]
    fn service_projection_never_renders_a_foreign_message() {
        let corrupted = payload(FIRST, "private").replace(
            &format!("\"conversation_id\":\"{FIRST}\""),
            &format!("\"conversation_id\":\"{SECOND}\""),
        );
        assert!(decode(FIRST, &corrupted).is_err());
        assert!(decode(SECOND, &payload(FIRST, "private")).is_err());
        assert_eq!(
            decode(FIRST, &payload(FIRST, "local fixture"))
                .unwrap()
                .messages[0]
                .1,
            "local fixture"
        );
    }

    #[test]
    fn pty_fixture_driver() {
        // No fixture mode is compiled into the wheel binary.
        if !io::stdin().is_terminal() || std::env::var_os("AI_MEMORY_SERVICE_PTY_FIXTURE").is_none()
        {
            return;
        }
        let mut reads = 0;
        browse(&[FIRST, SECOND], |id| {
            if id != SECOND {
                return Err("wrong_selection");
            }
            reads += 1;
            let marker = if reads == 1 {
                "SERVICE_FIXTURE_FIRST"
            } else {
                "SERVICE_FIXTURE_REFRESH"
            };
            decode(id, &payload(id, marker))
        })
        .unwrap();
        assert_eq!(reads, 2);
    }
}
