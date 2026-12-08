//! Complete display projection for the ordinary Mem Help dialog.

use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::io::Write;
use std::io::{self, Read};
#[cfg(target_os = "linux")]
use unicode_width::UnicodeWidthChar;

#[cfg(target_os = "linux")]
use crate::{
    archive_picker::{Key, read_key},
    inline_reader::{Terminal, packet_bytes, size},
    provider_picker::Mouse,
};
use unicode_width::UnicodeWidthStr;

const MAX_PACKET: u64 = 24 * 1024;
const MAX_WIDTH: usize = 160;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    width: usize,
    commands: Vec<(String, String, String)>,
    shortcut_title: String,
    shortcuts: Vec<(String, String)>,
    note: String,
}

#[derive(Serialize, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
enum Style {
    Heading,
    Command,
    Shortcut,
    Muted,
}

#[derive(Serialize, PartialEq, Debug)]
struct Line(Style, String, String);

#[derive(Serialize)]
struct Frame {
    version: u8,
    lines: Vec<Line>,
}

fn display_text(value: &str, max: usize) -> bool {
    value.len() <= max && !value.chars().any(char::is_control)
}

fn key_row(style: Style, key: String, description: String, width: usize) -> Line {
    let used = key.width() + description.width();
    let right = format!(
        "{}{description}",
        " ".repeat(width.saturating_sub(used).max(1))
    );
    Line(style, key, right)
}

fn project(request: Request) -> Result<Frame, &'static str> {
    if request.version != 1
        || !(30..=MAX_WIDTH).contains(&request.width)
        || request.commands.len() > 64
        || request.shortcuts.len() > 32
        || !display_text(&request.shortcut_title, 128)
        || !display_text(&request.note, 512)
        || request.commands.iter().any(|(group, name, about)| {
            !display_text(group, 128) || !display_text(name, 128) || !display_text(about, 512)
        })
        || request
            .shortcuts
            .iter()
            .any(|(key, description)| !display_text(key, 128) || !display_text(description, 512))
    {
        return Err("invalid_help_frame");
    }
    let mut lines = vec![Line(Style::Muted, String::new(), String::new())];
    let mut previous = String::new();
    for (group, key, description) in request.commands {
        if group != previous {
            previous.clone_from(&group);
            lines.push(Line(Style::Heading, group, String::new()));
        }
        lines.push(key_row(Style::Command, key, description, request.width));
    }
    lines.push(Line(Style::Muted, String::new(), String::new()));
    lines.push(Line(Style::Heading, request.shortcut_title, String::new()));
    for (key, description) in request.shortcuts {
        lines.push(key_row(Style::Shortcut, key, description, request.width));
    }
    lines.push(Line(Style::Muted, String::new(), String::new()));
    lines.push(Line(Style::Muted, request.note, String::new()));
    Ok(Frame { version: 1, lines })
}

pub fn run() -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_PACKET + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "help_frame_unavailable")?;
    if bytes.len() > MAX_PACKET as usize {
        return Err("invalid_help_frame");
    }
    let request = serde_json::from_slice(&bytes).map_err(|_| "invalid_help_frame")?;
    let mut output =
        serde_json::to_vec(&project(request)?).map_err(|_| "help_frame_unavailable")?;
    output.push(b'\n');
    Ok(output)
}

#[cfg(target_os = "linux")]
fn help_lines(request: &Request, terminal_width: usize) -> Result<Vec<String>, &'static str> {
    let mut request = request.clone();
    request.width = terminal_width.clamp(30, 76);
    Ok(project(request)?
        .lines
        .into_iter()
        .flat_map(|Line(style, key, right)| {
            let style_code = match style {
                Style::Heading => "\x1b[1;35m",
                Style::Command => "\x1b[1;33m",
                Style::Shortcut => "\x1b[1m",
                Style::Muted => "\x1b[2m",
            };
            let mut lines = vec![String::new()];
            let mut used = 0usize;
            for (text, code) in [(key, style_code), (right, "\x1b[2m")] {
                lines.last_mut().unwrap().push_str(code);
                for ch in text.chars() {
                    let cells = ch.width().unwrap_or(0);
                    if used + cells > terminal_width {
                        lines.last_mut().unwrap().push_str("\x1b[0m");
                        lines.push(code.to_owned());
                        used = 0;
                    }
                    if cells > 0 || used > 0 {
                        lines.last_mut().unwrap().push(ch);
                    }
                    used += cells;
                }
            }
            lines.last_mut().unwrap().push_str("\x1b[0m");
            lines
        })
        .collect())
}

#[cfg(target_os = "linux")]
fn paint(
    out: &mut impl Write,
    lines: &[String],
    height: usize,
    top: usize,
    local_pilot: bool,
) -> io::Result<()> {
    let context = if local_pilot {
        " · Local pilot · reference"
    } else {
        ""
    };
    write!(
        out,
        "\x1b[H\x1b[2J\x1b[?25l\x1b[1mТусламж\x1b[0m  [Esc/q]{context}\r\n"
    )?;
    let page = height - 2;
    for line in lines.iter().skip(top).take(page) {
        write!(out, "{line}\r\n")?;
    }
    write!(
        out,
        "\x1b[{height};1H↑/↓ PgUp/PgDn  {}–{}/{}",
        top + 1,
        (top + page).min(lines.len()),
        lines.len()
    )?;
    out.flush()
}

