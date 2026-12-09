//! Local-only comparison of attested historical Markdown in a pinned transaction.
//! Raw snapshots never leave this function except for structural chat IDs.
use super::{SCOPE_UNPORTED, UNAVAILABLE};
use crate::{CatalogResult, local_archive_build, render};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ROWS: usize = 65_536;

fn sections(snapshot: &str) -> HashMap<&str, Vec<&str>> {
    let mut parts = HashMap::<&str, Vec<&str>>::new();
    let mut previous = None;
    for (start, _) in snapshot.match_indices("## ") {
        if start != 0 && snapshot.as_bytes()[start - 1] != b'\n' {
            continue;
        }
        let Some(id) = snapshot.get(start + 3..start + 22) else {
            continue;
        };
        let bytes = id.as_bytes();
        if !bytes[..2].iter().all(u8::is_ascii_uppercase)
            || bytes[2] != b'-'
            || !bytes[3..]
                .iter()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
        {
            continue;
        }
        let suffix = format!("\n\n```yaml\nconversation_id: \"{id}\"\n");
        if !snapshot[start + 22..].starts_with(&suffix) {
            continue;
        }
        if let Some((prior, end)) = previous {
            parts
                .entry(prior)
                .or_default()
                .push(snapshot[end..start].trim_end_matches('\n'));
        }
        previous = Some((id, start + 22 + suffix.len()));
    }
    if let Some((id, end)) = previous {
        parts
            .entry(id)
            .or_default()
            .push(snapshot[end..].trim_end_matches('\n'));
    }
    parts
}

fn metadata(
    tx: &Transaction<'_>,
    segment: &str,
    chat: &str,
    refresh: bool,
) -> CatalogResult<Value> {
    if !refresh {
        let data = local_archive_build::metadata(tx, segment, chat).ok_or(SCOPE_UNPORTED)?;
        return Ok(
            json!({"id":chat, "platform":data["platform"], "title":data["title"],
            "models":data["models"], "created_at":data["created_at"], "updated_at":data["updated_at"]}),
        );
    }
    let (platform,title,models,created,updated): (String,Option<String>,String,Option<String>,Option<String>) = tx.query_row(
        "SELECT platform,title,models,created_at,updated_at FROM main.conversations WHERE id=?1",
        [chat], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).map_err(|_| UNAVAILABLE)?;
    let models: Vec<String> = serde_json::from_str(&models).map_err(|_| SCOPE_UNPORTED)?;
    Ok(
        json!({"id":chat,"platform":platform,"title":title,"models":models,"created_at":created,"updated_at":updated}),
    )
}

fn heading(
    schema: u8,
    chat: &str,
    sequence: u64,
    role: &str,
    platform: &str,
    kind: &str,
    timestamp: Option<&str>,
) -> CatalogResult<String> {
    if schema == 1 {
        let role = match role {
            "user" => "User",
            "assistant" => "Assistant",
            _ => return Err(SCOPE_UNPORTED),
        };
        let kind = match kind {
            "progress" => " · Progress",
            "thinking_summary" => " · Thinking Summary",
            _ => "",
        };
        return Ok(format!(
            "### {chat} · {sequence:04} · {role}{kind} · {}",
            timestamp.filter(|s| !s.is_empty()).unwrap_or("Unknown")
        ));
    }
    let speaker = if role == "user" {
        "User"
    } else {
        match platform {
            "chatgpt" => "ChatGPT",
            "claude" => "Claude",
            "gemini" => "Gemini",
            "codex" => "Codex",
            "opencode" => "OpenCode",
            _ => "Assistant",
        }
    };
    let kind = match kind {
        "progress" => " Progress",
        "thinking_summary" => " Thinking",
        _ => "",
    };
    let mut text = format!("### {speaker}{kind}");
    if let Some(stamp) = timestamp.filter(|s| !s.is_empty()) {
        // Reuse the reviewed clock only for its canonical input domain. Other
        // timestamp grammars must retain the authoritative fallback.
        let b = stamp.as_bytes();
        // A canonical date or timezone-less date/time cannot carry a Python
        // tzinfo. Whether fromisoformat accepts it or raises ValueError, the
        // Python compact heading omits the clock. Never interpret it as UTC.
        if b.len() >= 10
            && b[4] == b'-'
            && b[7] == b'-'
            && [0..4, 5..7, 8..10]
                .iter()
                .all(|r| b[r.clone()].iter().all(u8::is_ascii_digit))
            && (b.len() == 10
                || (matches!(b[10], b'T' | b' ')
                    && b[11..]
                        .iter()
                        .all(|c| matches!(c, b'0'..=b'9' | b':' | b'.' | b','))))
        {
            return Ok(text);
        }
        if b.len() < 20
            || !b.is_ascii()
            || b[4] != b'-'
            || b[7] != b'-'
            || b[10] != b'T'
            || b[13] != b':'
            || b[16] != b':'
            || ![0..4, 5..7, 8..10, 11..13, 14..16, 17..19]
                .iter()
                .all(|r| b[r.clone()].iter().all(u8::is_ascii_digit))
        {
            return Err(SCOPE_UNPORTED);
        }
        let clock = local_archive_build::compact_clock::PinnedCompactClock::open()
            .and_then(|c| c.compact_clock(Some(stamp)))
            .flatten()
            .ok_or(SCOPE_UNPORTED)?;
        use std::fmt::Write as _;
        write!(
            text,
            " | {:02}-{:02} {:02}:{:02}",
            clock.month, clock.day, clock.hour, clock.minute
        )
        .map_err(|_| UNAVAILABLE)?;
    }
    Ok(text)
}

