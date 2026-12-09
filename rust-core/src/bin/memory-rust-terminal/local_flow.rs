//! Terminal-owned status screens for the ordinary local-only Mem session.

use crate::{
    archive_picker::{BracketPaste, Key, paste, read_key},
    inline_reader::{Terminal, packet_bytes, size},
    provider_picker::{Mouse, pipe},
};
use serde::Deserialize;
use std::io::{self, Write};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Counts {
    version: u8,
    total: u64,
    syncable: u64,
    done: u64,
}

struct Row {
    text: String,
    action: Option<usize>,
}

const FLOW_ACTIONS: [&str; 3] = ["Холболт", "Чатууд", "/sync"];
const CONNECT_ACTIONS: [&str; 2] = ["Notebook үүсгэх", "Бэлэн notebook"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectionDetails {
    version: u8,
    lines: Vec<String>,
}

enum Screen {
    Flow(Counts),
    Connect(ConnectionDetails),
}

impl Screen {
    fn title(&self) -> &'static str {
        match self {
            Self::Flow(_) => "Ажлын урсгал",
            Self::Connect(_) => "Холболт",
        }
    }

    fn actions(&self) -> &'static [&'static str] {
        match self {
            Self::Flow(_) => &FLOW_ACTIONS,
            Self::Connect(_) => &CONNECT_ACTIONS,
        }
    }

    fn layout(&self, width: usize) -> Vec<Row> {
        match self {
            Self::Flow(counts) => map(counts, width, false),
            Self::Connect(details) => {
                let mut rows = details
                    .lines
                    .iter()
                    .flat_map(|line| {
                        wrap(line, width)
                            .into_iter()
                            .map(|text| Row { text, action: None })
                    })
                    .collect::<Vec<_>>();
                rows.extend(self.actions().iter().enumerate().map(|(i, label)| Row {
                    text: format!("  [{label}]"),
                    action: Some(i),
                }));
                rows
            }
        }
    }
}

fn grouped(n: u64) -> String {
    let s = n.to_string();
    let mut result = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i != 0 && (s.len() - i) % 3 == 0 {
            result.push(',');
        }
        result.push(ch);
    }
    result
}

pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            if !line.is_empty() && line.width() + 1 + word.width() > width {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            for ch in word.chars() {
                if line.width() + ch.width().unwrap_or(0) > width {
                    lines.push(std::mem::take(&mut line));
                }
                line.push(ch);
            }
        }
        lines.push(line);
    }
    lines
}

fn map(counts: &Counts, width: usize, read_only: bool) -> Vec<Row> {
    let sync = if read_only {
        "NotebookLM: sync unavailable in this read-only session.".to_owned()
    } else {
        format!(
            "NotebookLM тохируулаагүй · /setup\n{}/{} чат нийтлэгдсэн",
            grouped(counts.done),
            grouped(counts.syncable)
        )
    };
    map_with_sync(counts, width, read_only, &sync)
}

