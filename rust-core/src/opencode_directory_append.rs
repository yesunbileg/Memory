//! Existing single-session closed SQLite directory receipt admission.
//! The ordinary writer supplies the exact prefix and all transactional writes.
use super::{NO, membership::Admission};
use crate::import_writer::{Result, storage};
use rusqlite::{Transaction, params};

pub(super) fn admit(
    tx: &Transaction<'_>,
    key: &str,
    target: &str,
    saved: bool,
) -> Result<Admission> {
    if !saved || !key.starts_with("opencode:local:") || key.len() > 8192 + 128 {
        return Err(NO);
    }
    // No guessed per-session membership or new receipt spelling. One directory
    // receipt owns the entire existing archive, including every message version.
    let (valid, messages, versions, first, last): (
        bool,
        usize,
        usize,
        Option<usize>,
        Option<usize>,
    ) = tx
        .query_row(
            "SELECT (SELECT count(*) FROM main.conversations)=1
          AND EXISTS(SELECT 1 FROM main.conversations WHERE id=?2
              AND platform='opencode' AND account='local' AND revision>=1)
          AND EXISTS(SELECT 1 FROM main.checkpoints WHERE key=?1 AND typeof(value)='text'
              AND length(value)=64 AND value NOT GLOB '*[^0-9a-f]*')
          AND NOT EXISTS(SELECT 1 FROM main.checkpoints p WHERE p.key<>?1 AND NOT EXISTS(
              SELECT 1 FROM main.messages m WHERE m.conversation_id=?2
                  AND p.key='message-version:'||m.id AND typeof(p.value)='text'
                  AND length(CAST(p.value AS BLOB)) BETWEEN 1 AND 128))
          AND NOT EXISTS(SELECT 1 FROM main.messages WHERE conversation_id<>?2),
          count(m.id), count(p.key), min(m.sequence), max(m.sequence)
          FROM main.messages m LEFT JOIN main.checkpoints p ON p.key='message-version:'||m.id
          WHERE m.conversation_id=?2",
            params![key, target],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(storage)?;
    if !valid
        || messages == 0
        || messages > 262_144
        || versions != messages
        || first != Some(1)
        || last != Some(messages)
    {
        return Err(NO);
    }
    Ok(Admission {
        new_donor: false,
        needs_binding: false,
        messages,
        versions,
    })
}
