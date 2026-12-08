//! Local build execution on an already-leased archive transaction.
//! This module does not open an archive, acquire a lease, commit the outer
//! transaction, write a raw export, or produce outbound/upload bytes.
#[path = "local_archive_compact_clock.rs"]
pub mod compact_clock;

use rusqlite::{
    Connection, DatabaseName, OptionalExtension, Transaction, TransactionState, params,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt::Write as _, fs::File, os::unix::fs::MetadataExt};

const REVISIONS: &str = include_str!("../../src/ai_memory/archive-schema-revisions.sql");

const BASE: &str = include_str!("../../src/ai_memory/archive-schema-v1.sql");
const ERROR: &str = "native_build_unavailable";
const MAX_BYTES: usize = 32 * 1024 * 1024;
const FIELDS: [&str; 10] = [
    "id",
    "external_id",
    "platform",
    "account",
    "title",
    "models",
    "project",
    "created_at",
    "updated_at",
    "source_url",
];
pub type PrivateProjection = Vec<(String, String)>;

fn table_contract(db: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = db.prepare(
        "SELECT name,sql FROM main.sqlite_schema WHERE type='table'
         AND name IN ('conversations','messages','segments','segment_messages','segment_metadata')
         AND length(sql)<=4096 ORDER BY name COLLATE BINARY",
    )?;
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

struct Message {
    conversation: String,
    sequence: i64,
    role: String,
    kind: String,
    stamp: Option<String>,
    text: String,
}

pub(crate) fn metadata(tx: &Connection, segment: &str, conversation: &str) -> Option<Value> {
    let frozen: Option<String> = tx
        .query_row(
            "SELECT metadata FROM main.segment_metadata WHERE segment_id=?1 AND conversation_id=?2",
            [segment, conversation],
            |r| r.get(0),
        )
        .optional()
        .ok()?;
    let value: Value = match frozen {
        Some(frozen) => serde_json::from_str(&frozen).ok()?,
        None => tx.query_row(
            "SELECT id,external_id,platform,account,title,models,project,created_at,updated_at,source_url
             FROM main.conversations WHERE id=?1",
            [conversation],
            |row| {
                let fields: Vec<Option<String>> = (0..10).map(|i| row.get(i)).collect::<Result<_,_>>()?;
                let mut object = serde_json::Map::new();
                for (key, field) in FIELDS.into_iter().zip(fields) {
                    let value = if key == "models" {
                        field.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or(Value::Null)
                    } else {
                        field.map_or(Value::Null, Value::String)
                    };
                    object.insert(key.into(), value);
                }
                Ok(Value::Object(object))
            },
        ).ok()?,
    };
    if value["id"].as_str() != Some(conversation)
        || FIELDS.iter().any(|key| match (*key, value.get(*key)) {
            ("models", Some(Value::Array(models))) => !models.iter().all(Value::is_string),
            ("models", _) => true,
            (_, Some(Value::Null | Value::String(_))) => false,
            _ => true,
        })
    {
        return None;
    }
    Some(value)
}

fn yaml_field(value: &Value) -> String {
    if let Value::Array(list) = value {
        // Python json.dumps uses a space after array separators.
        format!(
            "[{}]",
            list.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        value.to_string()
    }
}

fn render(tx: &Connection, id: &str, created: &str, budget: usize) -> Option<String> {
    let mut stmt = tx
        .prepare(
            "SELECT m.conversation_id,m.sequence,m.role,m.kind,m.timestamp,m.text
           FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
           JOIN main.conversations c ON c.id=m.conversation_id WHERE sm.segment_id=?1
           ORDER BY sm.position",
        )
        .ok()?;
    let rows: Vec<_> = stmt
        .query_map([id], |r| {
            Ok(Message {
                conversation: r.get(0)?,
                sequence: r.get(1)?,
                role: r.get(2)?,
                kind: r.get(3)?,
                stamp: r.get(4)?,
                text: r.get(5)?,
            })
        })
        .ok()?
        .collect::<Result<_, _>>()
        .ok()?;
    let mut groups = BTreeMap::<&str, Vec<&Message>>::new();
    for row in &rows {
        groups.entry(&row.conversation).or_default().push(row);
    }
    for members in groups.values_mut() {
        members.sort_by_key(|row| std::cmp::Reverse(row.sequence));
    }
    let mut summaries = BTreeMap::<&str, Value>::new();
    let mut markdown = format!(
        "---\nschema: 1\nsegment_id: {id}\ncreated_at: {}\ntimezone: Asia/Ulaanbaatar\n---\n\n# {id}\n\n",
        json!(created)
    );
    let mut previous = None;
    for (index, slot) in rows.iter().enumerate() {
        if index > 0 {
            markdown.push('\n');
        }
        let key = slot.conversation.as_str();
        let row = groups.get_mut(key)?.pop()?;
        if previous != Some(key) {
            if !summaries.contains_key(key) {
                summaries.insert(key, metadata(tx, id, key)?);
            }
            let values = &summaries[key];
            write!(markdown, "## {key}\n\n```yaml\n").ok()?;
            for field in FIELDS {
                let name = if field == "id" {
                    "conversation_id"
                } else {
                    field
                };
                writeln!(markdown, "{name}: {}", yaml_field(&values[field])).ok()?;
            }
            markdown.push_str("```\n\n");
            previous = Some(key);
        }
        let role = match row.role.as_str() {
            "user" => "User",
            "assistant" => "Assistant",
            _ => return None,
        };
        let kind = match row.kind.as_str() {
            "text" => "",
            "progress" => " · Progress",
            "thinking_summary" => " · Thinking Summary",
            _ => return None,
        };
        if row.sequence <= 0 {
            return None;
        }
        write!(
            markdown,
            "### {key} · {:04} · {role}{kind} · {}\n\n{}\n\n---\n",
            row.sequence,
            row.stamp
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Unknown"),
            row.text,
        )
        .ok()?;
        if markdown.len() > budget {
            return None;
        }
    }
    Some(markdown)
}

/// Digest witness only. No raw original is exposed and this does not prove
/// masking, source eligibility, upload permission or transaction ownership.
pub fn original_digest(db: &Connection, id: &str, created: &str) -> Option<String> {
    let (members, bytes): (usize, usize) = db.query_row(
        "SELECT count(*),coalesce(sum(length(CAST(m.text AS BLOB))
                +coalesce(length(CAST(f.metadata AS BLOB)),0)
                +length(CAST(c.id AS BLOB))+length(CAST(c.external_id AS BLOB))
                +length(CAST(c.platform AS BLOB))+length(CAST(c.account AS BLOB))
                +coalesce(length(CAST(c.title AS BLOB)),0)+length(CAST(c.models AS BLOB))
                +coalesce(length(CAST(c.project AS BLOB)),0)+coalesce(length(CAST(c.created_at AS BLOB)),0)
                +coalesce(length(CAST(c.updated_at AS BLOB)),0)+coalesce(length(CAST(c.source_url AS BLOB)),0)
                +coalesce(length(CAST(m.timestamp AS BLOB)),0)),0)
         FROM main.segments s JOIN main.segment_messages sm ON sm.segment_id=s.id
         JOIN main.messages m ON m.id=sm.message_id
         JOIN main.conversations c ON c.id=m.conversation_id
         LEFT JOIN main.segment_metadata f ON f.segment_id=s.id AND f.conversation_id=c.id
         WHERE s.id=? AND s.created_at=? AND s.state!='retired'",
        [id,created], |r| Ok((r.get(0)?,r.get(1)?)),
    ).ok()?;
    if members == 0 || members > 20_000 || bytes > MAX_BYTES {
        return None;
    }
    digest_markdown(&render(db, id, created, MAX_BYTES)?)
}

fn digest_markdown(markdown: &str) -> Option<String> {
    Some(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(markdown).ok()?)
    ))
}