pub(super) fn unchanged_chats(
    tx: &Transaction<'_>,
    segment: &str,
    old_revision: i64,
    revision: i64,
    content_hash: &str,
    sha: &str,
) -> CatalogResult<Vec<String>> {
    if old_revision > revision {
        return Ok(Vec::new());
    }
    let old: Option<Option<Vec<u8>>> = tx
        .query_row(
            "SELECT CASE WHEN typeof(snapshot)='blob' AND length(snapshot)<=?3 THEN snapshot END
         FROM main.outbound_revisions WHERE segment_id=?1 AND revision=?2",
            params![segment, old_revision, MAX_BYTES],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| UNAVAILABLE)?;
    let old = match old {
        None => return Ok(Vec::new()),
        Some(Some(old)) => old,
        Some(None) => return Err(SCOPE_UNPORTED),
    };
    if format!("{:x}", Sha256::digest(&old)) != sha {
        return Ok(Vec::new());
    }
    let old = std::str::from_utf8(&old).map_err(|_| SCOPE_UNPORTED)?;
    let prefix: Option<bool> = tx.query_row(
        "SELECT substr(CAST(snapshot AS BLOB),1,14)=CAST('---'||char(10)||'schema: 2'||char(10) AS BLOB)
         FROM main.outbound_revisions WHERE segment_id=?1 AND revision=?2",
        params![segment,revision], |r| r.get(0)).optional().map_err(|_| UNAVAILABLE)?;
    let schema = if prefix.unwrap_or(true) { 2 } else { 1 };
    let mut stmt = tx
        .prepare(
            "SELECT m.conversation_id,m.sequence,m.role,m.kind,m.timestamp,
                CASE WHEN length(CAST(m.text AS BLOB))<=?2 THEN m.text END
         FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
         JOIN main.conversations c ON c.id=m.conversation_id
         WHERE sm.segment_id=?1 AND NOT(c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
         ORDER BY sm.position LIMIT 65537",
        )
        .map_err(|_| UNAVAILABLE)?;
    let mut rows = stmt
        .query(params![segment, MAX_BYTES])
        .map_err(|_| UNAVAILABLE)?;
    let mut meta = BTreeMap::<String, Value>::new();
    let mut messages = Vec::new();
    let mut bytes = 0usize;
    while let Some(row) = rows.next().map_err(|_| UNAVAILABLE)? {
        let chat: String = row.get(0).map_err(|_| UNAVAILABLE)?;
        let seq: u64 = row.get(1).map_err(|_| UNAVAILABLE)?;
        let role: String = row.get(2).map_err(|_| UNAVAILABLE)?;
        let kind: String = row.get(3).map_err(|_| UNAVAILABLE)?;
        let timestamp: Option<String> = row.get(4).map_err(|_| UNAVAILABLE)?;
        let body: String = row.get(5).map_err(|_| SCOPE_UNPORTED)?;
        if !meta.contains_key(&chat) {
            let data = metadata(tx, segment, &chat, content_hash.is_empty())?;
            bytes = bytes.saturating_add(data.to_string().len());
            meta.insert(chat.clone(), data);
        }
        let platform = meta
            .get(&chat)
            .and_then(|m| m["platform"].as_str())
            .ok_or(SCOPE_UNPORTED)?;
        let heading = heading(
            schema,
            &chat,
            seq,
            &role,
            platform,
            &kind,
            timestamp.as_deref(),
        )?;
        bytes = bytes
            .saturating_add(body.len())
            .saturating_add(heading.len())
            .saturating_add(chat.len());
        if bytes > MAX_BYTES || messages.len() >= MAX_ROWS {
            return Err(SCOPE_UNPORTED);
        }
        messages.push(json!({"conversation_id":chat,"sequence":seq,"heading":heading,"body":body}));
    }
    // This renderer formats local raw Markdown only; it grants no permission
    // to send it. The receipt header is excluded from section comparison.
    let receipt = local_archive_build::receipt(tx, segment, revision).ok_or(SCOPE_UNPORTED)?;
    let wire = serde_json::to_vec(&json!({"version":4,"schema":schema,"segment_id":segment,
        "receipt":receipt,"metadata":meta.into_values().collect::<Vec<_>>(),"messages":messages}))
    .map_err(|_| UNAVAILABLE)?;
    let current = render::render_raw_owner_packet(&wire).map_err(|_| SCOPE_UNPORTED)?;
    let old = sections(old);
    Ok(sections(&current)
        .into_iter()
        .filter_map(|(chat, parts)| (old.get(chat) == Some(&parts)).then(|| chat.to_owned()))
        .collect())
}
