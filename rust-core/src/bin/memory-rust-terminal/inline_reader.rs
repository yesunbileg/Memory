//! A complete, local, keyboard-driven reader for a transcript opened by Mem.

use rustix::{
    fs::{Mode, OFlags, open},
    termios::{OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcgetwinsize, tcsetattr},
};
use serde::Deserialize;
use std::{
    fs::File,
    io::{self, IsTerminal, Read, Write},
};
use unicode_width::UnicodeWidthChar;

const MAX_PACKET: u64 = 256 * 1024;
const MAX_MESSAGES: usize = 500;
const ENTER: &[u8] = b"\x1b[?1049h\x1b[?25l";
const LEAVE: &[u8] = b"\x1b[?25h\x1b[?1049l";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reader {
    pub(super) version: u8,
    pub(super) title: String,
    pub(super) provider: String,
    pub(super) messages: Vec<(bool, String)>,
}

/// Only inherited process descriptors are accepted. No archive path, writes,
/// provider access or publication logic exists in this reader.
pub(super) fn packet_bytes(fd: &str, limit: u64) -> Result<Vec<u8>, &'static str> {
    let fd = fd
        .parse::<i32>()
        .ok()
        .filter(|&fd| fd >= 3)
        .ok_or("invalid_reader_packet")?;
    let source = File::from(
        open(
            format!("/proc/self/fd/{fd}"),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|_| "invalid_reader_packet")?,
    );
    if !source.metadata().is_ok_and(|stat| stat.is_file()) {
        return Err("invalid_reader_packet");
    }
    let mut body = Vec::new();
    source
        .take(limit + 1)
        .read_to_end(&mut body)
        .map_err(|_| "invalid_reader_packet")?;
    if body.len() > limit as usize {
        return Err("invalid_reader_packet");
    }
    Ok(body)
}

fn packet(fd: &str) -> Result<Reader, &'static str> {
    let body = packet_bytes(fd, MAX_PACKET)?;
    let request: Reader = serde_json::from_slice(&body).map_err(|_| "invalid_reader_packet")?;
    if request.version != 1
        || request.title.len() > 4096
        || request.provider.len() > 256
        || request.messages.len() > MAX_MESSAGES
    {
        return Err("invalid_reader_packet");
    }
    Ok(request)
}

pub(super) struct Terminal {
    original: Termios,
}

impl Terminal {
    pub(super) fn enter() -> Result<Self, &'static str> {
        let input = io::stdin();
        if !input.is_terminal() || !io::stdout().is_terminal() {
            return Err("reader_requires_tty");
        }
        let original = tcgetattr(&input).map_err(|_| "reader_terminal_unavailable")?;
        let mut raw = original.clone();
        raw.make_raw();
        // One decisecond distinguishes Escape from a CSI arrow/page sequence.
        raw.special_codes[SpecialCodeIndex::VMIN] = 0;
        raw.special_codes[SpecialCodeIndex::VTIME] = 1;
        tcsetattr(&input, OptionalActions::Now, &raw).map_err(|_| "reader_terminal_unavailable")?;
        let terminal = Self { original };
        io::stdout()
            .write_all(ENTER)
            .map_err(|_| "reader_output_unavailable")?;
        Ok(terminal)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.original);
        let mut terminal = io::stdout().lock();
        let _ = terminal.write_all(LEAVE);
        let _ = terminal.flush();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
    Quit,
    Open,
    Down,
    Up,
    PageDown,
    PageUp,
    Home,
    End,
    Skip,
}

fn arrow(rest: &[u8]) -> Key {
    match rest {
        b"[A" | b"OA" => Key::Up,
        b"[B" | b"OB" => Key::Down,
        b"[5~" => Key::PageUp,
        b"[6~" => Key::PageDown,
        b"[H" | b"OH" | b"[1~" | b"[7~" => Key::Home,
        b"[F" | b"OF" | b"[4~" | b"[8~" => Key::End,
        _ => Key::Skip,
    }
}