#[doc(hidden)]
pub fn project_private(tx: &Connection) -> Result<Option<PrivateProjection>, &'static str> {
    let db = Connection::open_in_memory().map_err(|_| ERROR)?;
    db.execute_batch(BASE).map_err(|_| ERROR)?;
    if table_contract(tx).map_err(|_| ERROR)? != table_contract(&db).map_err(|_| ERROR)? {
        return Ok(None);
    }
    let (needs_build, members, text_bytes, meta_bytes): (bool, u64, u64, u64) = tx.query_row(
        "SELECT
         EXISTS(SELECT 1 FROM main.messages m JOIN main.conversations c ON c.id=m.conversation_id
                 WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                 AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm JOIN main.segments s ON s.id=sm.segment_id
                     WHERE sm.message_id=m.id AND s.state!='retired'))
         OR EXISTS(SELECT 1 FROM main.segments WHERE state!='retired' AND (typeof(content_hash)!='text' OR content_hash='')),
         (SELECT count(*) FROM main.segment_messages),
         (SELECT coalesce(sum(length(CAST(text AS BLOB))),0) FROM main.messages),
         (SELECT coalesce(sum(length(CAST(metadata AS BLOB))),0) FROM main.segment_metadata)",
        [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).map_err(|_| ERROR)?;
    if needs_build || members > 20_000 || text_bytes.saturating_add(meta_bytes) > MAX_BYTES as u64 {
        return Ok(None);
    }
    let mut stmt = tx.prepare(
        "SELECT id,created_at FROM main.segments WHERE state!='retired' ORDER BY rowid LIMIT 50",
    ).map_err(|_| ERROR)?;
    let selected: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|_| ERROR)?
        .collect::<Result<_, _>>()
        .map_err(|_| ERROR)?;
    if selected.is_empty() || selected.len() > 49 {
        return Ok(None);
    }
    let mut budget = MAX_BYTES;
    let mut files = Vec::new();
    for (id, created) in selected {
        if !id
            .strip_prefix("SEG-")
            .is_some_and(|s| (1..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
        {
            return Ok(None);
        }
        let Some(markdown) = render(tx, &id, &created, budget) else {
            return Ok(None);
        };
        budget = budget.checked_sub(markdown.len()).ok_or(ERROR)?;
        files.push((id, markdown));
    }
    Ok(Some(files))
}

fn schema(db: &Connection) -> rusqlite::Result<Vec<(String, String, String, Option<String>)>> {
    let mut query = db.prepare(
        "SELECT type,name,tbl_name,CASE WHEN length(sql)>16384 THEN '' ELSE sql END
         FROM main.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY LIMIT 100",
    )?;
    query
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Build {
    Refresh(String, i64),
    First(Vec<String>),
    Append(String, i64, String, usize, Vec<String>),
}

fn subject(tx: &Connection) -> rusqlite::Result<Option<Build>> {
    if let Some((id, revision)) = refresh_subject(tx)? {
        return Ok(Some(Build::Refresh(id, revision)));
    }
    let has_history = tx.query_row("SELECT EXISTS(SELECT 1 FROM main.segments)", [], |r| {
        r.get::<_, bool>(0)
    })?;
    let open: Option<(String, i64, String, usize)> = if has_history {
        tx.query_row(
            "SELECT s.id,s.revision,s.content_hash,count(sm.position)
             FROM main.segments s JOIN main.segment_messages sm ON sm.segment_id=s.id
             WHERE s.state='open' AND s.revision>0 AND s.revision<9223372036854775807
             AND length(s.content_hash)=64 AND s.content_hash NOT GLOB '*[^0-9a-f]*'
             AND NOT EXISTS(SELECT 1 FROM main.segments WHERE state!='retired'
                 AND (typeof(content_hash)!='text' OR content_hash=''))
             GROUP BY s.id HAVING count(sm.position)<20000 AND min(sm.position)=0
                AND max(sm.position)=count(sm.position)-1
                AND count(CASE WHEN typeof(sm.position)='integer' THEN 1 END)=count(*)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
    } else {
        None
    };
    if has_history && open.is_none() {
        return Ok(None);
    }
    let mut query = tx.prepare(
        "SELECT m.id,length(CAST(m.text AS BLOB)) FROM main.messages m
         JOIN main.conversations c ON c.id=m.conversation_id
         WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
         AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm JOIN main.segments s ON s.id=sm.segment_id
             WHERE sm.message_id=m.id AND s.state!='retired')
         ORDER BY m.rowid LIMIT 257",
    )?;
    let mut candidates = Vec::new();
    let mut bytes = 0usize;
    for row in query.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?)))? {
        let (id, len) = row?;
        bytes = bytes.saturating_add(len);
        if candidates.len() == 256 || bytes > MAX_BYTES {
            return Ok(None);
        }
        candidates.push(id);
    }
    Ok(if candidates.is_empty() {
        None
    } else if let Some((id, revision, previous_hash, first_position)) = open {
        Some(Build::Append(
            id,
            revision,
            previous_hash,
            first_position,
            candidates,
        ))
    } else {
        Some(Build::First(candidates))
    })
}

/// The system TZif footer is competent after the last explicit transition.
/// Accept only the current fixed +08 rule; uncommon distribution/custom
/// time bases, future DST rules, missing timezone data and legacy v1 decline.
fn current_fixed_eight(data: &[u8], now: i64) -> Option<()> {
    fn block(data: &[u8], offset: usize, time_width: usize) -> Option<(usize, usize)> {
        let head = data.get(offset..offset.checked_add(44)?)?;
        if !matches!(head.get(..5)?, b"TZif2" | b"TZif3" | b"TZif4") {
            return None;
        }
        let count = |index: usize| -> Option<usize> {
            Some(u32::from_be_bytes(head.get(index..index + 4)?.try_into().ok()?) as usize)
        };
        let times = count(32)?;
        let size = times
            .checked_mul(time_width + 1)?
            .checked_add(count(36)?.checked_mul(6)?)?
            .checked_add(count(40)?)?
            .checked_add(count(28)?.checked_mul(time_width + 4)?)?
            .checked_add(count(24)?)?
            .checked_add(count(20)?)?;
        Some((offset.checked_add(44)?.checked_add(size)?, times))
    }
    let (second, _) = block(data, 0, 4)?;
    let (end, transitions) = block(data, second, 8)?;
    if data.get(end..)?
        != b"
<+08>-8
"
    {
        return None;
    }
    if transitions != 0 {
        let offset = (transitions - 1)
            .checked_mul(8)?
            .checked_add(second)?
            .checked_add(44)?;
        let last = i64::from_be_bytes(data.get(offset..offset.checked_add(8)?)?.try_into().ok()?);
        if now <= last {
            return None;
        }
    }
    Some(())
}

fn created_now(tx: &Connection) -> Option<String> {
    use std::{
        io::Read,
        time::{SystemTime, UNIX_EPOCH},
    };
    if std::env::var_os("PYTHONTZPATH").is_some() {
        return None;
    }
    // First entry in the Python Linux wheel's default ZoneInfo.TZPATH.
    let file = File::open("/usr/share/zoneinfo/Asia/Ulaanbaatar").ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.mode() & 0o022 != 0 || meta.len() > 65536 {
        return None;
    }
    let mut data = Vec::new();
    file.take(65537).read_to_end(&mut data).ok()?;
    if data.len() > 65536 {
        return None;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let seconds: i64 = now.as_secs().try_into().ok()?;
    current_fixed_eight(&data, seconds)?;
    let wall: String = tx
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%S',?,'unixepoch')",
            [seconds.checked_add(8 * 3600)?],
            |r| r.get(0),
        )
        .ok()?;
    let micro = now.subsec_micros();
    Some(if micro == 0 {
        format!("{wall}+08:00")
    } else {
        format!("{wall}.{micro:06}+08:00")
    })
}

