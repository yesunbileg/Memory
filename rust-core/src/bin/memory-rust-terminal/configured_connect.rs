//! Normal configured Connections screen. The Mem owner controls every action.
use crate::{
    archive_picker::{BracketPaste, Key, paste, read_key},
    inline_reader::{Terminal, size},
    local_flow::wrap,
    owned_sync::read_fifo,
    provider_picker::{Mouse, pipe},
};
use serde::Deserialize;
use std::{
    fs::File,
    io::{self, Read, Write},
};
use unicode_width::UnicodeWidthStr;

const MAX_PACKET: usize = 4095;
const INVALID: &str = "invalid_configured_connect";
const IO: &str = "configured_connect_terminal_unavailable";
const CONNECT_TITLE: &str = "Холболт · NotebookLM  [Esc]";
const CONNECT_ACTIONS: [(&str, &str); 4] = [
    ("login", "Google нэвтрэх"),
    ("docs-connect", "Docs идэвхжүүлэх"),
    ("check", "Шалгах"),
    ("flow", "Урсгал"),
];

const FLOW_ACTIONS: [(&str, &str); 3] = [
    ("connect", "Холболт"),
    ("chats", "Чатууд"),
    ("sync", "/sync"),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    version: u8,
    active: bool,
    revision: u64,
    lines: Vec<String>,
}

fn drain(
    pipe: &mut File,
    pending: &mut Vec<u8>,
    latest: &mut Option<Update>,
) -> Result<bool, &'static str> {
    let mut data = [0u8; 4096];
    let mut changed = false;
    loop {
        let n = match pipe.read(&mut data) {
            Ok(0) => return Err(IO),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(IO),
        };
        for &b in &data[..n] {
            if b == b'\n' {
                let update: Update = serde_json::from_slice(pending).map_err(|_| INVALID)?;
                pending.clear();
                if update.version != 1
                    || (update.active
                        && (update.revision == 0
                            || !(1..=32).contains(&update.lines.len())
                            || update.lines.iter().any(|line| {
                                line.len() > 512 || line.chars().any(char::is_control)
                            })))
                    || latest
                        .as_ref()
                        .is_some_and(|prior| prior.revision >= update.revision)
                {
                    return Err(INVALID);
                }
                *latest = Some(update);
                changed = true;
            } else if pending.len() >= MAX_PACKET {
                return Err(INVALID);
            } else {
                pending.push(b);
            }
        }
    }
    Ok(changed)
}

struct Layout {
    body: Vec<String>,
    height: usize,
    flow: bool,
}

impl Layout {
    fn new(update: &Update, (width, height): (usize, usize), flow: bool) -> Self {
        let lines = &update.lines;
        let mut map = Vec::new();
        if flow {
            let docs = lines.first().is_some_and(|mode| mode == "docs");
            map.extend([
                "Веб чатууд".into(),
                "ChatGPT · Claude · Gemini".into(),
                "Brave дээр чатаа сонгоод Sync now дар.".into(),
                "Codex · OpenCode".into(),
                "Stop / idle hook тухайн session-ийг хадгална.".into(),
                "↓ Локал архив".into(),
                "SQLite-д чатын эх агуулга хадгалагдана.".into(),
            ]);
            map.extend(lines.iter().skip(1).take(1).cloned());
            if docs {
                map.extend([
                    "↓ Docs → NotebookLM".into(),
                    "/sync Docs-д анх бүтнээр нь бичнэ. Дараа нь нэмсэн, зассан, устгасан хэсгийг илгээнэ. NotebookLM холбосон Docs-ийг шинэчилнэ.".into(),
                ]);
            } else {
                map.extend([
                    "↓ NotebookLM sync".into(),
                    "/sync өөрчлөгдсөн Markdown хэсгүүдийг NotebookLM-д бүтнээр нь байршуулна."
                        .into(),
                ]);
            }
            map.extend(lines.iter().skip(2).cloned());
            map.extend([
                "↓ Асуух".into(),
                "NotebookLM-ийн бэлэн эхээс хариулна.".into(),
                "mem · асуултаа бичээд Enter".into(),
                "MCP · memory_ask".into(),
            ]);
        }
        let body = if flow { &map } else { lines }
            .iter()
            .flat_map(|line| wrap(line, width))
            .collect();
        Self { body, height, flow }
    }

    fn page(&self) -> usize {
        self.height - 6
    }