pub(super) fn key(input: &mut impl Read) -> io::Result<Key> {
    let mut byte = [0];
    if input.read(&mut byte)? == 0 {
        return Ok(Key::Skip);
    }
    Ok(match byte[0] {
        b'q' | b'Q' | 3 => Key::Quit,
        b'\r' | b'\n' => Key::Open,
        b'j' => Key::Down,
        b'k' => Key::Up,
        b' ' | b'd' => Key::PageDown,
        b'u' => Key::PageUp,
        b'g' => Key::Home,
        b'G' => Key::End,
        27 => {
            if input.read(&mut byte)? == 0 {
                return Ok(Key::Quit);
            }
            if !matches!(byte[0], b'[' | b'O') {
                return Ok(Key::Skip);
            }
            let mut rest = [0u8; 16];
            rest[0] = byte[0];
            for used in 1..rest.len() {
                if input.read(&mut byte)? == 0 {
                    return Ok(Key::Skip);
                }
                rest[used] = byte[0];
                if (0x40..=0x7e).contains(&byte[0]) {
                    return Ok(arrow(&rest[..=used]));
                }
            }
            Key::Skip
        }
        _ => Key::Skip,
    })
}

fn text_lines(text: &str, columns: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut width = 0;
    for ch in text.chars() {
        let tab = [' '; 4];
        let only = [ch];
        if ch == '\n' {
            lines.push(String::new());
            width = 0;
            continue;
        }
        if ch.is_control() && ch != '\t' {
            continue;
        }
        for &visible in if ch == '\t' { &tab[..] } else { &only[..] } {
            let cells = visible.width().unwrap_or(0);
            if width + cells > columns {
                lines.push(String::new());
                width = 0;
            }
            if cells != 0 || width != 0 {
                if let Some(line) = lines.last_mut() {
                    line.push(visible);
                }
            }
            width += cells;
        }
    }
    lines
}

pub(super) fn layout(reader: &Reader, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for (i, (user, body)) in reader.messages.iter().enumerate() {
        lines.push(format!(
            "#{:04} · {}",
            i + 1,
            if *user { "Та" } else { "AI" }
        ));
        lines.extend(text_lines(body, width));
        lines.push(String::new());
    }
    if lines.is_empty() {
        lines.push("Энэ чатад хадгалсан мессеж алга.".into());
    }
    lines
}

pub(super) fn size() -> Result<(usize, usize), &'static str> {
    let dimensions = tcgetwinsize(io::stdout()).map_err(|_| "reader_terminal_unavailable")?;
    // Reserve the last column so term autowrap never scrolls a full-width line.
    if dimensions.ws_col < 24 || dimensions.ws_row < 8 {
        return Err("reader_terminal_unavailable");
    }
    let width = usize::from(dimensions.ws_col).min(240) - 1;
    let height = usize::from(dimensions.ws_row).min(160);
    Ok((width, height))
}

pub(super) fn frame(
    reader: &Reader,
    lines: &[String],
    width: usize,
    height: usize,
    start: usize,
) -> io::Result<()> {
    let mut out = io::stdout().lock();
    // CRLF is explicit because raw terminal mode disables output translation.
    out.write_all(b"\x1b[H\x1b[2J")?;
    let mut header = text_lines(&format!("{} · {}", reader.provider, reader.title), width);
    if let Some(title) = header.first_mut() {
        write!(out, "{title}\r\n")?;
    }
    let help = if width >= 54 {
        "↑/↓: гүйлгэх  PgUp/PgDn: хуудас  Home/End  Esc/q: буцах"
    } else {
        "↑/↓  PgUp/PgDn  Esc/q"
    };
    write!(out, "{help}\r\n")?;
    let visible = height.saturating_sub(3);
    for line in lines.iter().skip(start).take(visible) {
        write!(out, "{line}\r\n")?;
    }
    write!(
        out,
        "{}/{}",
        (start + visible).min(lines.len()),
        lines.len()
    )?;
    out.flush()
}