fn refresh_subject(tx: &Connection) -> rusqlite::Result<Option<(String, i64)>> {
    // Every other active segment is already clean. With no unassigned
    // publishable messages, the default build only refreshes this revision.
    tx.query_row(
        "SELECT s.id,s.revision FROM main.segments s
         WHERE s.state='sealed' AND s.content_hash='' AND s.revision>0 AND s.revision<9223372036854775807
         AND (SELECT count(*) FROM main.segments WHERE state!='retired' AND content_hash='')=1
         AND EXISTS(SELECT 1 FROM main.segment_messages WHERE segment_id=s.id)
         AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
            LEFT JOIN main.messages m ON m.id=sm.message_id
            LEFT JOIN main.conversations c ON c.id=m.conversation_id
            WHERE sm.segment_id=s.id AND c.id IS NULL)
         AND NOT EXISTS(SELECT 1 FROM main.messages m LEFT JOIN main.conversations c ON c.id=m.conversation_id
            WHERE c.id IS NULL OR (NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
              AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm JOIN main.segments a ON a.id=sm.segment_id
                  WHERE sm.message_id=m.id AND a.state!='retired'))) ",
        [], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()
}

pub(crate) fn receipt(tx: &Connection, id: &str, revision: i64) -> Option<String> {
    let key: String = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key='receipt_key'",
            [],
            |r| r.get(0),
        )
        .ok()?;
    let hex: String = serde_json::from_str(&key).ok()?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut inner = [0x36u8; 64];
    let mut outer = [0x5cu8; 64];
    for i in 0..32 {
        let part = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
        inner[i] ^= part;
        outer[i] ^= part;
    }
    let mut hash = Sha256::new();
    hash.update(inner);
    hash.update(format!("ai-memory-outbound\n3\n{id}\n{revision}"));
    let mut final_hash = Sha256::new();
    final_hash.update(outer);
    final_hash.update(hash.finalize());
    Some(format!("{:x}", final_hash.finalize()))
}

// This is only a ceiling proof for the existing local build, not a
// substitute detector or a renderable outbound representation. Policy-3
// redact_sensitive/line fallback preserves character count and never
// increases UTF-8 bytes; whole-field fallback is the three bytes "***".
// JSON may expand to six bytes per codepoint and models may turn empty strings
// into placeholders, so bound all variable metadata per message by six
// times stored lengths. The fixed allowance also covers YAML labels, quotes,
// both headings (including maximal integer sequence), Markdown delimiters,
// compact clock, role/kind and "Unknown". Charge the whole metadata block
// against every message, including repeated conversation transitions.
fn outbound_fits(
    tx: &Connection,
    id: &str,
    header: usize,
    cap: usize,
    retain_frozen: bool,
) -> rusqlite::Result<bool> {
    let mut query = tx.prepare(
        "SELECT length(CAST(m.text AS BLOB)),
                2*length(CAST(c.id AS BLOB))+3*coalesce(length(CAST(m.timestamp AS BLOB)),0)
                +length(CAST(c.platform AS BLOB))+coalesce(length(CAST(c.title AS BLOB)),0)
                +length(CAST(c.models AS BLOB))+coalesce(length(CAST(c.created_at AS BLOB)),0)
                +coalesce(length(CAST(c.updated_at AS BLOB)),0)
                +CASE WHEN ?1 THEN coalesce(length(CAST(f.metadata AS BLOB)),0) ELSE 0 END
         FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
           JOIN main.conversations c ON c.id=m.conversation_id
           LEFT JOIN main.segment_metadata f ON f.segment_id=sm.segment_id AND f.conversation_id=c.id
         WHERE sm.segment_id=?2 AND NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')",
    )?;
    let mut used = header;
    for row in query.query_map(params![retain_frozen, id], |r| {
        Ok((r.get::<_, usize>(0)?, r.get::<_, usize>(1)?))
    })? {
        let (body, variable) = row?;
        used = used
            .saturating_add(512)
            .saturating_add(body.max(3))
            .saturating_add(variable.saturating_mul(6));
        if used > cap {
            return Ok(false);
        }
    }
    Ok(used <= cap)
}

fn frozen(tx: &Connection, id: &str) -> Option<Vec<(String, String)>> {
    let mut query = tx
        .prepare(
            "SELECT DISTINCT c.id,c.external_id,c.platform,c.account,c.title,c.project,
        c.models,c.created_at,c.updated_at,c.source_url,c.revision
        FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
        JOIN main.conversations c ON c.id=m.conversation_id WHERE sm.segment_id=?",
        )
        .ok()?;
    let keys = [
        "id",
        "external_id",
        "platform",
        "account",
        "title",
        "project",
        "models",
        "created_at",
        "updated_at",
        "source_url",
    ];
    query
        .query_map([id], |r| {
            let fields = (0..10)
                .map(|i| r.get::<_, Option<String>>(i))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((r.get::<_, String>(0)?, fields, r.get::<_, i64>(10)?))
        })
        .ok()?
        .map(|r| {
            let (id, fields, revision) = r.ok()?;
            let mut fields = keys
                .into_iter()
                .zip(fields)
                .map(|(k, v)| {
                    let field = if k == "models" {
                        let models = serde_json::from_str::<Vec<String>>(v.as_deref()?).ok()?;
                        Value::Array(models.into_iter().map(Value::String).collect())
                    } else {
                        v.map_or(Value::Null, Value::String)
                    };
                    Some(format!("\"{k}\": {}", yaml_field(&field)))
                })
                .collect::<Option<Vec<_>>>()?;
            fields.push(format!("\"revision\": {revision}"));
            Some((id, format!("{{{}}}", fields.join(", "))))
        })
        .collect()
}

// Use the canonical Rust assignment planner, but only adopt an entire
// plan. Budget exhaustion belongs to the portable retry/merge orchestrator.
struct Existing<'a> {
    id: &'a str,
    revision: i64,
    hash: &'a str,
    position: usize,
}

