//! Partition the ordinary local OpenCode checkpoint namespace. This does not
//! open other donors or grant authority to migrate ambiguous existing rows.
use super::super::{NO, prepare_explicit_json_source};
use crate::import_writer::{Result, storage};
use rusqlite::{Transaction, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const SOURCE: &str = "opencode:local:";
const MEMBER: &str = "opencode-source-conversation:";
const MAX_DONORS: usize = 512;
const MAX_MESSAGES: usize = 262_144;
const MAX_KEY: usize = 8192 + 128;

pub(super) struct Admission {
    pub(super) new_donor: bool,
    pub(super) needs_binding: bool,
    pub(super) messages: usize,
    pub(super) versions: usize,
}

fn hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn source_key(s: &str) -> bool {
    let Some(raw) = s.strip_prefix(SOURCE) else {
        return false;
    };
    let path = Path::new(raw);
    !raw.contains('\0')
        && raw.len() <= 8192
        && path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        && (path.file_name().is_some_and(|name| name == "opencode.db")
            || prepare_explicit_json_source(path).is_some())
}

pub(super) fn bind(tx: &Transaction<'_>, key: &str, conversation: &str) -> Result<()> {
    if tx
        .execute(
            "INSERT INTO main.checkpoints(key,value) VALUES(?1,?2)",
            params![format!("{MEMBER}{key}"), conversation],
        )
        .map_err(storage)?
        != 1
    {
        return Err(NO);
    }
    Ok(())
}

/// Validate all membership/receipt keys before touching any target. The
/// caller separately compares the selected donor's exact prefix and versions.
/// Other donor bytes are never opened; their stored rows are not rewritten.
pub(super) fn admit(
    tx: &Transaction<'_>,
    key: &str,
    target: &str,
    saved: bool,
) -> Result<Admission> {
    if !source_key(key) {
        return Err(NO);
    }
    let (n_conversations, n_messages, n_checkpoints): (usize, usize, usize) = tx
        .query_row(
            "SELECT (SELECT count(*) FROM main.conversations),
                (SELECT count(*) FROM main.messages),
                (SELECT count(*) FROM main.checkpoints)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(storage)?;
    if n_conversations == 0
        || n_conversations > MAX_DONORS
        || n_messages == 0
        || n_messages > MAX_MESSAGES
        || n_checkpoints > MAX_MESSAGES + 2 * MAX_DONORS
    {
        return Err(NO);
    }

    // Each source fingerprint and member receipt is bounded and classified.
    // The original source checkpoint spelling and value stay compatible with
    // the legacy collector; the new companion stores the canonical local ID.
    let mut sources = BTreeSet::new();
    let mut members = BTreeMap::new();
    let mut statement = tx
        .prepare(
            "SELECT CASE WHEN typeof(key)='text' AND length(CAST(key AS BLOB))<=?1 THEN key END,
                CASE WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=64 THEN value END
           FROM main.checkpoints WHERE key NOT GLOB 'message-version:*' LIMIT ?2",
        )
        .map_err(storage)?;
    let mut rows = statement
        .query(params![MAX_KEY as i64, (2 * MAX_DONORS + 1) as i64])
        .map_err(storage)?;
    let mut ledger_count = 0;
    while let Some(row) = rows.next().map_err(storage)? {
        ledger_count += 1;
        if ledger_count > 2 * MAX_DONORS {
            return Err(NO);
        }
        let k: Option<String> = row.get(0).map_err(storage)?;
        let v: Option<String> = row.get(1).map_err(storage)?;
        let (k, v) = (k.ok_or(NO)?, v.ok_or(NO)?);
        if let Some(source) = k.strip_prefix(MEMBER) {
            if !source_key(source) || members.insert(source.to_owned(), v).is_some() {
                return Err(NO);
            }
        } else if source_key(&k) && hash(&v) {
            if !sources.insert(k) {
                return Err(NO);
            }
        } else {
            return Err(NO);
        }
    }
    if sources.len() != n_conversations || sources.contains(key) != saved {
        return Err(NO);
    }

    // Canonical schema guarantees unique (conversation_id,sequence), so
    // count/min/max certify a dense order. Every admitted decoded OpenCode
    // message has a timestamp and therefore must own one version checkpoint.
    // The total-count equality rejects orphaned versions and messages too.
    let mut counts = BTreeMap::new();
    let mut statement = tx.prepare(
        "SELECT c.id,c.platform,c.account,c.revision,count(m.id),min(m.sequence),max(m.sequence),
                count(p.key),sum(CASE WHEN p.key IS NOT NULL AND typeof(p.value)='text'
                                      AND length(CAST(p.value AS BLOB)) BETWEEN 1 AND 128
                                 THEN 1 ELSE 0 END)
           FROM main.conversations c LEFT JOIN main.messages m ON m.conversation_id=c.id
           LEFT JOIN main.checkpoints p ON p.key='message-version:'||m.id
           GROUP BY c.id LIMIT ?1"
    ).map_err(storage)?;
    let mut rows = statement
        .query([(MAX_DONORS + 1) as i64])
        .map_err(storage)?;
    let mut total = 0usize;
    while let Some(row) = rows.next().map_err(storage)? {
        let id: String = row.get(0).map_err(storage)?;
        let platform: String = row.get(1).map_err(storage)?;
        let account: String = row.get(2).map_err(storage)?;
        let revision: i64 = row.get(3).map_err(storage)?;
        let count: usize = row.get(4).map_err(storage)?;
        let first: Option<i64> = row.get(5).map_err(storage)?;
        let last: Option<usize> = row.get(6).map_err(storage)?;
        let versions: usize = row.get(7).map_err(storage)?;
        let valid_versions: usize = row.get(8).map_err(storage)?;
        if platform != "opencode"
            || account != "local"
            || revision < 1
            || count == 0
            || first != Some(1)
            || last != Some(count)
            || versions != count
            || valid_versions != count
            || counts.insert(id, count).is_some()
        {
            return Err(NO);
        }
        total = total.checked_add(count).ok_or(NO)?;
    }
    if counts.len() != n_conversations
        || total != n_messages
        || n_checkpoints != ledger_count + total
    {
        return Err(NO);
    }

    // A legacy singleton may acquire its one binding only when it is itself
    // explicitly selected and validated by the old exact-prefix algorithm.
    // No multi-donor inference, and no opening a different source pathname.
    if members.is_empty() {
        if !saved || sources.len() != 1 || !counts.contains_key(target) {
            return Err(NO);
        }
        let n = counts[target];
        return Ok(Admission {
            new_donor: false,
            needs_binding: true,
            messages: n,
            versions: n,
        });
    }
    let owned: BTreeSet<_> = members.values().cloned().collect();
    if members.len() != sources.len()
        || owned.len() != members.len()
        || members.keys().any(|source| !sources.contains(source))
        || owned.iter().any(|id| !counts.contains_key(id))
    {
        return Err(NO);
    }
    if saved {
        if members.get(key).map(String::as_str) != Some(target) {
            return Err(NO);
        }
        let n = *counts.get(target).ok_or(NO)?;
        Ok(Admission {
            new_donor: false,
            needs_binding: false,
            messages: n,
            versions: n,
        })
    } else {
        if n_conversations >= MAX_DONORS || counts.contains_key(target) {
            return Err(NO);
        }
        Ok(Admission {
            new_donor: true,
            needs_binding: false,
            messages: 0,
            versions: 0,
        })
    }
}