// Read-only flow never inherits the effectful packet view’s action buttons.
fn map_with_sync(counts: &Counts, width: usize, read_only: bool, sync: &str) -> Vec<Row> {
    let mut rows = Vec::new();
    let archive = format!("{} чат", grouped(counts.total));
    for (card, (title, desc, status, action)) in [
        (
            "Веб чатууд",
            "ChatGPT · Claude · Gemini\nBrave дээр чатаа сонгоод Sync now дар.",
            "",
            Some(0),
        ),
        (
            "Codex · OpenCode",
            "Stop / idle hook тухайн session-ийг хадгална.",
            "",
            None,
        ),
        (
            "Локал архив",
            "SQLite-д чатын эх агуулга хадгалагдана.",
            &archive,
            Some(1),
        ),
        (
            "NotebookLM sync",
            "/sync өөрчлөгдсөн Markdown хэсгүүдийг NotebookLM-д бүтнээр нь байршуулна.",
            sync,
            Some(2),
        ),
        (
            "Асуух",
            "NotebookLM-ийн бэлэн эхээс хариулна.\nmem · асуултаа бичээд Enter\nMCP · memory_ask",
            "",
            None,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        if card > 0 {
            let edge = match card {
                1 => "    └─ мөн хадгална",
                2 => "    ├─↓",
                _ => "    ↓",
            };
            rows.push(Row {
                text: edge.to_owned(),
                action: None,
            });
        }
        rows.push(Row {
            text: format!("■ {title}"),
            action: None,
        });
        for body in [desc, status].into_iter().filter(|v| !v.is_empty()) {
            rows.extend(wrap(body, width - 3).into_iter().map(|line| Row {
                text: format!("  {line}"),
                action: None,
            }));
        }
        if let Some(index) = action.filter(|_| !read_only) {
            rows.push(Row {
                text: format!("  [{}]", FLOW_ACTIONS[index]),
                action,
            });
        }
    }
    rows
}

/// Admit configured Markdown flow only when its zero published coverage
/// follows from the committed archive without inspecting provider state.
pub(super) fn configured_flow_available(tx: &rusqlite::Transaction<'_>) -> bool {
    use memory_rust_catalog::archive_status::optional_setting;
    use serde_json::Value;

    let inactive = |key| match optional_setting(tx, key) {
        Some(None | Some(Value::Null | Value::Bool(false))) => true,
        Some(Some(Value::String(value))) => value.is_empty(),
        Some(Some(Value::Object(value))) => value.is_empty(),
        _ => false,
    };
    let configured = matches!(
        optional_setting(tx, "notebook_id"),
        Some(Some(Value::String(value))) if !value.trim().is_empty()
    );
    configured
        && inactive("cold_archive_plan")
        && inactive("docs_web_session")
        && tx
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM main.source_map)
                 AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema
                     WHERE name IN ('google_docs_parts','google_docs_publications'))",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
}

/// Project only from the caller’s admitted local read transaction. Configuration
/// comes from that owner’s existing admission; do not load auth or provider state.
pub(super) fn admitted_flow_rows(
    tx: &rusqlite::Transaction<'_>,
    width: usize,
    offline: bool,
    unbound: bool,
) -> Result<Vec<String>, &'static str> {
    use memory_rust_catalog::archive_status::optional_setting;
    use serde_json::Value;

    let (total, populated, unmapped): (u64, u64, bool) = tx
        .query_row(
            "SELECT (SELECT count(*) FROM main.conversations),
                    (SELECT count(*) FROM main.conversations c WHERE EXISTS
                        (SELECT 1 FROM main.messages m WHERE m.conversation_id=c.id)),
                    NOT EXISTS(SELECT 1 FROM main.source_map)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|_| "local_flow_read_unavailable")?;
    let no_cold_plan = match optional_setting(tx, "cold_archive_plan") {
        Some(None | Some(Value::Null | Value::Bool(false))) => true,
        Some(Some(Value::Object(plan))) => plan.is_empty(),
        _ => false,
    };
    let configured_zero = !offline && !unbound && configured_flow_available(tx);
    let sync = if configured_zero {
        "NotebookLM тохируулсан · /check"
    } else if !unbound {
        "NotebookLM холболтын төлөв баталгаажаагүй"
    } else if offline {
        "NotebookLM тохируулаагүй"
    } else {
        "NotebookLM тохируулаагүй · /setup"
    };
    // With no source_map row, no managed source (including Docs) is
    // attributable to the archive. Do not infer coverage from orphan rows.
    let coverage = if (unbound && unmapped && no_cold_plan) || configured_zero {
        format!("0/{} чат нийтлэгдсэн", grouped(populated))
    } else {
        "Нийтлэгдсэн чатын тоо баталгаажаагүй".into()
    };
    let sync = format!("{sync}\n{coverage}");
    let counts = Counts {
        version: 1,
        total,
        syncable: populated,
        done: 0,
    };
    let mut rows = Vec::new();
    if offline {
        rows.push("Memory | local archive flow".into());
    }
    rows.extend([
        format!(
            "{} чат · {} chats have messages",
            grouped(total),
            grouped(populated)
        ),
        if offline {
            "Read-only snapshot. Provider operations are unavailable."
        } else if !unbound {
            "Read-only local flow. Provider checks are not run here."
        } else {
            "Read-only local flow. Provider operations are unavailable here."
        }
        .into(),
    ]);
    rows.extend(
        map_with_sync(&counts, width.max(24), true, &sync)
            .into_iter()
            .map(|row| row.text),
    );
    if offline {
        rows.push("Enter: browse  /dashboard: status  /archive: chats".into());
    }
    Ok(read_rows(&rows, width))
}