#[cfg(target_os = "linux")]
pub(super) struct HelpView {
    request: Request,
    lines: Vec<String>,
    width: usize,
    top: usize,
    local_pilot: bool,
}

#[cfg(target_os = "linux")]
impl HelpView {
    fn new(request: Request, width: usize, local_pilot: bool) -> Result<Self, &'static str> {
        let lines = help_lines(&request, width)?;
        Ok(Self {
            request,
            lines,
            width,
            top: 0,
            local_pilot,
        })
    }

    pub(super) fn local(width: usize) -> Result<Self, &'static str> {
        // The independent Textual parity test compares the compiled catalog
        // to the actual stock command list and shortcut schema.
        let request: Request = serde_json::from_str(include_str!("prompt_help_catalog.json"))
            .map_err(|_| "invalid_help_frame")?;
        Self::new(request, width, true)
    }

    pub(super) fn key(&mut self, key: Key, height: usize) -> bool {
        let page = height.saturating_sub(2);
        let last = self.lines.len().saturating_sub(page);
        match key {
            Key::Cancel | Key::Apply | Key::Text('q') => return true,
            Key::Click(x, 1) if (10..=16).contains(&x) => return true,
            Key::Up => self.top = self.top.saturating_sub(1),
            Key::Down => self.top = self.top.saturating_add(1),
            Key::WheelUp => self.top = self.top.saturating_sub(3),
            Key::WheelDown => self.top = self.top.saturating_add(3),
            Key::PageUp => self.top = self.top.saturating_sub(page),
            Key::PageDown => self.top = self.top.saturating_add(page),
            Key::Start => self.top = 0,
            Key::End => self.top = last,
            _ => {}
        }
        self.top = self.top.min(last);
        false
    }

    pub(super) fn paint(
        &mut self,
        out: &mut impl Write,
        dims: (usize, usize),
    ) -> Result<(), &'static str> {
        let (width, height) = dims;
        if self.width != width {
            self.lines = help_lines(&self.request, width)?;
            self.width = width;
        }
        self.top = self
            .top
            .min(self.lines.len().saturating_sub(height.saturating_sub(2)));
        paint(out, &self.lines, height, self.top, self.local_pilot)
            .map_err(|_| "help_terminal_unavailable")
    }
}

#[cfg(target_os = "linux")]
pub fn interactive(fd: &str) -> Result<(), &'static str> {
    let request: Request =
        serde_json::from_slice(&packet_bytes(fd, MAX_PACKET)?).map_err(|_| "invalid_help_frame")?;
    interactive_view(request)
}

/// A built-in help catalog needs neither an inherited packet nor archive access.
#[cfg(target_os = "linux")]
pub fn offline_interactive() -> Result<(), &'static str> {
    let request: Request = serde_json::from_str(include_str!("prompt_help_catalog.json"))
        .map_err(|_| "invalid_help_frame")?;
    interactive_view(request)
}

#[cfg(target_os = "linux")]
fn interactive_view(request: Request) -> Result<(), &'static str> {
    let mut dims = size()?;
    let mut view = HelpView::new(request, dims.0, false)?;
    let _terminal = Terminal::enter()?;
    let _mouse = Mouse::enable().map_err(|_| "help_terminal_unavailable")?;
    let mut stdin = io::stdin().lock();
    let mut dirty = true;
    loop {
        if dirty {
            view.paint(&mut io::stdout().lock(), dims)?;
        }
        let pressed = read_key(&mut stdin).map_err(|_| "help_terminal_unavailable")?;
        if view.key(pressed, dims.1) {
            return Ok(());
        }
        let next = size()?;
        dirty = next != dims || pressed != Key::Skip;
        dims = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimum_gap_and_wide_cell_alignment_match_the_reference() {
        assert_eq!(
            key_row(Style::Command, "/測".into(), "дэлгэрэнгүй".into(), 30),
            Line(
                Style::Command,
                "/測".into(),
                "                дэлгэрэнгүй".into()
            ),
        );
        let line = key_row(Style::Shortcut, "a".repeat(30), "b".into(), 30);
        assert_eq!(line.2, " b");
    }

    #[test]
    fn complete_catalog_contains_group_order_and_keyboard_tail() {
        let request = Request {
            version: 1,
            width: 32,
            commands: vec![
                ("first".into(), "/a".into(), "a".into()),
                ("first".into(), "/b".into(), "b".into()),
                ("second".into(), "/c".into(), "c".into()),
                ("first".into(), "/d".into(), "d".into()),
            ],
            shortcut_title: "keys".into(),
            shortcuts: vec![("Esc".into(), "return".into())],
            note: "mouse".into(),
        };
        let frame = project(request).unwrap();
        assert_eq!(
            frame.lines.iter().map(|l| l.1.as_str()).collect::<Vec<_>>(),
            [
                "", "first", "/a", "/b", "second", "/c", "first", "/d", "", "keys", "Esc", "",
                "mouse"
            ],
        );
    }
}
