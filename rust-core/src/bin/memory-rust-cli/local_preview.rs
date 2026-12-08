//! Native admission for empty or content-free ordinary masked previews.
//! Historical all-local Dot membership can still select a segment. Reconstruct
//! only its canonical structural header; never read or emit message text.

use memory_rust_catalog::local_sync_prequeue::supports_current_publication;
use rusqlite::{Connection, Transaction};
use serde::Serialize;
use sha2::{Digest, Sha256};

pub(super) enum Projection {
    Missing,
    Empty(Vec<u8>), // A report with no outbound body rows.
    Compatibility,
}

#[derive(Serialize)]
struct Preview<'a> {
    conversation_id: &'a str,
    segments: Vec<StructuralSegment>,
    note: &'static str,
}

#[derive(Serialize)]
struct StructuralSegment {
    segment_id: String,
    revision: i64,
    masking_policy: u8,
    sha256: String,
    text: String,
    blocked: bool,
}

const MAX_SEGMENTS: usize = 49;
const BASE: &str = include_str!("../../../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../../../src/ai_memory/archive-schema-revisions.sql");

fn closed_structure(tx: &Transaction<'_>) -> Result<bool, &'static str> {
    const ERR: &str = "preview_unavailable";
    let definition = |db: &Connection| -> rusqlite::Result<Vec<(String, String, Option<String>)>> {
        let mut rows = db.prepare(
            "SELECT type,name,CASE WHEN length(sql)<=16384 THEN sql END
             FROM main.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY LIMIT 100",
        )?;
        rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    };
    let canonical = Connection::open_in_memory().map_err(|_| ERR)?;
    canonical.execute_batch(BASE).map_err(|_| ERR)?;
    canonical.execute_batch(REVISIONS).map_err(|_| ERR)?;
    if definition(tx).map_err(|_| ERR)? != definition(&canonical).map_err(|_| ERR)?
        || tx
            .query_row("SELECT EXISTS(SELECT 1 FROM temp.sqlite_schema)", [], |r| {
                r.get::<_, bool>(0)
            })
            .map_err(|_| ERR)?
    {
        return Ok(false);
    }
    let mut check = tx
        .prepare("PRAGMA main.foreign_key_check")
        .map_err(|_| ERR)?;
    let mut rows = check.query([]).map_err(|_| ERR)?;
    Ok(rows.next().map_err(|_| ERR)?.is_none())
}

// The generic archive check admits historical and externally modified schemas.
// Require the builder's real four table contracts, including implicit rowids
// and collation. In-memory SQLite supplies the engine's own canonical spelling
// (no hand-maintained DDL copies or lossy SQL text normalization).
fn has_builder_schema(tx: &Transaction<'_>) -> Result<bool, &'static str> {
    fn definitions(db: &Connection) -> rusqlite::Result<Vec<(String, Option<String>)>> {
        let mut query = db.prepare(
            "SELECT name,CASE WHEN length(sql)<=4096 THEN sql END
             FROM main.sqlite_schema WHERE type='table' AND name IN
             ('conversations','messages','segments','segment_messages')
             ORDER BY name COLLATE BINARY",
        )?;
        query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }
    let canonical = Connection::open_in_memory().map_err(|_| "preview_unavailable")?;
    canonical
        .execute_batch(BASE)
        .map_err(|_| "preview_unavailable")?;
    Ok(definitions(tx).map_err(|_| "preview_unavailable")?
        == definitions(&canonical).map_err(|_| "preview_unavailable")?)
}

fn receipt(key: &[u8; 32], segment: &str, revision: i64) -> String {
    let mut inner = [0x36; 64];
    let mut outer = [0x5c; 64];
    for (index, byte) in key.iter().enumerate() {
        inner[index] ^= byte;
        outer[index] ^= byte;
    }
    let mut hash = Sha256::new();
    hash.update(inner);
    hash.update(format!("ai-memory-outbound\n3\n{segment}\n{revision}"));
    let mut result = Sha256::new();
    result.update(outer);
    result.update(hash.finalize());
    format!("{:x}", result.finalize())
}

fn structural_segments(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<Vec<StructuralSegment>>, &'static str> {
    const ERR: &str = "preview_unavailable";
    // Full compatibility still owns nonempty, saved-schema, or malformed
    // segments. This route never reads an archive message body/snapshot.
    let mut rows = tx
        .prepare(
            "SELECT s.id,s.revision,
          EXISTS(SELECT 1 FROM main.segment_messages sm
            LEFT JOIN main.messages m ON m.id=sm.message_id
            LEFT JOIN main.conversations c ON c.id=m.conversation_id
            WHERE sm.segment_id=s.id AND
              (c.id IS NULL OR c.platform!='chatgpt' OR substr(c.external_id,1,4)!='dot:')),
          EXISTS(SELECT 1 FROM main.outbound_revisions o
            WHERE o.segment_id=s.id AND o.revision=s.revision)
         FROM main.segments s WHERE s.state!='retired'
           AND EXISTS(SELECT 1 FROM main.segment_messages sm JOIN main.messages m
               ON m.id=sm.message_id WHERE sm.segment_id=s.id AND m.conversation_id=?1)
         ORDER BY s.id LIMIT 50",
        )
        .map_err(|_| ERR)?;
    let segments: Vec<(String, i64, bool, bool)> = rows
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|_| ERR)?
        .collect::<rusqlite::Result<_>>()
        .map_err(|_| ERR)?;
    if segments.is_empty() {
        return Ok(Some(Vec::new()));
    }
    // Even a body-free segment carries a policy-bound receipt/header. Leave
    // the current outbound format to the ordinary fallback, not legacy v3.
    if !supports_current_publication() {
        return Ok(None);
    }
    if !closed_structure(tx)?
        || segments.len() > MAX_SEGMENTS
        || segments.iter().any(|(id, rev, remote, saved)| {
            *remote
                || *saved
                || *rev < 1
                || !id.strip_prefix("SEG-").is_some_and(|suffix| {
                    (3..=18).contains(&suffix.len())
                        && suffix.bytes().all(|byte| byte.is_ascii_digit())
                })
        })
    {
        return Ok(None);
    }
    let raw: String = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key='receipt_key'",
            [],
            |r| r.get(0),
        )
        .map_err(|_| ERR)?;
    let key: String = serde_json::from_str(&raw).map_err(|_| ERR)?;
    if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key[2 * index..2 * index + 2], 16).map_err(|_| ERR)?;
    }
    // With zero outbound rows, policy-4 sees only static front matter, one
    // bounded numeric identifier, and hex (excluded by entropy grammar).
    // There are no document strings, credential fields, defaults, tokens,
    // code fences, or other user-provided text to classify.
    Ok(Some(segments.into_iter().map(|(segment_id, revision, _, _)| {
        let marker = receipt(&bytes, &segment_id, revision);
        let text = format!("---\nschema: 2\nsegment_id: {segment_id}\nmasking_policy: 4\narchive_receipt: {marker}\ntimezone: Asia/Ulaanbaatar\n---\n\n# {segment_id}\n");
        StructuralSegment {
            segment_id, revision, masking_policy: 4,
            sha256: format!("{:x}", Sha256::digest(text.as_bytes())),
            text, blocked: false,
        }
    }).collect()))
}

