//! Strict standalone donor decoder. Deserialize only the complete witnessed
//! bytes into read-only in-memory SQLite; never open the donor path as SQLite.

use super::{
    DetachedImportError, Result,
    opencode_json_decode::{iso, no_null, scalar},
};
use rusqlite::{Connection, DatabaseName, Row, params, types::ValueRef};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::{self, Cursor, Write},
};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
pub(super) const MAX_DIRECTORY_SESSIONS: usize = 16;
const MAX_MESSAGES: usize = 2048;
const MAX_PARTS: usize = 4096;
const MAX_SQL_TEXT_CELL: usize = 256 * 1024;
const MAX_SOURCE_TEXT: usize = 8 * 1024 * 1024;
const MAX_MESSAGE_TEXT: usize = 256 * 1024;
const MAX_MODEL: usize = 1024;
const MAX_NORMALIZED_PACKET: usize = 12 * 1024 * 1024;

fn db<T>(value: rusqlite::Result<T>) -> Result<T> {
    value.map_err(|_| NO)
}

fn rows<T>(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
    limit: usize,
    mut get: impl FnMut(&Row<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    let mut statement = db(connection.prepare(sql))?;
    let mut cursor = db(statement.query(parameters))?;
    let mut out = Vec::new();
    while let Some(row) = db(cursor.next())? {
        if out.len() >= limit {
            return Err(NO);
        }
        out.push(get(row)?);
    }
    Ok(out)
}

fn query<T>(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
    get: impl Fn(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    rows(connection, sql, parameters, 64, |r| db(get(r)))
}

struct TextBudget(usize);

impl TextBudget {
    fn optional(&mut self, row: &Row<'_>, column: usize) -> Result<Option<String>> {
        match db(row.get_ref(column))? {
            ValueRef::Text(raw) if raw.len() <= MAX_SQL_TEXT_CELL && raw.len() <= self.0 => {
                self.0 -= raw.len();
                Ok(Some(std::str::from_utf8(raw).map_err(|_| NO)?.to_owned()))
            }
            ValueRef::Null => Ok(None),
            _ => Err(NO),
        }
    }

    fn required(&mut self, row: &Row<'_>, column: usize) -> Result<String> {
        self.optional(row, column)?.ok_or(NO)
    }
}

fn extend_text(target: &mut String, text: &str) -> Result<()> {
    if target.len().saturating_add(text.len()) > MAX_MESSAGE_TEXT {
        return Err(NO);
    }
    target.push_str(text);
    Ok(())
}

#[derive(Default)]
struct SerializedLimit(usize);

impl Write for SerializedLimit {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_NORMALIZED_PACKET - self.0 {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Time {
    created: Option<u64>,
    updated: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    updated: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct V1Message {
    role: String,
    id: Option<String>,
    #[serde(rename = "sessionID")]
    session_id: Option<String>,
    #[serde(rename = "modelID")]
    model_id: Option<String>,
    time: Option<Time>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct V1Part {
    id: Option<String>,
    #[serde(rename = "sessionID")]
    session_id: Option<String>,
    #[serde(rename = "messageID")]
    message_id: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    text: String,
    time: Option<Update>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct V2Message {
    id: Option<String>,
    #[serde(rename = "sessionID")]
    session_id: Option<String>,
    time: Option<Time>,
    text: Option<String>,
    content: Option<Vec<V2Block>>,
    model: Option<ProviderModel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct V2Block {
    #[serde(rename = "type")]
    kind: String,
    text: String,
    time: Option<Update>,
    time_updated: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderModel {
    id: String,
    #[serde(rename = "providerID")]
    _provider_id: Option<String>,
}

fn strip<T: serde::de::DeserializeOwned>(data: &str) -> Result<T> {
    no_null(data.as_bytes())?;
    serde_json::from_str(data).map_err(|_| NO)
}

fn id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
}

fn timestamp(time: Option<u64>) -> Result<Option<String>> {
    time.map(iso).transpose()
}

fn finish_message(
    output: &mut Vec<Value>,
    models: &mut Vec<String>,
    id: &str,
    role: &str,
    text: &str,
    created: u64,
    updated: Option<u64>,
    model: Option<String>,
) -> Result<()> {
    if text.len() > MAX_MESSAGE_TEXT || model.as_ref().is_some_and(|m| m.len() > MAX_MODEL) {
        return Err(NO);
    }
    let mut row = json!({"native_id":id, "sequence":output.len()+1, "role":role,
        "kind":"text","text":text,"timestamp":iso(created)?});
    if let Some(clock) = timestamp(updated)? {
        row["updated_at"] = json!(clock);
    }
    if let Some(model) = scalar(model) {
        row["model"] = json!(model);
        if !models.contains(&model) {
            models.push(model);
        }
    }
    output.push(row);
    Ok(())
}

fn ordinary_table(connection: &Connection, name: &str) -> Result<bool> {
    let hits = query(
        connection,
        "SELECT type FROM pragma_table_list WHERE schema='main' AND name=?",
        [name],
        |r| r.get::<_, String>(0),
    )?;
    match hits.as_slice() {
        [] => Ok(false),
        [kind] if kind == "table" => {
            if !query(
                connection,
                "SELECT name FROM pragma_table_xinfo(?) WHERE hidden<>0",
                [name],
                |r| r.get::<_, String>(0),
            )?
            .is_empty()
            {
                return Err(NO);
            }
            Ok(true)
        }
        _ => Err(NO),
    }
}

struct Session {
    id: String,
    project_id: Option<String>,
    parent: Option<String>,
    directory: Option<String>,
    title: Option<String>,
    created: u64,
    updated: Option<u64>,
    model: Option<String>,
}

fn sessions(
    connection: &Connection,
    v2: bool,
    budget: &mut TextBudget,
    batch: bool,
) -> Result<Vec<Session>> {
    let sql = if v2 {
        "SELECT id,project_id,parent_id,directory,title,time_created,time_updated,model FROM main.session_v2 ORDER BY time_created DESC,id LIMIT ?"
    } else {
        "SELECT id,project_id,parent_id,directory,title,time_created,time_updated,NULL FROM main.session ORDER BY time_created DESC,id LIMIT ?"
    };
    let cap = if batch { MAX_DIRECTORY_SESSIONS } else { 1 };
    let result = rows(connection, sql, [cap as i64 + 1], cap, |r| {
        Ok(Session {
            id: budget.required(r, 0)?,
            project_id: budget.optional(r, 1)?,
            parent: budget.optional(r, 2)?,
            directory: budget.optional(r, 3)?,
            title: budget.optional(r, 4)?,
            created: db(r.get(5))?,
            updated: db(r.get(6))?,
            model: budget.optional(r, 7)?,
        })
    })?;
    let mut unique = HashSet::new();
    if result.is_empty()
        || result
            .iter()
            .any(|row| !id_ok(&row.id) || row.parent.is_some() || !unique.insert(&row.id))
    {
        return Err(NO);
    }
    Ok(result)
}

fn workspace(
    connection: &Connection,
    session: &Session,
    v2: bool,
    budget: &mut TextBudget,
) -> Result<Option<String>> {
    let directory = scalar(session.directory.clone());
    let Some(key) = session
        .project_id
        .as_deref()
        .filter(|key| !v2 || !key.is_empty())
    else {
        return Ok(directory);
    };
    let matching = rows(
        connection,
        "SELECT id,worktree FROM main.project WHERE id=? LIMIT 2",
        [key],
        2,
        |r| Ok((budget.required(r, 0)?, budget.optional(r, 1)?)),
    )?;
    match matching.as_slice() {
        [] => Ok(directory),
        [(id, workspace)] if id == key => Ok(directory.or_else(|| scalar(workspace.clone()))),
        _ => Err(NO),
    }
}

fn v1(
    connection: &Connection,
    session: &Session,
    output: &mut Vec<Value>,
    models: &mut Vec<String>,
    budget: &mut TextBudget,
) -> Result<()> {
    let messages = rows(
        connection,
        "SELECT id,session_id,time_created,time_updated,data FROM main.message
         WHERE session_id=?1 ORDER BY session_id,time_created,id LIMIT ?2",
        params![session.id, MAX_MESSAGES as i64 + 1],
        MAX_MESSAGES,
        |r| {
            Ok((
                budget.required(r, 0)?,
                budget.required(r, 1)?,
                db(r.get::<_, u64>(2))?,
                db(r.get::<_, Option<u64>>(3))?,
                budget.required(r, 4)?,
            ))
        },
    )?;
    // The legacy adapter orders parts by message_id,id, then groups by
    // exact source ID. Read that same bounded order once rather than scanning
    // the entire donor part table for each message in an unindexed snapshot.
    let parts = rows(
        connection,
        "SELECT id,message_id,session_id,time_updated,data FROM main.part
         WHERE message_id IN (SELECT id FROM main.message WHERE session_id=?1)
         ORDER BY message_id,id LIMIT ?2",
        params![session.id, MAX_PARTS as i64 + 1],
        MAX_PARTS,
        |r| {
            Ok((
                budget.required(r, 0)?,
                budget.required(r, 1)?,
                budget.required(r, 2)?,
                db(r.get::<_, Option<u64>>(3))?,
                budget.required(r, 4)?,
            ))
        },
    )?;
    let mut parts_by_message = HashMap::<_, Vec<_>>::new();
    for (pid, message, sid, clock, raw) in parts {
        parts_by_message
            .entry(message)
            .or_default()
            .push((pid, sid, clock, raw));
    }
    let mut ids = HashSet::new();
    let mut physical_clock = None;
    for (id, owner, row_created, row_updated, source) in messages {
        if owner != session.id
            || !id_ok(&id)
            || !ids.insert(id.clone())
            || physical_clock.is_some_and(|old| old >= row_created)
        {
            return Err(NO);
        }
        // v1 orders by SQL's creation clock, not a JSON override. Reject
        // collated ID tiebreaking, but preserve any explicit projection clock.
        physical_clock = Some(row_created);
        let input: V1Message = strip(&source)?;
        if !matches!(input.role.as_str(), "user" | "assistant")
            || input.id.as_ref().is_some_and(|i| i != &id)
            || input.session_id.as_ref().is_some_and(|i| i != &session.id)
        {
            return Err(NO);
        }
        let created = input
            .time
            .as_ref()
            .and_then(|t| t.created)
            .unwrap_or(row_created);
        let mut updated = row_updated.max(input.time.and_then(|t| t.updated));
        let parts = parts_by_message.remove(&id).ok_or(NO)?;
        let mut text = String::new();
        let mut previous = None::<String>;
        for (pid, sid, clock, raw) in parts {
            let part: V1Part = strip(&raw)?;
            if sid != session.id
                || !id_ok(&pid)
                || previous.as_ref().is_some_and(|old| old >= &pid)
                || part.id.as_ref().is_some_and(|want| want != &pid)
                || part.message_id.as_ref().is_some_and(|want| want != &id)
                || part
                    .session_id
                    .as_ref()
                    .is_some_and(|want| want != &session.id)
                || part.kind != "text"
                || part.text.is_empty()
            {
                return Err(NO);
            }
            previous = Some(pid);
            extend_text(&mut text, &part.text)?;
            updated = updated.max(clock).max(part.time.and_then(|t| t.updated));
        }
        finish_message(
            output,
            models,
            &id,
            &input.role,
            &text,
            created,
            updated,
            input.model_id,
        )?;
    }
    if !parts_by_message.is_empty() {
        return Err(NO);
    }
    Ok(())
}

fn v2(
    connection: &Connection,
    session: &Session,
    output: &mut Vec<Value>,
    models: &mut Vec<String>,
    budget: &mut TextBudget,
) -> Result<()> {
    let model = session
        .model
        .as_deref()
        .map(strip::<ProviderModel>)
        .transpose()?
        .map(|m| m.id);
    if model.as_ref().is_some_and(|m| m.len() > MAX_MODEL) {
        return Err(NO);
    }
    let rows = rows(
        connection,
        "SELECT id,session_id,type,seq,time_created,time_updated,data FROM main.session_message
         WHERE session_id=?1 ORDER BY session_id,seq LIMIT ?2",
        params![session.id, MAX_MESSAGES as i64 + 1],
        MAX_MESSAGES,
        |r| {
            Ok((
                budget.required(r, 0)?,
                budget.required(r, 1)?,
                budget.required(r, 2)?,
                db(r.get::<_, u64>(3))?,
                db(r.get::<_, u64>(4))?,
                db(r.get::<_, Option<u64>>(5))?,
                budget.required(r, 6)?,
            ))
        },
    )?;
    let mut ids = HashSet::new();
    let mut ordinal = None;
    let mut blocks_count = 0;
    for (id, owner, role, seq, row_created, row_updated, source) in rows {
        if owner != session.id
            || !id_ok(&id)
            || !ids.insert(id.clone())
            || ordinal.is_some_and(|old| old >= seq)
        {
            return Err(NO);
        }
        // v2 order is source sequence, even when wall clocks go backwards.
        ordinal = Some(seq);
        let input: V2Message = strip(&source)?;
        if input.id.as_ref().is_some_and(|i| i != &id)
            || input.session_id.as_ref().is_some_and(|i| i != &session.id)
        {
            return Err(NO);
        }
        let created = input
            .time
            .as_ref()
            .and_then(|t| t.created)
            .unwrap_or(row_created);
        let mut updated = row_updated.max(input.time.and_then(|t| t.updated));
        let mut text = String::new();
        let chosen = match role.as_str() {
            "user" if input.content.is_none() && input.model.is_none() => {
                text = input.text.ok_or(NO)?;
                None
            }
            "assistant" if input.text.is_none() => {
                let blocks = input.content.ok_or(NO)?;
                blocks_count += blocks.len();
                if blocks_count > MAX_PARTS {
                    return Err(NO);
                }
                for block in blocks {
                    if block.kind != "text" || block.text.is_empty() {
                        return Err(NO);
                    }
                    extend_text(&mut text, &block.text)?;
                    updated = updated
                        .max(block.time_updated)
                        .max(block.time.and_then(|t| t.updated));
                }
                input.model.map(|m| m.id).or_else(|| model.clone())
            }
            _ => return Err(NO),
        };
        if text.is_empty() {
            return Err(NO);
        }
        finish_message(output, models, &id, &role, &text, created, updated, chosen)?;
    }
    if let Some(model) = scalar(model) {
        if !models.contains(&model) {
            models.push(model);
        }
    }
    Ok(())
}

pub(super) fn decode_sqlite(image: &[u8]) -> Result<Vec<Value>> {
    decode_sqlite_scope(image, false)
}

pub(super) fn decode_sqlite_scope(image: &[u8], batch: bool) -> Result<Vec<Value>> {
    let mut connection = db(Connection::open_in_memory())?;
    db(connection.deserialize_read_exact(
        DatabaseName::Main,
        Cursor::new(image),
        image.len(),
        true,
    ))?;
    db(connection.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; BEGIN;",
    ))?;
    if !query(
        &connection,
        "SELECT name FROM main.sqlite_schema WHERE type IN ('view','trigger')
        OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%') LIMIT 1",
        [],
        |r| r.get::<_, String>(0),
    )?
    .is_empty()
        || !ordinary_table(&connection, "project")?
    {
        return Err(NO);
    }
    let v2 = ordinary_table(&connection, "session_v2")?;
    if v2 != ordinary_table(&connection, "session_message")?
        || (!v2
            && (!ordinary_table(&connection, "session")?
                || !ordinary_table(&connection, "message")?
                || !ordinary_table(&connection, "part")?))
    {
        return Err(NO);
    }
    // Prepare the complete session field projection used by Node even
    // though the archive does not retain tokens, slug or provenance fields.
    let session_schema = if v2 {
        "SELECT id,project_id,parent_id,slug,directory,title,version,summary_additions,
         summary_deletions,summary_files,cost,tokens_input,tokens_output,tokens_reasoning,
         model,agent,time_created,time_updated FROM main.session_v2 WHERE 0"
    } else {
        "SELECT id,project_id,parent_id,slug,directory,title,version,summary_additions,
         summary_deletions,summary_files,time_created,time_updated FROM main.session WHERE 0"
    };
    drop(db(connection.prepare(session_schema))?);
    drop(db(
        connection.prepare("SELECT id,worktree FROM main.project WHERE 0")
    )?);
    let mut budget = TextBudget(MAX_SOURCE_TEXT);
    let session_rows = sessions(&connection, v2, &mut budget, batch)?;
    let mut known_ids = HashSet::new();
    let mut normalized = Vec::new();
    for session in session_rows {
        let mut messages = Vec::new();
        let mut models = Vec::new();
        if v2 {
            self::v2(
                &connection,
                &session,
                &mut messages,
                &mut models,
                &mut budget,
            )?;
        } else {
            self::v1(
                &connection,
                &session,
                &mut messages,
                &mut models,
                &mut budget,
            )?;
        }
        if messages.is_empty() {
            if !batch {
                return Err(NO);
            }
            // Portable v1 keeps metadata-only sessions; v2 drops them.
            if v2 {
                continue;
            }
        }
        for m in &messages {
            if !known_ids.insert(m["native_id"].as_str().ok_or(NO)?.to_owned())
                || known_ids.len() > MAX_MESSAGES
            {
                return Err(NO);
            }
        }
        let project = workspace(&connection, &session, v2, &mut budget)?;
        normalized.push(json!({
            "platform":"opencode","account":"local","external_id":session.id,
            "title":scalar(session.title),"project":project,"models":models,
            "created_at":iso(session.created)?,"updated_at":timestamp(session.updated)?,
            "source_url":null,"messages":messages
        }));
    }
    if normalized.is_empty() {
        return Err(NO);
    }
    serde_json::to_writer(&mut SerializedLimit::default(), &normalized).map_err(|_| NO)?;
    Ok(normalized)
}