    fn label(&self, index: usize, width: usize) -> &'static str {
        if self.flow {
            FLOW_ACTIONS[index].1
        } else if index == 1 && width < 62 {
            "Docs sync"
        } else {
            CONNECT_ACTIONS[index].1
        }
    }

    fn action_at(&self, x: usize, y: usize, width: usize) -> Option<usize> {
        let index = y.checked_sub(self.height - actions(self.flow).len())?;
        (index < actions(self.flow).len()
            && (1..=self.label(index, width).width() + 2).contains(&x))
        .then_some(index)
    }

    fn render(&self, top: usize, focused: usize, width: usize) -> Result<(), &'static str> {
        let mut out = io::stdout().lock();
        let title = title(self.flow);
        write!(out, "\x1b[H\x1b[2J\x1b[1m{title}\x1b[0m\r\n").map_err(|_| IO)?;
        for line in self.body.iter().skip(top).take(self.page()) {
            write!(out, "{line}\r\n").map_err(|_| IO)?;
        }
        for (index, _) in actions(self.flow).iter().enumerate() {
            let text = self.label(index, width);
            let y = self.height - actions(self.flow).len() + index;
            if index == focused {
                write!(out, "\x1b[{y};1H\x1b[7m[{text}]\x1b[0m").map_err(|_| IO)?;
            } else {
                write!(out, "\x1b[{y};1H[{text}]").map_err(|_| IO)?;
            }
        }
        write!(out, "\x1b[{};1HTab/Enter · ↑↓ PgUp/PgDn", self.height).map_err(|_| IO)?;
        out.flush().map_err(|_| IO)
    }
}

fn title(flow: bool) -> &'static str {
    if flow {
        "Ажлын урсгал · NotebookLM  [Esc]"
    } else {
        CONNECT_TITLE
    }
}

fn actions(flow: bool) -> &'static [(&'static str, &'static str)] {
    if flow {
        &FLOW_ACTIONS
    } else {
        &CONNECT_ACTIONS
    }
}

pub fn run(updates: &str, result: &str, flow: bool) -> Result<(), &'static str> {
    let actions = actions(flow);
    let title = title(flow);
    let mut updates = read_fifo(updates)?;
    let mut output = pipe(result)?;
    let mut pending = Vec::new();
    let mut latest = None;
    drain(&mut updates, &mut pending, &mut latest)?;
    let mut dimensions = size()?;
    let _terminal = Terminal::enter()?;
    let _mouse = Mouse::enable().map_err(|_| IO)?;
    let _paste = BracketPaste::enable().map_err(|_| IO)?;
    let mut input = io::stdin().lock();
    let mut dirty = true;
    let mut top = 0usize;
    let mut focused = 0usize;
    let result = loop {
        let layout = if let Some(update) = &latest {
            if !update.active {
                break ("finished", update.revision);
            }
            let layout = Layout::new(update, dimensions, flow);
            top = top.min(layout.body.len().saturating_sub(layout.page()));
            if dirty {
                layout.render(top, focused, dimensions.0)?;
            }
            Some(layout)
        } else {
            None
        };
        let painted_revision = latest.as_ref().map(|value| value.revision);
        let event = match read_key(&mut input).map_err(|_| IO)? {
            Key::Paste => {
                paste(&mut input).map_err(|_| IO)?;
                Key::Skip
            }
            other => other,
        };
        let updated = drain(&mut updates, &mut pending, &mut latest)?;
        if latest.as_ref().is_some_and(|update| !update.active) {
            break ("finished", latest.as_ref().unwrap().revision);
        }
        let next = size()?;
        if next.0 < 35 {
            return Err(IO);
        }
        let stable = latest.as_ref().map(|value| value.revision) == painted_revision;
        let highlighted = painted_revision.filter(|_| stable);
        match event {
            Key::Cancel => break ("hide", 0),
            Key::Click(x, 1)
                if next == dimensions && x >= title.width() - 4 && x <= title.width() =>
            {
                break ("hide", 0);
            }
            Key::Click(x, y) if next == dimensions => {
                if let Some((index, revision)) = layout
                    .and_then(|layout| layout.action_at(x, y, dimensions.0))
                    .zip(highlighted)
                {
                    break (actions[index].0, revision);
                }
            }
            Key::Apply => {
                if let Some(revision) = highlighted {
                    break (actions[focused].0, revision);
                }
            }
            Key::Tab => focused = (focused + 1) % actions.len(),
            Key::BackTab => focused = (focused + actions.len() - 1) % actions.len(),
            Key::Up => top = top.saturating_sub(1),
            Key::Down => top = top.saturating_add(1),
            Key::WheelUp => top = top.saturating_sub(3),
            Key::WheelDown => top = top.saturating_add(3),
            Key::PageUp => top = top.saturating_sub(dimensions.1 - 6),
            Key::PageDown => top = top.saturating_add(dimensions.1 - 6),
            Key::Start => top = 0,
            Key::End => top = usize::MAX,
            _ => {}
        }
        dirty = updated || event != Key::Skip || next != dimensions;
        dimensions = next;
    };
    serde_json::to_writer(
        &mut output,
        &serde_json::json!({"version":1, "action":result.0, "revision":result.1}),
    )
    .map_err(|_| IO)
}
