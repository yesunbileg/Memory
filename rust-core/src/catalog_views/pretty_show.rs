//! Python-style pretty serialization for the canonical Store-generated shape.

use super::{MAX_JSON_BYTES, project_value};
use crate::CatalogResult;
use rusqlite::Transaction;
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::{Value, value::RawValue};
use std::io::{self, Write};
use std::{collections::BTreeMap, fmt};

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
    Chat(&'a [String], &'a [String], &'a str, &'a [String]),
    Message(&'a [String]),
    Plain,
}

// serde_json::Value sorts object keys in this crate. Stored JSON must instead
// retain the original Python insertion order, including nested objects and
// the last value of a duplicate key in its original position.
struct OrderedObject<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for OrderedObject<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ObjectVisitor;
        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = OrderedObject<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a stored JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields = Vec::<(String, &'de RawValue)>::new();
                let mut positions = BTreeMap::<String, usize>::new();
                while let Some((key, value)) = map.next_entry::<String, &'de RawValue>()? {
                    if let Some(&index) = positions.get(&key) {
                        fields[index].1 = value;
                    } else {
                        positions.insert(key.clone(), fields.len());
                        fields.push((key, value));
                    }
                }
                Ok(OrderedObject(fields))
            }
        }
        d.deserialize_map(ObjectVisitor)
    }
}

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
        (Layout::Chat(_, messages, _, _), "messages") => Layout::Message(messages),
        _ => Layout::Plain,
    }
}

fn pretty_stored(out: &mut Output, source: &str, depth: usize) -> CatalogResult<()> {
    let raw: &RawValue = serde_json::from_str(source).map_err(|_| UNSUPPORTED)?;
    pretty_raw(out, raw, depth)
}

fn pretty_raw(out: &mut Output, raw: &RawValue, depth: usize) -> CatalogResult<()> {
    if depth > 16 {
        return Err(UNSUPPORTED);
    }
    match raw.get().as_bytes().first() {
        Some(b'{') => {
            let OrderedObject(fields) = serde_json::from_str(raw.get()).map_err(|_| UNSUPPORTED)?;
            append(out, b"{")?;
            for (i, (name, value)) in fields.iter().enumerate() {
                piece(out, depth + 1, i)?;
                key(out, name)?;
                pretty_raw(out, value, depth + 1)?;
            }
            if !fields.is_empty() {
                append(out, b"\n")?;
                indent(out, depth)?;
            }
            append(out, b"}")
        }
        Some(b'[') => {
            let items: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(|_| UNSUPPORTED)?;
            append(out, b"[")?;
            for (i, value) in items.iter().enumerate() {
                piece(out, depth + 1, i)?;
                pretty_raw(out, value, depth + 1)?;
            }
            if !items.is_empty() {
                append(out, b"\n")?;
                indent(out, depth)?;
            }
            append(out, b"]")
        }
        _ => scalar(
            out,
            &serde_json::from_str(raw.get()).map_err(|_| UNSUPPORTED)?,
        ),
    }
}

fn pretty_conflicts(out: &mut Output, conflicts: &[String], depth: usize) -> CatalogResult<()> {
    append(out, b"[")?;
    for (i, source) in conflicts.iter().enumerate() {
        piece(out, depth + 1, i)?;
        pretty_stored(out, source, depth + 1)?;
    }
    if !conflicts.is_empty() {
        append(out, b"\n")?;
        indent(out, depth)?;
    }
    append(out, b"]")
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
            let names = match layout {
                Layout::Chat(conversation, _, _, _) => conversation,
                Layout::Message(names) => names,
                Layout::Plain => return Err(UNSUPPORTED),
            };
            let mut count = 0;
            for name in names {
                if let Some(value) = values.get(name) {
                    piece(out, depth + 1, count)?;
                    key(out, name)?;
                    match (layout, name.as_str()) {
                        (Layout::Chat(_, _, models, _), "models") => {
                            pretty_stored(out, models, depth + 1)?
                        }
                        (Layout::Chat(_, _, _, conflicts), "snapshot_conflicts") => {
                            pretty_conflicts(out, conflicts, depth + 1)?
                        }
                        _ => pretty(out, value, child_layout(layout, name), depth + 1)?,
                    }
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
        Layout::Chat(
            &conversation,
            &messages,
            &projection.models_json,
            &projection.conflicts_json,
        ),
        0,
    )?;
    append(&mut encoded, b"\n")?;
    Ok(encoded.0)
}