fn apply_pending(
    tx: &Connection,
    existing: Option<Existing<'_>>,
    messages: &[String],
) -> Result<bool, &'static str> {
    use crate::render::{Assignment, SegmentLimits, plan_assignments, python_word_count};
    let (active, all): (usize, usize) = tx
        .query_row(
            "SELECT coalesce(SUM(state!='retired'),0),count(*) FROM main.segments",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| ERROR)?;
    let mut used = None;
    if let Some(old) = &existing {
        let input_bytes: usize = tx
            .query_row(
                "SELECT coalesce(sum(length(CAST(m.text AS BLOB))),0)
             FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
             WHERE sm.segment_id=?",
                [old.id],
                |r| r.get(0),
            )
            .map_err(|_| ERROR)?;
        if input_bytes > MAX_BYTES {
            return Ok(false);
        }
        let mut query = tx.prepare(
            "SELECT m.text FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id WHERE sm.segment_id=?"
        ).map_err(|_| ERROR)?;
        let mut words = 0usize;
        for item in query
            .query_map([old.id], |r| r.get::<_, String>(0))
            .map_err(|_| ERROR)?
        {
            words = words.saturating_add(python_word_count(&item.map_err(|_| ERROR)?));
        }
        used = Some(words);
    }
    let mut read = tx
        .prepare("SELECT text FROM main.messages WHERE id=?")
        .map_err(|_| ERROR)?;
    let mut counts = Vec::with_capacity(messages.len());
    for message in messages {
        let text: String = read.query_row([message], |r| r.get(0)).map_err(|_| ERROR)?;
        let words = python_word_count(&text);
        // Same body admission as the already-qualified first/append paths.
        if words > 150_000 {
            return Ok(false);
        }
        counts.push(words);
    }
    drop(read);
    let Ok(plan) = plan_assignments(
        SegmentLimits {
            target_words: 150_000,
            max_words: 450_000,
            max_active: 49,
        },
        active,
        used,
        &counts,
    ) else {
        return Ok(false);
    };
    if plan.budget_exhausted || plan.seal_after_last || plan.actions.len() != messages.len() {
        return Ok(false);
    }
    let cuts: Vec<usize> = plan
        .actions
        .iter()
        .enumerate()
        .filter_map(|(i, action)| (*action == Assignment::Open).then_some(i))
        .collect();
    let mut generated = Vec::with_capacity(cuts.len());
    for index in 0..cuts.len() {
        let number = all.checked_add(index + 1).ok_or(ERROR)?;
        let id = format!("SEG-{number:03}");
        let collision: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.segments WHERE id=?)",
                [&id],
                |r| r.get(0),
            )
            .map_err(|_| ERROR)?;
        if collision {
            return Ok(false);
        }
        generated.push(id);
    }
    let prefix = *cuts.first().unwrap_or(&messages.len());
    if let Some(old) = existing {
        assign(tx, old.id, old.position, &messages[..prefix])?;
        if cuts.is_empty() {
            return refresh_revision(tx, old.id, old.revision, "open", old.hash, true);
        }
        if tx.execute(
            "UPDATE main.segments SET state='sealed' WHERE id=? AND revision=? AND state='open' AND content_hash=?",
            params![old.id, old.revision, old.hash],
        ).map_err(|_| ERROR)? != 1 {
            return Err(ERROR);
        }
        // The portable writer refreshes the old member list only if touched
        // and does not re-freeze a previously clean segment now sealed.
        if prefix != 0 && !refresh_revision(tx, old.id, old.revision, "sealed", old.hash, false)? {
            return Ok(false);
        }
    } else if prefix != 0 {
        return Err(ERROR);
    }
    for (index, (id, start)) in generated.iter().zip(cuts.iter().copied()).enumerate() {
        let Some(created) = created_now(tx) else {
            return Ok(false);
        };
        let end = cuts.get(index + 1).copied().unwrap_or(messages.len());
        if end <= start {
            return Err(ERROR);
        }
        let state = if index + 1 == cuts.len() {
            "open"
        } else {
            "sealed"
        };
        tx.execute(
            "INSERT INTO main.segments(id,state,created_at) VALUES(?,?,?)",
            params![id, state, created],
        )
        .map_err(|_| ERROR)?;
        assign(tx, id, 0, &messages[start..end])?;
        // Every newly allocated segment has empty prior hash, therefore
        // Python freezes metadata for it even if a subsequent cut sealed it.
        if !refresh_revision(tx, id, 0, state, "", true)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn assign(tx: &Connection, id: &str, start: usize, ids: &[String]) -> Result<(), &'static str> {
    let mut insert = tx
        .prepare("INSERT INTO main.segment_messages VALUES(?,?,?)")
        .map_err(|_| ERROR)?;
    for (offset, message) in ids.iter().enumerate() {
        insert
            .execute(params![id, message, start + offset])
            .map_err(|_| ERROR)?;
    }
    Ok(())
}

fn refresh_revision(
    tx: &Connection,
    id: &str,
    revision: i64,
    state: &str,
    previous_hash: &str,
    refreeze: bool,
) -> Result<bool, &'static str> {
    let Some(marker) = receipt(tx, id, revision) else {
        return Ok(false);
    };
    let old:Option<Vec<u8>>=tx.query_row(
        "SELECT substr(snapshot,1,14) FROM main.outbound_revisions WHERE segment_id=? AND revision=?",
        params![id,revision],|r|r.get(0)).optional().map_err(|_|ERROR)?;
    let version = if old
        .as_ref()
        .is_none_or(|v| v.starts_with(b"---\nschema: 2\n"))
    {
        2
    } else {
        1
    };
    let outbound = format!(
        "---\nschema: {version}\nsegment_id: {id}\nmasking_policy: 3\narchive_receipt: {marker}\ntimezone: Asia/Ulaanbaatar\n---\n\n# {id}\n"
    );
    let cold = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?)",
            [format!("cold-markdown:{id}")],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| ERROR)?;
    if !outbound_fits(
        tx,
        id,
        outbound.len(),
        if cold { 400_000 } else { 500_000 },
        !refreeze,
    )
    .map_err(|_| ERROR)?
    {
        return Ok(false);
    }
    let mut query=tx.prepare("SELECT m.text FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id WHERE sm.segment_id=?").map_err(|_|ERROR)?;
    let mut total = 0usize;
    let mut bytes = 0usize;
    let mut body_fits = true;
    let body_cap = if state == "open" { 150_000 } else { 450_000 };
    for body in query
        .query_map([&id], |r| r.get::<_, String>(0))
        .map_err(|_| ERROR)?
    {
        let body = body.map_err(|_| ERROR)?;
        total = total.saturating_add(crate::render::python_word_count(&body));
        bytes = bytes.saturating_add(body.len());
        if total > body_cap || bytes > MAX_BYTES {
            body_fits = false;
            break;
        }
    }
    drop(query);
    if !body_fits {
        return Ok(false);
    }
    if refreeze {
        let Some(metadata) = frozen(tx, id) else {
            return Ok(false);
        };
        for (chat, json) in metadata {
            tx.execute(
                "INSERT OR REPLACE INTO main.segment_metadata VALUES(?,?,?)",
                params![id, chat, json],
            )
            .map_err(|_| ERROR)?;
        }
    }
    let created: String = tx
        .query_row(
            "SELECT created_at FROM main.segments WHERE id=?",
            [&id],
            |r| r.get(0),
        )
        .map_err(|_| ERROR)?;
    let Some(markdown) = render(tx, id, &created, MAX_BYTES) else {
        return Ok(false);
    };
    let value = digest_markdown(&markdown).ok_or(ERROR)?;
    if value != previous_hash &&
       tx.execute("UPDATE main.segments SET revision=revision+1,content_hash=?,word_count=? WHERE id=? AND revision=? AND state=? AND content_hash=?",
        params![value,total,id,revision,state,previous_hash]).map_err(|_|ERROR)?!=1 {return Err(ERROR);}
    Ok(true)
}

/// Opaque selection witness. Rechecked under the writer transaction before SQL.
#[derive(Debug)]
pub struct BuildPlan(Build);

/// No raw local text or upload authorization crosses this interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionBuild {
    Applied,
    Unsupported,
}

#[doc(hidden)]
pub fn prepare(db: &Connection) -> Result<Option<BuildPlan>, &'static str> {
    subject(db)
        .map(|choice| choice.map(BuildPlan))
        .map_err(|_| ERROR)
}

/// Apply ordinary local build changes to a caller-owned transaction, without
/// acquiring any lock or emitting files. The caller must hold the authenticated
/// archive lease, pin the database/sidecars, and hold a write reservation
/// established by BEGIN IMMEDIATE (or equivalent). It owns outer commit.
/// Unsupported leaves the outer transaction unchanged; on error the caller
/// must abort the entire outer operation and not fall back on the same owner.
pub fn build_in_transaction(tx: &mut Transaction<'_>) -> Result<TransactionBuild, &'static str> {
    let Some(plan) = prepare(tx)? else {
        return Ok(TransactionBuild::Unsupported);
    };
    apply_for_private_export(tx, &plan).map(|result| {
        if result.is_some() {
            TransactionBuild::Applied
        } else {
            TransactionBuild::Unsupported
        }
    })
}

/// A genuinely first local segment built for later sync preparation. No raw
/// Markdown, upload approval or provider authority crosses this interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltUnpreparedSegment {
    pub segment: String,
    pub revision: i64,
    pub original_hash: String,
}