pub fn run(fd: &str) -> Result<(), &'static str> {
    let reader = packet(fd)?;
    let (mut width, mut height) = size()?;
    let _terminal = Terminal::enter()?;
    let mut lines = layout(&reader, width);
    let mut input = io::stdin().lock();
    let mut offset = 0usize;
    let mut dirty = true;
    loop {
        let page = height.saturating_sub(3);
        let end = lines.len().saturating_sub(page);
        offset = offset.min(end);
        if dirty {
            frame(&reader, &lines, width, height, offset)
                .map_err(|_| "reader_output_unavailable")?;
        }
        let pressed = key(&mut input).map_err(|_| "reader_input_unavailable")?;
        if pressed == Key::Quit {
            return Ok(());
        }
        let before = offset;
        offset = match pressed {
            Key::Down => offset.saturating_add(1).min(end),
            Key::Up => offset.saturating_sub(1),
            Key::PageDown => offset.saturating_add(page).min(end),
            Key::PageUp => offset.saturating_sub(page),
            Key::Home => 0,
            Key::End => end,
            _ => offset,
        };
        let (new_width, new_height) = size()?;
        if new_width != width {
            lines = layout(&reader, new_width);
        }
        dirty = before != offset || new_width != width || new_height != height;
        width = new_width;
        height = new_height;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Passage {
    version: u8,
    stale: bool,
    text: String,
}

pub fn run_passage(source: &str) -> Result<(), &'static str> {
    use crate::{
        archive_picker::{BracketPaste, Key as Event, paste, read_key},
        provider_picker::Mouse,
    };
    let body = packet_bytes(source, MAX_PACKET)?;
    let passage: Passage = serde_json::from_slice(&body).map_err(|_| "invalid_citation_passage")?;
    if passage.version != 1
        || passage.text.is_empty()
        || passage.text.len() > 128 * 1024
        || passage
            .text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
    {
        return Err("invalid_citation_passage");
    }
    let title = if passage.stale {
        "Хуучин эхээс ишилсэн хэсэг"
    } else {
        "Эхээс ишилсэн хэсэг"
    };
    let header = format!("{title}  [Esc/q]");
    let (mut width, mut height) = size()?;
    let _terminal = Terminal::enter()?;
    let _mouse = Mouse::enable().map_err(|_| "reader_output_unavailable")?;
    let _paste = BracketPaste::enable().map_err(|_| "reader_output_unavailable")?;
    let mut input = io::stdin().lock();
    let mut lines = text_lines(&passage.text, width);
    let mut offset = 0usize;
    let mut dirty = true;
    loop {
        let page = height - 3;
        let end = lines.len().saturating_sub(page);
        offset = offset.min(end);
        if dirty {
            paint_passage(&header, &lines, width, height, offset)
                .map_err(|_| "reader_output_unavailable")?;
        }
        let event = read_key(&mut input).map_err(|_| "reader_input_unavailable")?;
        let before = offset;
        match event {
            Event::Cancel | Event::Apply | Event::Text('q') => return Ok(()),
            Event::Click(x, 1)
                if (title.chars().count() + 3..=header.chars().count()).contains(&x) =>
            {
                return Ok(());
            }
            Event::Paste => {
                paste(&mut input).map_err(|_| "reader_input_unavailable")?;
            }
            Event::Down => offset = offset.saturating_add(1).min(end),
            Event::Up => offset = offset.saturating_sub(1),
            Event::WheelDown => offset = offset.saturating_add(3).min(end),
            Event::WheelUp => offset = offset.saturating_sub(3),
            Event::PageDown => offset = offset.saturating_add(page).min(end),
            Event::PageUp => offset = offset.saturating_sub(page),
            Event::Start => offset = 0,
            Event::End => offset = end,
            _ => {}
        }
        let (new_width, new_height) = size()?;
        if new_width != width {
            lines = text_lines(&passage.text, new_width);
        }
        dirty = before != offset || new_width != width || new_height != height;
        width = new_width;
        height = new_height;
    }
}

fn paint_passage(
    header: &str,
    lines: &[String],
    width: usize,
    height: usize,
    start: usize,
) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let first = text_lines(header, width);
    write!(out, "\x1b[H\x1b[2J{}\r\n↑/↓ PgUp/PgDn\r\n", first[0])?;
    let visible = height - 3;
    for line in lines.iter().skip(start).take(visible) {
        write!(out, "{line}\r\n")?;
    }
    write!(
        out,
        "{}/{}",
        (start + visible).min(lines.len()),
        lines.len()
    )?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_keys_are_bounded_and_control_text_does_not_escape_the_reader() {
        assert_eq!(key(&mut &b"\x1b"[..]).unwrap(), Key::Quit);
        assert_eq!(key(&mut &b"\x1b[6~"[..]).unwrap(), Key::PageDown);
        assert_eq!(key(&mut &b"\x1bOH"[..]).unwrap(), Key::Home);
        assert_eq!(key(&mut &b"\x1b[1;5Q"[..]).unwrap(), Key::Skip);
        assert_eq!(text_lines("а\u{1b}界\n\tz", 3), ["а界", "   ", " z"]);
    }
}