/// Wrap locally projected rows without changing literal whitespace in paths.
pub(super) fn read_rows(rows: &[String], width: usize) -> Vec<String> {
    let width = width.max(2);
    let mut result = Vec::new();
    for row in rows {
        for paragraph in row.split('\n') {
            let mut line = String::new();
            let mut cells = 0;
            for ch in paragraph.chars() {
                let ch = if ch.is_control() { '�' } else { ch };
                let n = ch.width().unwrap_or(0);
                if cells + n > width {
                    result.push(std::mem::take(&mut line));
                    cells = 0;
                }
                line.push(ch);
                cells += n;
            }
            result.push(line);
        }
    }
    result
}

fn visible_top(rows: &[Row], selection: usize, top: usize, page: usize) -> usize {
    let button = rows.iter().position(|row| row.action == Some(selection));
    button.map_or(top, |line| {
        if line < top {
            line
        } else if line >= top + page {
            line + 1 - page
        } else {
            top
        }
    })
}

fn paint(
    header: &str,
    rows: &[Row],
    height: usize,
    top: usize,
    selection: usize,
) -> io::Result<()> {
    let mut out = io::stdout().lock();
    write!(out, "\x1b[H\x1b[2J\x1b[1m{header}\x1b[0m\r\n")?;
    for row in rows.iter().skip(top).take(height - 2) {
        let color = match row.action {
            Some(i) if i == selection => "\x1b[7m",
            Some(_) => "\x1b[36m",
            None if row.text.starts_with('■') => "\x1b[1;36m",
            None => "\x1b[0m",
        };
        write!(out, "{color}{}\x1b[0m\r\n", row.text)?;
    }
    write!(out, "\x1b[{height};1HTab/Enter · ↑↓ PgUp/PgDn")?;
    out.flush()
}