fn scope_is_unprepared(db: &Connection) -> Result<bool, &'static str> {
    db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM main.sync_jobs)
            AND NOT EXISTS(SELECT 1 FROM main.outbound_revisions)
            AND NOT EXISTS(SELECT 1 FROM main.source_map)
            AND NOT EXISTS(SELECT 1 FROM main.source_receipts)
            AND NOT EXISTS(SELECT 1 FROM main.registered_sources)
            AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
            AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
            AND NOT EXISTS(SELECT 1 FROM main.conversations c
                WHERE c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
            AND NOT EXISTS(SELECT 1 FROM main.checkpoints c WHERE NOT EXISTS(
                SELECT 1 FROM main.messages m WHERE c.key='message-version:'||m.id))
            AND NOT EXISTS(SELECT 1 FROM main.settings WHERE
                key IN ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names')
                OR (key='sync_preflight_errors' AND value!='[]')
                OR (key='tui_auto_sync' AND value NOT IN ('null','false')))",
        [], |r| r.get(0),
    ).map_err(|_| ERROR)
}

fn initial_sync_binding(db: &Connection) -> Result<bool, &'static str> {
    let setting = |key| -> Result<Option<String>, &'static str> {
        let raw: Option<String> = db
            .query_row(
                "SELECT value FROM main.settings WHERE key=?",
                [key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| ERROR)?;
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    };
    let notebook = setting("notebook_id")?;
    let instance = setting("archive_instance_id")?;
    Ok(notebook.is_some_and(|s| {
        (1..=128).contains(&s.len())
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }) && instance.is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }))
}

/// Bounded, exact initial input witness shared by launcher and writer. Raw
/// content is hashed locally and never leaves the current archive owner.
pub fn unbuilt_input_digest(db: &Connection) -> Result<Option<String>, &'static str> {
    let Some(plan) = prepare(db)? else {
        return Ok(None);
    };
    if !matches!(plan.0, Build::First(_)) || !scope_is_unprepared(db)? || !initial_sync_binding(db)?
    {
        return Ok(None);
    }
    let mut hash = Sha256::new();
    let queries = [
        "SELECT CASE WHEN length(CAST(text AS BLOB))>2097152 THEN NULL
            ELSE json_array(rowid,id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash) END
            FROM main.messages ORDER BY rowid LIMIT 257",
        "SELECT CASE WHEN length(CAST(coalesce(title,'') || coalesce(project,'') || models AS BLOB))>65536 THEN NULL
            ELSE json_array(rowid,id,external_id,platform,account,title,project,models,created_at,updated_at,source_url,revision) END
            FROM main.conversations ORDER BY rowid LIMIT 257",
        "SELECT CASE WHEN length(CAST(value AS BLOB))>65536 THEN NULL ELSE json_array(key,value) END
            FROM main.checkpoints ORDER BY key COLLATE BINARY LIMIT 257",
    ];
    let mut total = 0usize;
    for query in queries {
        let mut count = 0u64;
        let mut select = db.prepare(query).map_err(|_| ERROR)?;
        let mut rows = select.query([]).map_err(|_| ERROR)?;
        hash.update(query.as_bytes());
        while let Some(row) = rows.next().map_err(|_| ERROR)? {
            let Some(raw) = row.get::<_, Option<String>>(0).map_err(|_| ERROR)? else {
                return Ok(None);
            };
            total = total.saturating_add(raw.len());
            count += 1;
            if count > 256 || total > 4 * 1024 * 1024 {
                return Ok(None);
            }
            hash.update((raw.len() as u64).to_be_bytes());
            hash.update(raw.as_bytes());
        }
        hash.update(count.to_be_bytes());
    }
    Ok(Some(format!("{:x}", hash.finalize())))
}

/// Build only a single segment for an archive that has never had a queue or
/// published source. Caller must retain the authenticated archive lease and
/// an existing write transaction, and owns its outer commit or rollback. On
/// unsupported scope, including a multi-segment result, only the build
/// savepoint is rolled back. No outbound files, claims or approvals are made.
pub fn build_first_unprepared_in_transaction(
    tx: &mut Transaction<'_>,
) -> Result<Option<BuiltUnpreparedSegment>, &'static str> {
    let Some(plan) = prepare(tx)? else {
        return Ok(None);
    };
    if !matches!(&plan.0, Build::First(_))
        || !scope_is_unprepared(tx)?
        || !initial_sync_binding(tx)?
    {
        return Ok(None);
    }
    finish_prepared(tx, &plan, |current, projection| {
        if projection.len() != 1
            || projection[0].0 != "SEG-001"
            || !scope_is_unprepared(current)?
            || !initial_sync_binding(current)?
        {
            return Ok(None);
        }
        let Some((segment, revision, original_hash, created)) = current
            .query_row(
                "SELECT id,revision,content_hash,created_at FROM main.segments
             WHERE id='SEG-001' AND state='open' AND revision=1 AND content_hash!=''
               AND (SELECT count(*) FROM main.segments)=1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| ERROR)?
        else {
            return Ok(None);
        };
        if original_digest(current, &segment, &created).as_deref() != Some(original_hash.as_str()) {
            return Ok(None);
        }
        Ok(Some(BuiltUnpreparedSegment {
            segment,
            revision,
            original_hash,
        }))
    })
}

use crate::first_publication_baseline::{
    UnapprovedReplacement, read_append_predecessor, read_unapproved_replacement,
};

fn checked_append(
    db: &Connection,
) -> Result<Option<(BuildPlan, UnapprovedReplacement)>, &'static str> {
    let Some(plan) = prepare(db)? else {
        return Ok(None);
    };
    let Build::Append(segment, 1, old_hash, _, pending) = &plan.0 else {
        return Ok(None);
    };
    if !initial_sync_binding(db)? || pending.is_empty() {
        return Ok(None);
    }
    let Some(prior) = read_append_predecessor(db, segment) else {
        return Ok(None);
    };
    if &prior.original_hash != old_hash {
        return Ok(None);
    }
    // Use the same word planning as the ordinary build, before performing
    // writes. All rows, including existing membership, have package bounds.
    let mut statement = db
        .prepare(
            "SELECT m.id,CASE WHEN length(CAST(m.text AS BLOB))<=2097152 THEN m.text END,
              EXISTS(SELECT 1 FROM main.segment_messages sm WHERE sm.message_id=m.id)
         FROM main.messages m ORDER BY m.rowid LIMIT 257",
        )
        .map_err(|_| ERROR)?;
    let mut rows = statement.query([]).map_err(|_| ERROR)?;
    let mut known = 0usize;
    let mut size = 0usize;
    let mut used = 0usize;
    let mut counts = Vec::new();
    let mut expected = pending.iter();
    while let Some(row) = rows.next().map_err(|_| ERROR)? {
        let Some(body) = row.get::<_, Option<String>>(1).map_err(|_| ERROR)? else {
            return Ok(None);
        };
        known += 1;
        size = size.saturating_add(body.len());
        if known > 256 || size > 2 * 1024 * 1024 {
            return Ok(None);
        }
        let words = crate::render::python_word_count(&body);
        if row.get::<_, bool>(2).map_err(|_| ERROR)? {
            used = used.saturating_add(words);
        } else {
            let id: String = row.get(0).map_err(|_| ERROR)?;
            if expected.next() != Some(&id) || words > 150_000 {
                return Ok(None);
            }
            counts.push(words);
        }
    }
    if expected.next().is_some() {
        return Ok(None);
    }
    use crate::render::{Assignment, SegmentLimits, plan_assignments};
    let limits = SegmentLimits {
        target_words: 150_000,
        max_words: 450_000,
        max_active: 49,
    };
    if !plan_assignments(limits, 1, Some(used), &counts).is_ok_and(|applied| {
        !applied.seal_after_last
            && !applied.budget_exhausted
            && applied.actions.len() == counts.len()
            && applied
                .actions
                .iter()
                .all(|item| *item == Assignment::Append)
    }) || used.saturating_add(counts.iter().sum()) > limits.target_words
    {
        return Ok(None);
    }
    Ok(Some((plan, prior)))
}

