//! Bounded old-layout text-only export projection. Unknown shapes stay portable.
use super::super::opencode_json_rollout::{legacy_graph_image, name};
use super::{NO, Part, Result, append_groups, iso, scalar, visible_groups};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    source: PathBuf,
    fingerprint: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Session {
    id: String,
    title: Option<String>,
    directory: Option<String>,
    #[serde(rename = "projectID")]
    project_id: Option<String>,
    #[serde(rename = "parentID")]
    parent_id: Option<String>,
    version: Option<String>,
    slug: Option<String>,
    time: Clock,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clock {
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
    time: Clock,
    #[serde(rename = "modelID")]
    model_id: Option<String>,
    #[serde(rename = "providerID")]
    provider_id: Option<String>,
    agent: Option<String>,
    tokens: Option<Tokens>,
    cost: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tokens {
    input: Option<f64>,
    output: Option<f64>,
    reasoning: Option<f64>,
}

fn project_name(source: &Path) -> Result<&str> {
    source
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .ok_or(NO)
}

fn decode(source: &Path, captured: Vec<(PathBuf, Vec<u8>)>) -> Result<Vec<Value>> {
    let mut graph = captured.into_iter();
    let (session_path, bytes) = graph.next().ok_or(NO)?;
    if session_path != source {
        return Err(NO);
    }
    let session: Session = serde_json::from_slice(&bytes).map_err(|_| NO)?;
    if session.id != name(source, "ses_")? {
        return Err(NO);
    }
    // These are typed for the exported shape but do not enter archive normalization.
    let _ = (
        &session.project_id,
        &session.parent_id,
        &session.version,
        &session.slug,
    );
    let mut messages = Vec::new();
    let mut parts = HashMap::new();
    for (path, bytes) in graph {
        if let Ok(id) = name(&path, "msg_") {
            let message: Message = serde_json::from_slice(&bytes).map_err(|_| NO)?;
            if message.id != id
                || message.session_id != session.id
                || !matches!(message.role.as_str(), "user" | "assistant")
            {
                return Err(NO);
            }
            let _ = (&message.provider_id, &message.agent, message.cost);
            if let Some(t) = &message.tokens {
                let _ = (t.input, t.output, t.reasoning);
            }
            messages.push(message);
        } else {
            let part: Part = serde_json::from_slice(&bytes).map_err(|_| NO)?;
            let owner = path
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .ok_or(NO)?;
            if part.id != name(&path, "prt_")?
                || part.message_id.as_deref() != Some(owner)
                || part.session_id.as_deref() != Some(session.id.as_str())
            {
                return Err(NO);
            }
            parts
                .entry(owner.to_owned())
                .or_insert_with(Vec::new)
                .push(part);
        }
    }
    if messages.is_empty() {
        return Err(NO);
    }
    messages.sort_by_key(|m| m.time.created);
    if messages
        .windows(2)
        .any(|w| w[0].time.created == w[1].time.created)
    {
        return Err(NO);
    }
    let conversation_model = messages
        .iter()
        .find_map(|m| m.model_id.as_deref().filter(|s| !s.is_empty()))
        .map(str::to_owned);
    let mut models = Vec::new();
    let mut output = Vec::new();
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
            &mut output,
            groups,
            &message.id,
            &message.role,
            message.time.created,
            message.time.updated,
            model.as_deref(),
        )?;
    }
    if !parts.is_empty() || output.is_empty() {
        return Err(NO);
    }
    if let Some(model) = conversation_model {
        if !models.contains(&model) {
            models.push(model);
        }
    }
    let project = match scalar(session.directory) {
        Some(directory) => directory,
        None => match project_name(source)? {
            "global" => "~".to_owned(),
            project => format!("/{}", project.replace('-', "/")),
        },
    };
    Ok(vec![
        json!({"platform":"opencode","account":"local","external_id":session.id,
        "title":scalar(session.title),"project":project,"models":models,
        "created_at":iso(session.time.created)?,"updated_at":session.time.updated.map(iso).transpose()?,
        "source_url":null,"messages":output}),
    ])
}

pub(in crate::import_writer) fn capture(source: &Path) -> Result<((String, String), Vec<Value>)> {
    let mut captured = Vec::new();
    let first = legacy_graph_image(source, |path, raw| {
        captured.push((path.to_owned(), raw));
        Ok(())
    })?;
    let records = decode(source, captured)?;
    if legacy_graph_image(source, |_, _| Ok(()))? != first {
        return Err(NO);
    }
    Ok((first, records))
}

pub(super) fn run(wire: &[u8]) -> Result<Value> {
    let request: Request = serde_json::from_slice(wire).map_err(|_| NO)?;
    if request.version != 31
        || request.fingerprint.len() != 64
        || !request
            .fingerprint
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(NO);
    }
    let (first, records) = capture(&request.source)?;
    if first.0 != request.fingerprint {
        return Err(NO);
    }
    Ok(json!({"version":31,"fingerprint":first.0,"content_sha256":first.1,"normalized":records}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exported_null_fields_and_old_workspace_fallback() {
        let root = Path::new("/fixture/project/home-demo/storage/session");
        let source = root.join("info/ses_1.json");
        let files = vec![
            (source.clone(), br#"{"id":"ses_1","version":"1","title":null,"parentID":null,"directory":null,"projectID":"other","time":{"created":1,"updated":9}}"#.to_vec()),
            (root.join("message/ses_1/msg_1.json"), br#"{"id":"msg_1","sessionID":"ses_1","role":"user","time":{"created":2},"modelID":null,"providerID":null,"agent":null}"#.to_vec()),
            (root.join("part/ses_1/msg_1/prt_1_text.json"), br#"{"id":"prt_1_text","messageID":"msg_1","sessionID":"ses_1","type":"text","text":"hello","updatedAt":7}"#.to_vec()),
        ];
        let records = decode(&source, files.clone()).unwrap();
        assert_eq!(records[0]["project"], "/home/demo");
        assert_eq!(records[0]["title"], Value::Null);
        assert_eq!(records[0]["messages"][0]["native_id"], "msg_1");
        assert_eq!(
            records[0]["messages"][0]["updated_at"],
            "1970-01-01T00:00:00.007Z"
        );
        let mut hidden = files;
        hidden[2].1 = br#"{"id":"prt_1_text","messageID":"msg_1","sessionID":"ses_1","type":"text","text":"secret","visibility":"hidden"}"#.to_vec();
        assert!(decode(&source, hidden).is_err());
    }
}