pub(super) fn project(tx: &Transaction<'_>, id: &str) -> Result<Projection, &'static str> {
    if !has_builder_schema(tx)? {
        return Ok(Projection::Compatibility);
    }
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.conversations WHERE id=?1)",
            [id],
            |row| row.get(0),
        )
        .map_err(|_| "preview_unavailable")?;
    if !exists {
        // The portable preview checks existence before making its private copy.
        return Ok(Projection::Missing);
    }
    // Python preview builds the ENTIRE temporary archive before selecting the
    // conversation. It can fail for unrelated pending/dirty work, and a pending
    // message can change segment membership. Admit only a proved no-op build,
    // and when its post-build rows are either empty or have no outbound body.
    // Historical Dot membership is still selected by the portable preview.
    let needs_compatibility: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.messages m
                 JOIN main.conversations c ON c.id=m.conversation_id
                 WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                   AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                     JOIN main.segments s ON s.id=sm.segment_id
                     WHERE sm.message_id=m.id AND s.state!='retired'))
             OR EXISTS(SELECT 1 FROM main.segments s WHERE s.state!='retired'
                 AND (typeof(s.content_hash)!='text' OR s.content_hash=''))
            ",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "preview_unavailable")?;
    if needs_compatibility {
        // Do not substitute stored snapshots for freshly rendered, rechecked
        // masked bytes. The existing implementation remains authoritative.
        return Ok(Projection::Compatibility);
    }
    let Some(segments) = structural_segments(tx, id)? else {
        return Ok(Projection::Compatibility);
    };
    let mut report = serde_json::to_vec_pretty(&Preview {
        conversation_id: id,
        segments,
        note: "Local only. An edit or a new import can change these bytes.",
    })
    .map_err(|_| "preview_unavailable")?;
    report.push(b'\n');
    Ok(Projection::Empty(report))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(BASE).unwrap();
        db.execute_batch(REVISIONS).unwrap();
        db.execute_batch(
            "INSERT INTO conversations (id,platform,external_id,account,models)
                VALUES ('local','chatgpt','dot:synthetic','local','[]'),
                ('remote','codex','synthetic','local','[]'),
                ('empty','codex','empty','local','[]');
             INSERT INTO messages (id,conversation_id,native_id,sequence,role,kind,text,content_hash)
                VALUES ('local-message','local','local-id',1,'user','text','dot','clean'),
                ('remote-message','remote','remote-id',1,'user','text','other','clean');
             INSERT INTO segments (id,state,created_at,content_hash)
                VALUES ('SEG-001','sealed','synthetic','clean');
             INSERT INTO segment_messages VALUES ('SEG-001','remote-message',0);",
        )
        .unwrap();
        db
    }

    #[test]
    fn noncanonical_rowid_schema_keeps_builder_error_portable() {
        let mut db = Connection::open_in_memory().unwrap();
        let without_rowid = BASE.replace(
            "UNIQUE(conversation_id,sequence)\n);",
            "UNIQUE(conversation_id,sequence)\n) WITHOUT ROWID;",
        );
        assert_ne!(BASE, without_rowid);
        db.execute_batch(&without_rowid).unwrap();
        db.execute(
            "INSERT INTO conversations (id,platform,external_id,account,models)
             VALUES ('local','chatgpt','dot:synthetic','local','[]')",
            [],
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        assert!(
            tx.prepare("SELECT m.* FROM messages m ORDER BY m.rowid")
                .is_err()
        );
        assert!(matches!(
            project(&tx, "local"),
            Ok(Projection::Compatibility)
        ));
        assert!(matches!(
            project(&tx, "missing"),
            Ok(Projection::Compatibility)
        ));
    }

    #[test]
    fn exact_empty_projection_for_local_or_message_free_conversation() {
        let mut db = fixture();
        let tx = db.transaction().unwrap();
        for id in ["local", "empty"] {
            let Projection::Empty(bytes) = project(&tx, id).unwrap() else {
                panic!("empty preview not projected");
            };
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                serde_json::json!({"conversation_id":id,"segments":[],"note":"Local only. An edit or a new import can change these bytes."})
            );
        }
        assert!(matches!(
            project(&tx, "remote"),
            Ok(Projection::Compatibility)
        ));
        assert!(matches!(project(&tx, "missing"), Ok(Projection::Missing)));
    }

    #[test]
    fn dirty_or_pending_unrelated_work_and_historical_local_membership_decline() {
        for sql in [
            "UPDATE segments SET content_hash=''",
            "DELETE FROM segment_messages",
            "INSERT INTO segment_messages VALUES ('SEG-001','local-message',1)",
            "UPDATE segments SET state='retired'",
            "UPDATE conversations SET platform='codex' WHERE id='local'",
        ] {
            let mut db = fixture();
            db.execute_batch(sql).unwrap();
            let tx = db.transaction().unwrap();
            assert!(
                matches!(project(&tx, "local"), Ok(Projection::Compatibility)),
                "{sql}"
            );
            assert!(
                matches!(project(&tx, "missing"), Ok(Projection::Missing)),
                "{sql}"
            );
        }
    }

    #[test]
    fn dot_only_membership_does_not_display_a_legacy_policy_header() {
        let mut db = fixture();
        db.execute_batch(
            r#"DELETE FROM segment_messages;
             DELETE FROM messages WHERE id='remote-message';
             UPDATE segments SET revision=1;
             INSERT INTO segment_messages VALUES ('SEG-001','local-message',0);"#,
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        assert!(matches!(
            project(&tx, "local"),
            Ok(Projection::Compatibility)
        ));
    }
}