fn append_digest(
    db: &Connection,
    old: &UnapprovedReplacement,
) -> Result<Option<String>, &'static str> {
    let mut hash = Sha256::new();
    hash.update(b"memory-replacement-raw-append-v1\0");
    let prior = serde_json::to_vec(old).map_err(|_| ERROR)?;
    hash.update((prior.len() as u64).to_be_bytes());
    hash.update(prior);
    let queries = [
        "SELECT CASE WHEN length(CAST(text AS BLOB))>2097152 THEN NULL ELSE
             json_array(rowid,id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash) END
           FROM main.messages ORDER BY rowid LIMIT 257",
        "SELECT CASE WHEN length(CAST(coalesce(title,'') || coalesce(project,'') || models AS BLOB))>65536
            THEN NULL ELSE json_array(rowid,id,external_id,platform,account,title,project,models,created_at,updated_at,source_url,revision) END
           FROM main.conversations ORDER BY rowid LIMIT 257",
        "SELECT json_array(segment_id,message_id,position) FROM main.segment_messages ORDER BY segment_id,position LIMIT 257",
        "SELECT CASE WHEN length(CAST(metadata AS BLOB))>65536 THEN NULL ELSE
            json_array(segment_id,conversation_id,metadata) END
           FROM main.segment_metadata ORDER BY segment_id,conversation_id LIMIT 257",
        "SELECT json_array(id,state,revision,created_at,content_hash,word_count) FROM main.segments ORDER BY id LIMIT 257",
        "SELECT CASE WHEN length(CAST(value AS BLOB))>65536 THEN NULL ELSE json_array(key,value) END
           FROM main.checkpoints ORDER BY key COLLATE BINARY LIMIT 257",
        "SELECT CASE WHEN length(CAST(value AS BLOB))>65536 THEN NULL ELSE json_array(key,value) END
           FROM main.settings ORDER BY key COLLATE BINARY LIMIT 257",
    ];
    let mut size = 0usize;
    for query in queries {
        hash.update(query);
        let mut count = 0u64;
        let mut statement = db.prepare(query).map_err(|_| ERROR)?;
        let mut rows = statement.query([]).map_err(|_| ERROR)?;
        while let Some(row) = rows.next().map_err(|_| ERROR)? {
            let Some(raw) = row.get::<_, Option<String>>(0).map_err(|_| ERROR)? else {
                return Ok(None);
            };
            size = size.saturating_add(raw.len());
            count += 1;
            if count > 256 || size > 4 * 1024 * 1024 {
                return Ok(None);
            }
            hash.update((raw.len() as u64).to_be_bytes());
            hash.update(raw.as_bytes());
        }
        hash.update(count.to_be_bytes());
    }
    Ok(Some(format!("{:x}", hash.finalize())))
}

/// Read-only admission for an existing authenticated owner's sealed handoff.
/// Contains no raw archive text and does not authorize archive or provider writes.
pub fn replacement_input_digest(db: &Connection) -> Result<Option<String>, &'static str> {
    Ok(replacement_input_work_proof(db)?.map(|(digest, _)| digest))
}

/// Sealed request digest plus exact historical work-file name and SHA. Actual
/// file identity, type, owner and bytes must still be rechecked by the caller.
pub fn replacement_input_work_proof(
    db: &Connection,
) -> Result<Option<(String, (String, String))>, &'static str> {
    let Some((_, old)) = checked_append(db)? else {
        return Ok(None);
    };
    let (title, sha) = old.historical_work_proof();
    Ok(append_digest(db, &old)?.map(|digest| (digest, (title.to_owned(), sha.to_owned()))))
}

/// Advance a genuinely incremental clean open mapped revision under a caller
/// lease. No file, queue, remote authority or outer commit is performed.
pub fn build_replacement_in_transaction(
    tx: &mut Transaction<'_>,
    expected_input_digest: &str,
) -> Result<Option<UnapprovedReplacement>, &'static str> {
    let Some((plan, old)) = checked_append(tx)? else {
        return Ok(None);
    };
    if append_digest(tx, &old)?.as_deref() != Some(expected_input_digest) {
        return Ok(None);
    }
    finish_prepared(tx, &plan, |current, projection| {
        if projection.len() != 1 || projection[0].0 != old.segment {
            return Ok(None);
        }
        Ok(read_unapproved_replacement(current, &old.segment)
            .filter(|fresh| fresh.follows_append(&old)))
    })
}

/// Same transaction seam, with raw local originals exposed only for the
/// existing private CLI exporter. Never feed these originals to publication.
#[doc(hidden)]
pub fn apply_for_private_export(
    tx: &mut Transaction<'_>,
    plan: &BuildPlan,
) -> Result<Option<PrivateProjection>, &'static str> {
    finish_prepared(tx, plan, |_, files| Ok(Some(files)))
}

fn finish_prepared<T>(
    tx: &mut Transaction<'_>,
    plan: &BuildPlan,
    finish: impl FnOnce(&Connection, PrivateProjection) -> Result<Option<T>, &'static str>,
) -> Result<Option<T>, &'static str> {
    if tx
        .transaction_state(Some(DatabaseName::Main))
        .map_err(|_| ERROR)?
        != TransactionState::Write
        || tx
            .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .map_err(|_| ERROR)?
            != "wal"
        || tx
            .pragma_query_value(None, "trusted_schema", |r| r.get::<_, bool>(0))
            .map_err(|_| ERROR)?
        || !tx
            .pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))
            .map_err(|_| ERROR)?
    {
        return Err(ERROR);
    }
    // A borrowed writer can already have a TEMP namespace. Do not allow
    // TEMP triggers or table/view shadows to change canonical admission.
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM temp.sqlite_schema)",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| ERROR)?
    {
        return Ok(None);
    }
    let savepoint = tx.savepoint().map_err(|_| ERROR)?;
    let result = apply_prepared(&savepoint, plan).and_then(|projection| match projection {
        Some(files) => finish(&savepoint, files),
        None => Ok(None),
    });
    match result {
        Ok(Some(value)) => {
            savepoint.commit().map_err(|_| ERROR)?;
            Ok(Some(value))
        }
        other => {
            savepoint.finish().map_err(|_| ERROR)?;
            other
        }
    }
}

fn main_has_orphan(db: &Connection) -> Result<bool, &'static str> {
    // PRAGMA syntax pins the main schema and is not a table-valued function
    // lookup. An SQL object named pragma_foreign_key_check cannot shadow it.
    let mut check = db
        .prepare("PRAGMA main.foreign_key_check")
        .map_err(|_| ERROR)?;
    let mut rows = check.query([]).map_err(|_| ERROR)?;
    Ok(rows.next().map_err(|_| ERROR)?.is_some())
}

