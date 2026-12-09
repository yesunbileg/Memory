//! Native projection of simple visible-text modern OpenCode JSON graphs.
//! Unknown source shapes take the established Node path before any writer
//! runs. Do not guess adapter behavior for arbitrary parts or sort ties.

use super::{
    DetachedImportError, Result,
    codex_first_rollout::sealed_archive_packet,
    opencode_json_rollout::{graph_image, name, sqlite_image},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;

#[path = "opencode_legacy_json.rs"]
mod legacy_json;
pub(super) use legacy_json::capture as capture_legacy_json;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Session {
    id: String,
    title: Option<String>,
    directory: Option<String>,
    #[serde(rename = "projectID")]
    project_id: Option<String>,
    time: Time,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Time {
    created: u64,
    updated: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Message {
    id: String,
    #[serde(rename = "sessionID")]
    session_id: String,
    role: String,
    #[serde(rename = "modelID")]
    model_id: Option<String>,
    time: Time,
}

// Parts carry provider bookkeeping fields that are not part of the visible
// archive projection. Parent IDs and edit clocks remain independently checked.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Part {
    id: String,
    #[serde(rename = "messageID")]
    message_id: Option<String>,
    #[serde(rename = "sessionID")]
    session_id: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
    updated_at: Option<u64>,
    time: Option<PartTime>,
    visibility: Option<String>,
    synthetic: Option<bool>,
    ignored: Option<bool>,
}

#[derive(Deserialize)]
struct PartTime {
    updated: Option<u64>,
}

// The adapter's localeCompare is not a byte sort for arbitrary names. The
// graph witness already produces byte-sorted paths; admit only a proven
// equivalent ordering for multipart input.
fn visible_groups(parts: Vec<Part>) -> Result<Vec<(&'static str, String, Option<u64>)>> {
    if parts.len() > 1 {
        let width = parts[0].id.len();
        if parts.iter().any(|p| {
            p.id.len() != width
                || !p
                    .id
                    .as_bytes()
                    .get(4..)
                    .is_some_and(|tail| tail.iter().all(u8::is_ascii_digit))
        }) {
            return Err(NO);
        }
    }
    let mut groups: Vec<(&'static str, String, Option<u64>)> = Vec::new();
    for part in parts {
        if part.synthetic == Some(true)
            || part.ignored == Some(true)
            || part.visibility.as_deref() == Some("hidden")
        {
            continue;
        }
        let kind = match part.kind.as_str() {
            "text" => "text",
            "reasoning" if part.visibility.as_deref() == Some("ui") => "thinking_summary",
            _ => continue,
        };
        let Some(text) = part.text.filter(|text| !text.is_empty()) else {
            continue;
        };
        let updated = part.updated_at.max(part.time.and_then(|t| t.updated));
        if let Some(clock) = updated {
            iso(clock)?;
        }
        if let Some((previous, body, clock)) = groups.last_mut() {
            if *previous == kind {
                body.push_str(&text);
                *clock = (*clock).max(updated);
                continue;
            }
        }
        groups.push((kind, text, updated));
    }
    Ok(groups)
}

fn append_groups(
    output: &mut Vec<Value>,
    groups: Vec<(&'static str, String, Option<u64>)>,
    id: &str,
    role: &str,
    created: u64,
    message_updated: Option<u64>,
    model: Option<&str>,
) -> Result<()> {
    let timestamp = iso(created)?;
    let mut counts = HashMap::<&str, usize>::new();
    for (kind, text, part_updated) in groups {
        let ordinal = counts.entry(kind).or_default();
        let native_id = if kind == "text" && *ordinal == 0 {
            id.to_owned()
        } else {
            format!("{id}:{kind}:{ordinal}")
        };
        *ordinal += 1;
        let mut row = json!({"native_id":native_id, "sequence":output.len()+1,
            "role":role,"kind":kind,"text":text,"timestamp":timestamp});
        if let Some(clock) = message_updated.max(part_updated) {
            row["updated_at"] = json!(iso(clock)?);
        }
        if let Some(model) = model {
            row["model"] = json!(model);
        }
        output.push(row);
    }
    Ok(())
}

// In this bounded epoch range a fractional IEEE double second rounds to the
// exact millisecond when Python's datetime rounds to microseconds. Outside the
// proven range or for fractional JSON numbers, choose the legacy path.
pub(super) fn iso(value: u64) -> Result<String> {
    if value >= 4_102_444_800_000 {
        // 2100-01-01
        return Err(NO);
    }
    let seconds = value / 1000;
    let mut days = seconds / 86_400;
    let mut year = 1970;
    let leap = |y| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    while days >= if leap(year) { 366 } else { 365 } {
        days -= if leap(year) { 366 } else { 365 };
        year += 1;
    }
    let months = [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 0;
    while days >= months[month] {
        days -= months[month];
        month += 1;
    }
    Ok(format!(
        "{year:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        month + 1,
        days + 1,
        (seconds / 3600) % 24,
        (seconds / 60) % 60,
        seconds % 60,
        value % 1000
    ))
}

pub(super) fn scalar(text: Option<String>) -> Option<String> {
    text.filter(|s| !s.is_empty())
}

pub(super) fn no_null(value: &[u8]) -> Result<()> {
    let root: Value = serde_json::from_slice(value).map_err(|_| NO)?;
    fn valid(v: &Value) -> bool {
        match v {
            Value::Null => false,
            Value::Array(a) => a.iter().all(valid),
            Value::Object(o) => o.values().all(valid),
            _ => true,
        }
    }
    valid(&root).then_some(()).ok_or(NO)
}
pub(super) fn decode(source: &Path, files: Vec<(PathBuf, Vec<u8>)>) -> Result<Vec<Value>> {
    let mut graph = files.into_iter();
    let (session_path, session_data) = graph.next().ok_or(NO)?;
    if session_path != source {
        return Err(NO);
    }
    let session: Session = serde_json::from_slice(&session_data).map_err(|_| NO)?;
    if session.id != name(source, "ses_")?
        || session.project_id.as_deref().is_some_and(|project| {
            source
                .parent()
                .and_then(Path::file_name)
                .and_then(|p| p.to_str())
                != Some(project)
        })
    {
        return Err(NO);
    }
    // serde Option normalizes omitted and null. The adapter distinguishes
    // null identity or time markers; the accepted shape must not contain
    // JSON null, which also avoids JS undefined-to-Python conversion drift.
    no_null(&session_data)?;
    let mut messages = Vec::new();
    let mut parts: HashMap<String, Vec<Part>> = HashMap::new();
    for (path, raw) in graph {
        no_null(&raw)?;
        if let Ok(native_id) = name(&path, "msg_") {
            let message: Message = serde_json::from_slice(&raw).map_err(|_| NO)?;
            if native_id != message.id
                || message.session_id != session.id
                || !matches!(message.role.as_str(), "user" | "assistant")
            {
                return Err(NO);
            }
            messages.push(message);
            continue;
        }
        let part_id = name(&path, "prt_")?;
        let parent = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|v| v.to_str())
            .ok_or(NO)?;
        let part: Part = serde_json::from_slice(&raw).map_err(|_| NO)?;
        if part_id != part.id
            || part.message_id.as_deref().is_some_and(|id| id != parent)
            || part
                .session_id
                .as_deref()
                .is_some_and(|id| id != session.id)
        {
            return Err(NO);
        }
        parts.entry(parent.to_owned()).or_default().push(part);
    }
    if messages.is_empty() {
        return Err(NO);
    }
    messages.sort_by_key(|m| m.time.created);
    if messages
        .windows(2)
        .any(|w| w[0].time.created == w[1].time.created)
    {
        // Node's stable JS sort preserves the locale-sensitive readdir order
        // for tied timestamps. Do not replace it with lexicographic order.
        return Err(NO);
    }
    let conversation_model = messages
        .iter()
        .find_map(|m| m.model_id.as_deref().filter(|s| !s.is_empty()))
        .map(str::to_owned);
    let mut models = Vec::new();
    let mut normalized = Vec::new();
    for message in messages {
        let found = parts.remove(&message.id).unwrap_or_default();
        let groups = visible_groups(found)?;
        let model = scalar(message.model_id);
        if !groups.is_empty() {
            if let Some(model) = &model {
                if !models.contains(model) {
                    models.push(model.clone());
                }
            }
        }
        append_groups(
            &mut normalized,
            groups,
            &message.id,
            &message.role,
            message.time.created,
            message.time.updated,
            model.as_deref(),
        )?;
    }
    if !parts.is_empty() || normalized.is_empty() {
        return Err(NO);
    }
    if let Some(model) = conversation_model {
        if !models.contains(&model) {
            models.push(model);
        }
    }
    Ok(vec![json!({
        "platform":"opencode","account":"local","external_id":session.id,
        "title":scalar(session.title),"project":scalar(session.directory),"models":models,
        "created_at":iso(session.time.created)?,"updated_at":session.time.updated.map(iso).transpose()?,
        "source_url":null,"messages":normalized
    })])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    source: PathBuf,
    fingerprint: String,
    content_sha256: String,
    #[serde(default)]
    sqlite_donor: bool,
    #[serde(default)]
    directory_batch: bool,
}

#[derive(Deserialize)]
struct DecodeVersion {
    version: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfiguredDonorRequest {
    version: u8,
    source: PathBuf,
    previous: Option<String>,
}

/// Prepare a configured-local donor from one closed, bounded SQLite image.
/// This is read-only: the caller still owns the archive lease, scope and
/// checkpoint admission. An exact replay stays on the established legacy
/// no-normalization path, and cannot become a native configured-local write.
fn prepare_configured_donor(wire: &[u8]) -> Result<Value> {
    let request: ConfiguredDonorRequest = serde_json::from_slice(wire).map_err(|_| NO)?;
    if request.version != 2
        || request.previous.as_deref().is_some_and(|p| {
            p.len() != 64
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    {
        return Err(NO);
    }
    let ((fingerprint, content_sha256), image) = sqlite_image(&request.source)?;
    let normalized = if request.previous.as_ref() == Some(&fingerprint) {
        None
    } else {
        Some(super::opencode_sqlite_decode::decode_sqlite(&image)?)
    };
    Ok(json!({
        "version": 2,
        "fingerprint": fingerprint,
        "content_sha256": content_sha256,
        "normalized": normalized
    }))
}

/// Read-only bounded decoder. It never opens an archive or writer lease.
pub fn run_private_decode(fd: &str) -> std::result::Result<Value, &'static str> {
    let inner = || -> Result<Value> {
        let wire = sealed_archive_packet(fd, "memory-opencode-decode-packet")?;
        let version: DecodeVersion = serde_json::from_slice(&wire).map_err(|_| NO)?;
        if version.version == 31 {
            return legacy_json::run(&wire);
        }
        if version.version == 2 {
            return prepare_configured_donor(&wire);
        }
        let packet: Request = serde_json::from_slice(&wire).map_err(|_| NO)?;
        if packet.version != 1 || (packet.directory_batch && !packet.sqlite_donor) {
            return Err(NO);
        }
        if packet.sqlite_donor {
            let (got, image) = sqlite_image(&packet.source)?;
            if got != (packet.fingerprint, packet.content_sha256) {
                return Err(NO);
            }
            let normalized =
                super::opencode_sqlite_decode::decode_sqlite_scope(&image, packet.directory_batch)?;
            return Ok(json!({"version":1,"normalized":normalized}));
        }
        let mut captured = Vec::new();
        let got = graph_image(&packet.source, |path, bytes| {
            captured.push((path.to_owned(), bytes));
            Ok(())
        })?;
        if got != (packet.fingerprint, packet.content_sha256) {
            return Err(NO);
        }
        Ok(json!({"version":1,"normalized":decode(&packet.source,captured)?}))
    };
    inner().map_err(|_| "opencode_decode_legacy")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_millisecond_projection_is_exact_at_epoch_and_calendar_boundaries() {
        for (clock, expected) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (1567, "1970-01-01T00:00:01.567Z"),
            (946_684_799_999, "1999-12-31T23:59:59.999Z"),
            (951_782_400_001, "2000-02-29T00:00:00.001Z"),
            (1_709_251_199_999, "2024-02-29T23:59:59.999Z"),
            (4_102_444_799_999, "2099-12-31T23:59:59.999Z"),
        ] {
            assert_eq!(iso(clock).unwrap(), expected);
        }
        assert_eq!(iso(4_102_444_800_000), Err(NO));
    }
}
