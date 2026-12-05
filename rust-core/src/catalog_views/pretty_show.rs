//! Python-style pretty serialization for the canonical Store-generated shape.

use super::{MAX_JSON_BYTES, project_value};
use crate::CatalogResult;
use rusqlite::Transaction;
use serde_json::Value;
use std::io::{self, Write};

const TOO_LARGE: &str = "show_too_large";
const UNSUPPORTED: &str = "unsupported_show_layout";

struct Output(Vec<u8>);

impl Write for Output {
    fn write(&mut self, value: &[u8]) -> io::Result<usize> {
        if value.len() > MAX_JSON_BYTES - self.0.len() {
            return Err(io::Error::other(TOO_LARGE));
        }
        self.0.extend_from_slice(value);
        Ok(value.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Layout<'a> {
    Chat(&'a [String], &'a [String]),
    Message(&'a [String]),
    Alternate,
    AlternateMessage,
    Plain,
}

const ALTERNATE_FIELDS: &[&str] = &[
    "title",
    "project",
    "created_at",
    "updated_at",
    "source_url",
    "models",
    "messages",
];

const ALTERNATE_MESSAGE_FIELDS: &[&str] = &[
    "native_id",
    "sequence",
    "role",
    "kind",
    "text",
    "timestamp",
    "updated_at",
    "model",
];

fn append(out: &mut Output, value: &[u8]) -> CatalogResult<()> {
    out.write_all(value).map_err(|_| TOO_LARGE)
}

fn indent(out: &mut Output, depth: usize) -> CatalogResult<()> {
    // The only generated nested structures are arrays of messages/alternates.
    const SPACES: [u8; 32] = [b' '; 32];
    if depth > SPACES.len() / 2 {
        return Err(UNSUPPORTED);
    }
    append(out, &SPACES[..depth * 2])
}

fn piece(out: &mut Output, depth: usize, previous: usize) -> CatalogResult<()> {
    append(out, if previous == 0 { b"\n" } else { b",\n" })?;
    indent(out, depth)
}

fn scalar(out: &mut Output, value: &Value) -> CatalogResult<()> {
    if value.as_number().is_some_and(|number| number.is_f64()) {
        // Python/Rust exponent rendering differs for noncanonical SQL REALs.
        return Err(UNSUPPORTED);
    }
    serde_json::to_writer(out, value).map_err(|_| TOO_LARGE)
}

fn key(out: &mut Output, name: &str) -> CatalogResult<()> {
    serde_json::to_writer(&mut *out, name).map_err(|_| TOO_LARGE)?;
    append(out, b": ")
}

fn child_layout<'a>(layout: Layout<'a>, name: &str) -> Layout<'a> {
    match (layout, name) {
        (Layout::Chat(_, messages), "messages") => Layout::Message(messages),
        (Layout::Chat(_, _), "snapshot_conflicts") => Layout::Alternate,
        (Layout::Alternate, "messages") => Layout::AlternateMessage,
        _ => Layout::Plain,
    }
}

enum Names<'a> {
    Columns(&'a [String]),
    Generated(&'static [&'static str]),
}

impl Names<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Columns(names) => names.len(),
            Self::Generated(names) => names.len(),
        }
    }

    fn at(&self, index: usize) -> &str {
        match self {
            Self::Columns(names) => &names[index],
            Self::Generated(names) => names[index],
        }
    }
}

fn ordered_names(layout: Layout<'_>) -> CatalogResult<Names<'_>> {
    match layout {
        Layout::Chat(conversation, _) => Ok(Names::Columns(conversation)),
        Layout::Message(names) => Ok(Names::Columns(names)),
        Layout::Alternate => Ok(Names::Generated(ALTERNATE_FIELDS)),
        Layout::AlternateMessage => Ok(Names::Generated(ALTERNATE_MESSAGE_FIELDS)),
        Layout::Plain => Err(UNSUPPORTED),
    }
}

fn pretty(out: &mut Output, value: &Value, layout: Layout<'_>, depth: usize) -> CatalogResult<()> {
    match value {
        Value::Array(values) => {
            append(out, b"[")?;
            for (i, item) in values.iter().enumerate() {
                piece(out, depth + 1, i)?;
                pretty(out, item, layout, depth + 1)?;
            }
            if !values.is_empty() {
                append(out, b"\n")?;
                indent(out, depth)?;
            }
            append(out, b"]")
        }
        Value::Object(values) => {
            append(out, b"{")?;
            let names = ordered_names(layout)?;
            let mut count = 0;
            for index in 0..names.len() {
                let name = names.at(index);
                if let Some(value) = values.get(name) {
                    piece(out, depth + 1, count)?;
                    key(out, name)?;
                    pretty(out, value, child_layout(layout, name), depth + 1)?;
                    count += 1;
                }
            }
            if count != values.len() {
                return Err(UNSUPPORTED);
            }
            if count > 0 {
                append(out, b"\n")?;
                indent(out, depth)?;
            }
            append(out, b"}")
        }
        _ => scalar(out, value),
    }
}

/// Return the bounded, byte-compatible legacy CLI shape from a pinned WAL
/// transaction. The actual pretty output enforces the encoded byte ceiling.
/// A separate compact-JSON dry run cannot enforce a stricter ceiling: the
/// same scalar serializer and JSON structure are used, with added whitespace.
pub fn project(tx: &Transaction<'_>, id: &str) -> CatalogResult<Vec<u8>> {
    let projection = project_value(tx, id)?;
    let mut conversation = projection.conversation_columns;
    let messages = projection.message_columns;
    for key in ["messages", "snapshot_conflicts"] {
        if !conversation.iter().any(|name| name == key) {
            conversation.push(key.to_owned());
        }
    }
    let mut encoded = Output(Vec::new());
    pretty(
        &mut encoded,
        &projection.value,
        Layout::Chat(&conversation, &messages),
        0,
    )?;
    append(&mut encoded, b"\n")?;
    Ok(encoded.0)
}