fn apply_prepared(
    tx: &Connection,
    plan: &BuildPlan,
) -> Result<Option<PrivateProjection>, &'static str> {
    let reference = Connection::open_in_memory().map_err(|_| ERROR)?;
    reference.execute_batch(BASE).map_err(|_| ERROR)?;
    reference.execute_batch(REVISIONS).map_err(|_| ERROR)?;
    if schema(tx).map_err(|_| ERROR)? != schema(&reference).map_err(|_| ERROR)?
        || crate::valid_archive(tx).is_err()
        || subject(tx).map_err(|_| ERROR)?.as_ref() != Some(&plan.0)
    {
        return Ok(None);
    }
    if !matches!(plan.0, Build::Refresh(..)) && main_has_orphan(tx)? {
        return Ok(None);
    }
    let built = match &plan.0 {
        Build::Refresh(id, revision) => refresh_revision(tx, id, *revision, "sealed", "", true)?,
        Build::First(ids) => apply_pending(tx, None, ids)?,
        Build::Append(id, revision, hash, position, messages) => apply_pending(
            tx,
            Some(Existing {
                id,
                revision: *revision,
                hash,
                position: *position,
            }),
            messages,
        )?,
    };
    if !built {
        return Ok(None);
    }
    project_private(tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::TransactionBehavior;
    use std::{
        fs,
        os::unix::fs::DirBuilderExt,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture(segment: &str) -> (Scratch, Connection) {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "memory-transaction-build-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let scratch = Scratch(path);
        let db = Connection::open(scratch.0.join("archive.sqlite")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;",
        )
        .unwrap();
        db.execute_batch(BASE).unwrap();
        db.execute_batch(REVISIONS).unwrap();
        db.pragma_update(None, "user_version", crate::SCHEMA_VERSION)
            .unwrap();
        db.execute_batch(
            "INSERT INTO conversations(id,external_id,platform,account,title,models)
             VALUES('chat','ordinary','chatgpt','synthetic','current','[\"model\"]');
             INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
             VALUES('message','chat','native',1,'user','text','one'||char(31)||'two','local');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO segments VALUES(?1,'sealed',3,'2025-01-01T00:00:00Z','',0)",
            [segment],
        )
        .unwrap();
        db.execute(
            "INSERT INTO segment_messages VALUES(?,'message',0)",
            [segment],
        )
        .unwrap();
        db.execute(
            "INSERT INTO segment_metadata VALUES(?,'chat','{}')",
            [segment],
        )
        .unwrap();
        db.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,3,'stored','docs_web_uncertain')",
            [segment],
        ).unwrap();
        db.execute(
            "INSERT INTO outbound_revisions VALUES(?,3,3,'retained-hash',x'616263')",
            [segment],
        )
        .unwrap();
        (scratch, db)
    }

    fn record(db: &Connection) -> (i64, String, String, i64) {
        db.query_row(
            "SELECT s.revision,s.content_hash,m.metadata,s.word_count FROM segments s
                      JOIN segment_metadata m ON m.segment_id=s.id",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    fn unbuilt_fixture() -> (Scratch, Connection) {
        let (scratch, db) = fixture("SEG-001");
        db.execute_batch(
            "DELETE FROM outbound_revisions;
             DELETE FROM sync_jobs;
             DELETE FROM segment_metadata;
             DELETE FROM segment_messages;
             DELETE FROM segments;
             INSERT INTO settings VALUES('archive_instance_id',json_quote('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'));
             INSERT INTO settings VALUES('notebook_id',json_quote('synthetic-notebook'));"
        ).unwrap();
        (scratch, db)
    }

    fn count(db: &Connection, table: &str) -> i64 {
        db.query_row(&format!("SELECT count(*) FROM main.{table}"), [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    fn append_replacement_fixture() -> (Scratch, Connection, Vec<u8>) {
        let (scratch, mut db) = unbuilt_fixture();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let mut tx = tx;
        assert!(
            build_first_unprepared_in_transaction(&mut tx)
                .unwrap()
                .is_some()
        );
        tx.commit().unwrap();
        let marker = receipt(&db, "SEG-001", 1).unwrap();
        let historical = format!("---\nschema: 2\nsegment_id: SEG-001\nmasking_policy: 3\narchive_receipt: {marker}\ntimezone: Asia/Ulaanbaatar\n---\n\n# SEG-001\n\nVerified historical Markdown.\n").into_bytes();
        let sha = format!("{:x}", Sha256::digest(&historical));
        let title = format!("SEG-001-r1-{}.md", &sha[..16]);
        db.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-001',1,3,?1,?2)",
            params![sha, historical],
        )
        .unwrap();
        db.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id) VALUES(1,'SEG-001',1,?1,'done','source-old')", [title]).unwrap();
        db.execute(
            "INSERT INTO source_receipts VALUES('source-old','SEG-001',1,3,?1,12.5,'ready')",
            [&sha],
        )
        .unwrap();
        db.execute_batch("INSERT INTO source_map VALUES('SEG-001','source-old',1);
            INSERT INTO registered_sources VALUES('source-old');
            INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
            VALUES('new','chat','native-next',2,'assistant','text','new synthetic suffix','local');").unwrap();
        (scratch, db, historical)
    }

    #[test]
    fn incrementally_builds_exact_rev2_without_altering_upload_history() {
        let (_scratch, mut db, historical) = append_replacement_fixture();
        let (digest, (title, sha)) = replacement_input_work_proof(&db).unwrap().unwrap();
        assert_eq!(sha, format!("{:x}", Sha256::digest(&historical)));
        assert_eq!(title, format!("SEG-001-r1-{}.md", &sha[..16]));
        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let fresh = build_replacement_in_transaction(&mut tx, &digest)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                fresh.segment.as_str(),
                fresh.revision,
                fresh.source_id.as_str()
            ),
            ("SEG-001", 2, "source-old")
        );
        assert_eq!(read_unapproved_replacement(&tx, "SEG-001"), Some(fresh));
        assert_eq!(count(&tx, "sync_jobs"), 1);
        assert_eq!(count(&tx, "outbound_revisions"), 1);
        assert_eq!(count(&tx, "segment_messages"), 2);
        let (old, ready, position): (Vec<u8>, String, i64) = tx
            .query_row(
                "SELECT o.snapshot,r.remote_state,sm.position FROM outbound_revisions o
             JOIN source_receipts r USING(segment_id, revision)
             JOIN segment_messages sm ON sm.segment_id=o.segment_id WHERE sm.message_id='new'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((old, ready, position), (historical, "ready".into(), 1));
        tx.rollback().unwrap();
        assert_eq!(count(&db, "segment_messages"), 1);
        assert_eq!(replacement_input_digest(&db).unwrap(), Some(digest));
    }

    #[test]
    fn append_declines_rollover_noop_retired_refresh_and_stale_seal() {
        for mutation in [
            "UPDATE messages SET text=replace(hex(zeroblob(150001)), '00', 'w ') WHERE id='new'",
            "DELETE FROM messages WHERE id='new'",
            "UPDATE segments SET state='retired'",
            "UPDATE segments SET state='sealed', content_hash=''",
            "DELETE FROM registered_sources",
            "UPDATE source_receipts SET remote_state='unready'",
        ] {
            let (_scratch, db, _) = append_replacement_fixture();
            db.execute_batch(mutation).unwrap();
            assert_eq!(replacement_input_digest(&db).unwrap(), None, "{mutation}");
        }
        let (_scratch, mut db, _) = append_replacement_fixture();
        let digest = replacement_input_digest(&db).unwrap().unwrap();
        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "UPDATE messages SET text='other valid suffix' WHERE id='new'",
            [],
        )
        .unwrap();
        assert!(
            build_replacement_in_transaction(&mut tx, &digest)
                .unwrap()
                .is_none()
        );
        assert_eq!(count(&tx, "segment_messages"), 1);
        let replacement = replacement_input_digest(&tx).unwrap().unwrap();
        assert_ne!(digest, replacement);
    }

    #[test]
    fn initial_sync_build_returns_only_current_unapproved_identity() {
        let (scratch, mut db) = unbuilt_fixture();
        let observer = Connection::open(scratch.0.join("archive.sqlite")).unwrap();
        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let found = build_first_unprepared_in_transaction(&mut tx)
            .unwrap()
            .unwrap();
        assert_eq!((&*found.segment, found.revision), ("SEG-001", 1));
        assert_eq!(record(&tx).1, found.original_hash);
        assert_eq!(record(&tx).3, 2);
        let created: String = tx
            .query_row("SELECT created_at FROM main.segments", [], |r| r.get(0))
            .unwrap();
        assert!(created.ends_with("+08:00"));
        assert_eq!(
            original_digest(&tx, &found.segment, &created),
            Some(found.original_hash)
        );
        assert_eq!(count(&observer, "segments"), 0);
        assert_eq!(count(&tx, "segment_metadata"), 1);
        for table in [
            "sync_jobs",
            "outbound_revisions",
            "source_map",
            "source_receipts",
            "registered_sources",
        ] {
            assert_eq!(count(&tx, table), 0);
        }
        assert!(!scratch.0.join("archive.sqlite.files").exists());
        assert!(!scratch.0.join("archive.sqlite.sync.lock").exists());
        tx.commit().unwrap();
        assert_eq!(count(&observer, "segments"), 1);
        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(build_first_unprepared_in_transaction(&mut tx), Ok(None));
    }

    #[test]
    fn initial_sync_multi_segment_overflow_does_not_keep_partial_build() {
        let (_scratch, mut db) = unbuilt_fixture();
        db.execute(
            "UPDATE messages SET text=? WHERE id='message'",
            ["x ".repeat(80_000)],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES('second','chat','second',2,'assistant','text',?1,NULL,NULL,'local')",
            ["y ".repeat(80_000)],
        ).unwrap();
        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "INSERT INTO settings VALUES('caller-private-setting','true')",
            [],
        )
        .unwrap();
        // The ordinary build legitimately makes two segments; the single
        // sync path must let the caller handle them with no partial build.
        let plan = prepare(&tx).unwrap().unwrap();
        let nested = tx.savepoint().unwrap();
        assert_eq!(apply_prepared(&nested, &plan).unwrap().unwrap().len(), 2);
        nested.finish().unwrap();
        assert_eq!(build_first_unprepared_in_transaction(&mut tx), Ok(None));
        for table in [
            "segments",
            "segment_messages",
            "segment_metadata",
            "sync_jobs",
            "outbound_revisions",
        ] {
            assert_eq!(count(&tx, table), 0);
        }
        assert_eq!(count(&tx, "messages"), 2);
        tx.commit().unwrap();
        assert_eq!(
            db.query_row(
                "SELECT value FROM settings WHERE key='caller-private-setting'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "true"
        );
    }

    #[test]
    fn initial_sync_does_not_build_other_scopes() {
        for mutation in [
            "DELETE FROM settings WHERE key='notebook_id'",
            "INSERT INTO settings VALUES('docs_web_session','true')",
            "INSERT INTO settings VALUES('sync_preflight_errors','[{}]')",
            "INSERT INTO settings VALUES('tui_auto_sync','true')",
            "UPDATE conversations SET external_id='dot:local'",
            "INSERT INTO checkpoints VALUES('ambiguous-send','true')",
            "PRAGMA foreign_keys=OFF;
             INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES('SEG-001',1,'uncertain','uncertain');
             PRAGMA foreign_keys=ON;",
        ] {
            let (_scratch, mut db) = unbuilt_fixture();
            db.execute_batch(mutation).unwrap();
            let before = count(&db,"sync_jobs");
            let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            assert_eq!(build_first_unprepared_in_transaction(&mut tx), Ok(None), "{mutation}");
            tx.commit().unwrap();
            assert_eq!(count(&db,"segments"),0);
            assert_eq!(count(&db,"outbound_revisions"),0);
            assert_eq!(count(&db,"sync_jobs"),before);
        }
    }

    #[test]
    fn shared_build_uses_existing_transaction_and_defers_commit() {
        let (scratch, mut db) = fixture("SEG-001");
        let outside = Connection::open(scratch.0.join("archive.sqlite")).unwrap();
        let original = record(&outside);
        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(build_in_transaction(&mut tx), Ok(TransactionBuild::Applied));
        let updated = record(&tx);
        assert_eq!(updated.0, 4);
        assert_eq!(updated.3, 2);
        assert!(updated.2.contains("current"));
        assert_eq!(
            original_digest(&tx, "SEG-001", "2025-01-01T00:00:00Z"),
            Some(updated.1.clone())
        );
        assert_eq!(record(&outside), original);
        tx.rollback().unwrap();
        assert_eq!(record(&outside), original);

        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(build_in_transaction(&mut tx), Ok(TransactionBuild::Applied));
        tx.commit().unwrap();
        assert_eq!(record(&outside), updated);
        let preserved: (String, Vec<u8>) = db.query_row(
            "SELECT j.stage,o.snapshot FROM sync_jobs j JOIN outbound_revisions o USING(segment_id,revision)",
             [], |r| Ok((r.get(0)?,r.get(1)?))
        ).unwrap();
        assert_eq!(preserved, ("docs_web_uncertain".into(), b"abc".to_vec()));
        assert!(!scratch.0.join("archive.sqlite.files").exists());
        assert!(!scratch.0.join("archive.sqlite.sync.lock").exists());
    }

    #[test]
    fn late_decline_rolls_back_only_build_savepoint() {
        let (_scratch, mut db) = fixture("invalid-id");
        let initial = record(&db);
        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute("INSERT INTO checkpoints VALUES('caller','untouched')", [])
            .unwrap();
        // The dirty sealed candidate passes SQL admission but the final
        // private projection cannot admit the malformed active ID.
        assert!(prepare(&tx).unwrap().is_some());
        assert_eq!(crate::valid_archive(&tx), Ok(()));
        assert_eq!(
            build_in_transaction(&mut tx),
            Ok(TransactionBuild::Unsupported)
        );
        assert_eq!(record(&tx), initial);
        tx.commit().unwrap();
        assert_eq!(record(&db), initial);
        assert_eq!(
            db.query_row(
                "SELECT value FROM checkpoints WHERE key='caller'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "untouched"
        );
    }

    #[test]
    fn wrong_transaction_and_stale_witness_do_not_start_a_build() {
        let (_scratch, mut db) = fixture("SEG-001");
        let plan = prepare(&db).unwrap().unwrap();
        let mut deferred = db.transaction().unwrap();
        assert_eq!(apply_for_private_export(&mut deferred, &plan), Err(ERROR));
        deferred.rollback().unwrap();

        let mut writer = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        writer
            .execute("UPDATE segments SET revision=4 WHERE id='SEG-001'", [])
            .unwrap();
        assert_eq!(apply_for_private_export(&mut writer, &plan), Ok(None));
        assert_eq!(record(&writer), (4, "".into(), "{}".into(), 0));
        writer.commit().unwrap();
    }

    #[test]
    fn temp_table_cannot_hide_orphan_from_first_assignment() {
        for shadow in [false, true] {
            let (_scratch, mut db) = fixture("SEG-001");
            db.execute_batch(
                "DELETE FROM outbound_revisions; DELETE FROM sync_jobs;
                 DELETE FROM segment_metadata; DELETE FROM segment_messages; DELETE FROM segments;
                 PRAGMA foreign_keys=OFF;
                 INSERT INTO sync_jobs(segment_id,revision,title,stage)
                 VALUES('SEG-001',1,'orphan','docs_web_uncertain');
                 PRAGMA foreign_keys=ON;",
            )
            .unwrap();
            if shadow {
                db.execute_batch("CREATE TEMP TABLE pragma_foreign_key_check(dummy INTEGER);")
                    .unwrap();
                let shadowed: bool = db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(
                    !shadowed,
                    "the legacy spelling must hit the empty TEMP table"
                );
            }
            assert!(main_has_orphan(&db).unwrap());
            let pending = prepare(&db).unwrap().unwrap();
            assert!(matches!(pending.0, Build::First(_)));
            let mut tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(apply_for_private_export(&mut tx, &pending), Ok(None));
            assert_eq!(
                tx.query_row("SELECT count(*) FROM main.segments", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert_eq!(
                tx.query_row("SELECT stage FROM main.sync_jobs", [], |r| r
                    .get::<_, String>(0))
                    .unwrap(),
                "docs_web_uncertain"
            );
            tx.commit().unwrap();
        }
    }

    #[test]
    fn temporary_triggers_cannot_observe_build_writes() {
        let (_scratch, mut db) = fixture("SEG-001");
        db.execute_batch(
            "CREATE TEMP TRIGGER bad AFTER UPDATE ON main.segments
            BEGIN INSERT INTO checkpoints VALUES('called','forbidden'); END;",
        )
        .unwrap();
        let original = record(&db);
        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(
            build_in_transaction(&mut tx),
            Ok(TransactionBuild::Unsupported)
        );
        assert_eq!(record(&tx), original);
        assert!(
            !tx.query_row("SELECT EXISTS(SELECT 1 FROM checkpoints)", [], |r| r
                .get::<_, bool>(0))
                .unwrap()
        );
    }
}
