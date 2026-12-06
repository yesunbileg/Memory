//! Foreground manual sync monitor. The caller retains the actual job.
use crate::{
    archive_picker::{BracketPaste, Key, paste, read_key},
    inline_reader::{Terminal, size},
    job_frame::valid_metrics,
    provider_picker::{Mouse, pipe},
};
use memory_rust_catalog::tui_progress::render_progress;
use rustix::fs::{Mode, OFlags, open};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::fs::FileTypeExt,
};
use unicode_width::UnicodeWidthStr;

const MAX_PACKET: usize = 2048;
const INVALID: &str = "invalid_owned_sync";
const IO: &str = "owned_sync_terminal_unavailable";
const STOP: &str = "[Зогсоох · Ctrl+X]";
const HIDE: &str = "[Нуух · Esc]";
const HEADER: &str = "Архивын өөрчлөлтийг sync хийх";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    version: u8,
    active: bool,
    ready: bool,
    docs: bool,
    elapsed: u32,
    metrics: Value,
}

pub(super) fn read_fifo(value: &str) -> Result<File, &'static str> {
    let fd: i32 = value.parse().map_err(|_| INVALID)?;
    if fd < 3 {
        return Err(INVALID);
    }
    let inspected = File::from(
        open(
            format!("/proc/self/fd/{fd}"),
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| INVALID)?,
    );
    if !inspected
        .metadata()
        .is_ok_and(|metadata| metadata.file_type().is_fifo())
    {
        return Err(INVALID);
    }
    open(
        format!("/proc/self/fd/{}", inspected.as_raw_fd()),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|_| INVALID)
}

fn drain(
    input: &mut File,
    pending: &mut Vec<u8>,
    newest: &mut Option<Update>,
) -> Result<bool, &'static str> {
    let mut block = [0u8; 4096];
    let mut changed = false;
    loop {
        let n = match input.read(&mut block) {
            Ok(0) => return Err(IO),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(IO),
        };
        for &byte in &block[..n] {
            if byte == b'\n' {
                let update: Update = serde_json::from_slice(pending).map_err(|_| INVALID)?;
                pending.clear();
                if update.version != 1 || !valid_metrics(&update.metrics) {
                    return Err(INVALID);
                }
                *newest = Some(update);
                changed = true;
            } else if pending.len() == MAX_PACKET {
                return Err(INVALID);
            } else {
                pending.push(byte);
            }
        }
    }
    Ok(changed)
}

fn frame(
    update: &Update,
    dims: (usize, usize),
    top: usize,
    focus: Option<bool>,
) -> Result<(), &'static str> {
    let mut out = io::stdout().lock();
    let (width, height) = dims;
    let progress = render_progress(&update.metrics, false, true);
    let mut lines = vec![
        HEADER.to_owned(),
        format!(
            "{} · {}с · {}/2 алхам",
            "Ажиллаж байна",
            update.elapsed,
            usize::from(update.ready)
        ),
        if update.ready {
            "✔ Локал архив уншсан".to_owned()
        } else {
            "• Локал архив уншиж байна".to_owned()
        },
    ];
    if update.ready {
        lines.push(
            if update.docs {
                "Google Docs → NotebookLM"
            } else {
                "NotebookLM руу илгээх"
            }
            .to_owned(),
        );
        if update.metrics.get("phase").is_some() {
            lines.push(progress.phase_label);
        }
        lines.extend(progress.metrics);
    }
    let mut wrapped = Vec::new();
    for line in lines {
        let mut part = String::new();
        for word in line.split_whitespace() {
            if !part.is_empty() && part.width() + 1 + word.width() > width {
                wrapped.push(std::mem::take(&mut part));
            }
            if !part.is_empty() {
                part.push(' ');
            }
            part.push_str(word);
        }
        wrapped.push(part);
    }
    let page = height - 1;
    let top = top.min(wrapped.len().saturating_sub(page));
    write!(out, "\x1b[H\x1b[2J").map_err(|_| IO)?;
    for line in wrapped.iter().skip(top).take(page) {
        write!(out, "{line}\r\n").map_err(|_| IO)?;
    }
    write!(out, "\x1b[{height};1H").map_err(|_| IO)?;
    for (i, label) in [STOP, HIDE].into_iter().enumerate() {
        if i > 0 {
            write!(out, "  ").map_err(|_| IO)?;
        }
        if focus == Some(i == 0) {
            write!(out, "\x1b[7m{label}\x1b[0m").map_err(|_| IO)?;
        } else {
            write!(out, "{label}").map_err(|_| IO)?;
        }
    }
    out.flush().map_err(|_| IO)
}

pub fn run(updates: &str, result: &str) -> Result<(), &'static str> {
    let mut updates = read_fifo(updates)?;
    let mut output = pipe(result)?;
    let mut pending = Vec::new();
    let mut latest = None;
    drain(&mut updates, &mut pending, &mut latest)?;
    let mut dimensions = size()?;
    if dimensions.0 < 35 {
        return Err(IO);
    }
    let _terminal = Terminal::enter()?;
    let _mouse = Mouse::enable().map_err(|_| IO)?;
    let _paste = BracketPaste::enable().map_err(|_| IO)?;
    let mut input = io::stdin().lock();
    let mut dirty = true;
    let mut top = 0usize;
    let mut focus = None;
    let action = loop {
        if let Some(update) = &latest {
            if !update.active {
                break "finished";
            }
            if dirty {
                frame(update, dimensions, top, focus)?;
            }
        }
        let event = match read_key(&mut input).map_err(|_| IO)? {
            Key::Paste => {
                paste(&mut input).map_err(|_| IO)?;
                Key::Skip
            }
            event => event,
        };
        let redraw = drain(&mut updates, &mut pending, &mut latest)?;
        if latest.as_ref().is_some_and(|update| !update.active) {
            break "finished";
        }
        match event {
            Key::Cancel | Key::Text('q') => break "hide",
            Key::Tab => focus = Some(focus != Some(true)),
            Key::BackTab => focus = Some(focus == Some(false)),
            Key::Apply if focus == Some(true) && latest.is_some() => break "stop",
            Key::Apply => break "hide",
            Key::Stop if latest.is_some() => break "stop",
            Key::Click(x, y) if y == dimensions.1 && latest.is_some() => {
                if (1..=STOP.width()).contains(&x) {
                    break "stop";
                }
                if (STOP.width() + 3..=STOP.width() + 2 + HIDE.width()).contains(&x) {
                    break "hide";
                }
            }
            Key::Up | Key::WheelUp | Key::PageUp | Key::Start => top = 0,
            Key::Down | Key::WheelDown | Key::PageDown | Key::End => top = usize::MAX,
            _ => {}
        }
        let next = size()?;
        if next.0 < 35 {
            return Err(IO);
        }
        dirty = event != Key::Skip || dimensions != next || redraw;
        dimensions = next;
    };
    serde_json::to_writer(
        &mut output,
        &serde_json::json!({"version": 1, "action": action}),
    )
    .map_err(|_| IO)
}