pub fn run(request_fd: &str, result_fd: &str, connect: bool) -> Result<(), &'static str> {
    let screen = if connect {
        let details: ConnectionDetails = serde_json::from_slice(&packet_bytes(request_fd, 8192)?)
            .map_err(|_| "invalid_local_status")?;
        if details.version != 1
            || !(1..=12).contains(&details.lines.len())
            || details
                .lines
                .iter()
                .any(|line| line.len() > 2048 || line.chars().any(char::is_control))
        {
            return Err("invalid_local_status");
        }
        Screen::Connect(details)
    } else {
        let counts: Counts = serde_json::from_slice(&packet_bytes(request_fd, 512)?)
            .map_err(|_| "invalid_local_flow")?;
        if counts.version != 1 || counts.done > counts.syncable || counts.syncable > counts.total {
            return Err("invalid_local_flow");
        }
        Screen::Flow(counts)
    };
    let title = screen.title();
    let header = format!("{title}  [Esc]");
    let actions = screen.actions();
    let mut output = pipe(result_fd)?;
    let mut dimensions = size()?;
    let mut rows = screen.layout(dimensions.0);
    let _terminal = Terminal::enter()?;
    let _mouse = Mouse::enable().map_err(|_| "local_flow_output_unavailable")?;
    let _paste = BracketPaste::enable().map_err(|_| "local_flow_output_unavailable")?;
    let mut input = io::stdin().lock();
    let mut dirty = true;
    let mut top = 0usize;
    let mut selected = 0usize;
    let choice = loop {
        let page = dimensions.1 - 2;
        let last = rows.len().saturating_sub(page);
        top = top.min(last);
        if dirty {
            paint(&header, &rows, dimensions.1, top, selected)
                .map_err(|_| "local_flow_output_unavailable")?;
        }
        let event = read_key(&mut input).map_err(|_| "local_flow_input_unavailable")?;
        match event {
            Key::Cancel | Key::Text('q') => break None,
            Key::Click(x, 1) if (title.width() + 3..=header.width()).contains(&x) => break None,
            Key::Click(x, y) if (2..dimensions.1).contains(&y) => {
                if let Some(Some(action)) = rows.get(top + y - 2).map(|row| row.action) {
                    if (3..=actions[action].width() + 4).contains(&x) {
                        break Some(action);
                    }
                }
            }
            Key::Paste => {
                paste(&mut input).map_err(|_| "local_flow_input_unavailable")?;
            }
            Key::Apply => {
                let new_top = visible_top(&rows, selected, top, page);
                if new_top == top {
                    break Some(selected);
                }
                top = new_top;
            }
            Key::Tab | Key::BackTab => {
                selected = (selected
                    + if event == Key::Tab {
                        1
                    } else {
                        actions.len() - 1
                    })
                    % actions.len();
                top = visible_top(&rows, selected, top, page);
            }
            Key::Up | Key::WheelUp => top = top.saturating_sub(3),
            Key::Down | Key::WheelDown => top = top.saturating_add(3),
            Key::PageUp => top = top.saturating_sub(page),
            Key::PageDown => top = top.saturating_add(page),
            Key::Start => top = 0,
            Key::End => top = last,
            _ => {}
        }
        let next = size()?;
        if next.0 != dimensions.0 {
            rows = screen.layout(next.0);
        }
        dirty = event != Key::Skip || dimensions != next;
        dimensions = next;
    };
    serde_json::to_writer(
        &mut output,
        &serde_json::json!({"version": 1, "selected": choice}),
    )
    .map_err(|_| "local_flow_result_unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_flow_only_projects_zero_coverage_from_unmapped_markdown_archive() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE source_map(source_id TEXT);
             CREATE TABLE conversations(id TEXT PRIMARY KEY);
             CREATE TABLE messages(conversation_id TEXT);
             INSERT INTO settings VALUES ('notebook_id', json_quote('fixture'));
             INSERT INTO conversations VALUES ('populated'), ('empty');
             INSERT INTO messages VALUES ('populated');",
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        assert!(configured_flow_available(&tx));
        let rows = admitted_flow_rows(&tx, 53, false, false).unwrap();
        assert!(rows.iter().any(|row| row.contains("0/1 чат нийтлэгдсэн")));
        assert!(
            rows.iter()
                .any(|row| row.contains("NotebookLM тохируулсан · /check"))
        );

        tx.execute("INSERT INTO source_map VALUES ('old')", [])
            .unwrap();
        assert!(!configured_flow_available(&tx));
        let rows = admitted_flow_rows(&tx, 53, false, false).unwrap();
        assert!(!rows.iter().any(|row| row.contains("0/1 чат нийтлэгдсэн")));
        tx.execute("DELETE FROM source_map", []).unwrap();
        tx.execute("CREATE TABLE google_docs_publications(id TEXT)", [])
            .unwrap();
        assert!(!configured_flow_available(&tx));
        tx.execute("DROP TABLE google_docs_publications", [])
            .unwrap();
        tx.execute(
            r#"INSERT INTO settings VALUES ('cold_archive_plan', '{"active":true}')"#,
            [],
        )
        .unwrap();
        assert!(!configured_flow_available(&tx));
    }

    #[test]
    fn map_keeps_complete_local_counts_and_stable_action_indexes() {
        let counts = Counts {
            version: 1,
            total: 1_002,
            syncable: 992,
            done: 17,
        };
        for width in [53, 99, 139] {
            let rows = map(&counts, width, false);
            assert!(rows.iter().all(|row| row.text.width() <= width));
            assert!(rows.iter().any(|row| row.text.contains("1,002 чат")));
            assert!(
                rows.iter()
                    .any(|row| row.text.contains("17/992 чат нийтлэгдсэн"))
            );
            assert_eq!(
                rows.iter().filter_map(|row| row.action).collect::<Vec<_>>(),
                [0, 1, 2]
            );
            let button = rows.iter().position(|row| row.action == Some(2)).unwrap();
            assert_eq!(visible_top(&rows, 2, 0, 4), button + 1 - 4);
        }
    }
}
