//! Execute the receipt/omission portion of a verified ordinary inventory plan.
//!
//! The synchronous callback is the caller's already-locked SQLite connection.
//! Rust chooses all SQL and ordering; the callback binds the frozen row facts
//! and reports changes. Neither this function nor the callback may begin,
//! commit, roll back, open a connection, or perform a provider operation.

use super::INVALID;

// SQL bytes are static and valid for the duration of the call. No caller data
// pointers are dereferenced by Rust and the callback is never retained.
// ordinal == BATCH identifies the single receipt refresh statement.
type Execute = extern "C" fn(*const u8, usize, u64) -> i64;
const BATCH: u64 = u64::MAX;

const READY_RECEIPTS: &str = "UPDATE source_receipts
    SET remote_state='ready',verified_at=:now
    WHERE source_id IN (SELECT json_extract(value,'$[0]') FROM json_each(:observations))";
const MIXED_RECEIPTS: &str = "WITH observations(id,state) AS (
    SELECT json_extract(value,'$[0]'),CASE
        WHEN json_extract(value,'$[1]')<=4 THEN 'ready'
        WHEN json_extract(value,'$[1]')<=7 THEN 'unready'
        ELSE 'missing' END FROM json_each(:observations))
    UPDATE source_receipts
    SET remote_state=(SELECT state FROM observations WHERE id=source_receipts.source_id),
        verified_at=:now WHERE source_id IN (SELECT id FROM observations)";
const CAPTURE_NULL: &str = "INSERT OR IGNORE INTO checkpoints(key,value)
    VALUES('remote-absence:'||:segment||':'||:revision,'null')";
const CAPTURE_DONE: &str = "INSERT OR IGNORE INTO checkpoints(key,value)
    VALUES('remote-absence:'||:segment||':'||:revision,'\"done\"')";
const CAPTURE_CLEANUP: &str = "INSERT OR IGNORE INTO checkpoints(key,value)
    VALUES('remote-absence:'||:segment||':'||:revision,'\"cleanup\"')";
const MARK_MISSING: &str = "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id,error)
    VALUES(:segment,:revision,:segment||'-r'||:revision||'-missing.md',
           'missing',:source,'remote_missing') ON CONFLICT(segment_id,revision)
    DO UPDATE SET stage='missing',error='remote_missing',next_attempt=0";
const SEAL_SEGMENT: &str = "UPDATE segments SET state='sealed' WHERE id=:segment AND state='open'";
const REMOVE_HOLD: &str = "DELETE FROM sync_jobs
    WHERE segment_id=:segment AND revision=:revision AND stage='missing' AND error='remote_missing'";
const RESTORE_DONE: &str = "UPDATE sync_jobs SET stage='done',error=NULL,next_attempt=0
    WHERE segment_id=:segment AND revision=:revision AND stage='missing' AND error='remote_missing'";
const RESTORE_CLEANUP: &str = "UPDATE sync_jobs SET stage='cleanup',error=NULL,next_attempt=0
    WHERE segment_id=:segment AND revision=:revision AND stage='missing' AND error='remote_missing'";
const CLEAR_OMISSION: &str = "DELETE FROM checkpoints
    WHERE key='remote-absence:'||:segment||':'||:revision";

fn execute(call: Execute, sql: &'static str, ordinal: u64) -> Option<i64> {
    let changes = call(sql.as_ptr(), sql.len(), ordinal);
    (changes >= 0).then_some(changes)
}

fn apply(count: u64, words: [u64; 4], call: Execute) -> Option<()> {
    // Validate the entire vector before the first callback. A retired row is
    // represented by zero. This is a consumer of verified slot-16 decisions,
    // not another planner and not permission to retry a send.
    if count > 50 {
        return None;
    }
    let mut actions = [0u64; 60];
    for (chunk, mut word) in words.into_iter().enumerate() {
        for slot in 0..15 {
            let ordinal = chunk * 15 + slot;
            let action = word & 15;
            word >>= 4;
            if action > 11 || (ordinal as u64 >= count && action != 0) {
                return None;
            }
            actions[ordinal] = action;
        }
        if word != 0 {
            return None;
        }
    }
    let actions = &actions[..count as usize];
    if !actions.iter().any(|&action| action != 0) {
        return Some(());
    }
    let receipt_sql = if actions.iter().all(|&action| action <= 4) {
        READY_RECEIPTS
    } else {
        MIXED_RECEIPTS
    };
    execute(call, receipt_sql, BATCH)?;

    // As in the ordinary owner, refresh every receipt before changing any
    // omission journal. Unready queue transitions are deliberately external.
    for (ordinal, &action) in actions.iter().enumerate() {
        let ordinal = ordinal as u64;
        if action >= 8 {
            if let Some(sql) = match action {
                9 => Some(CAPTURE_NULL),
                10 => Some(CAPTURE_DONE),
                11 => Some(CAPTURE_CLEANUP),
                _ => None,
            } {
                execute(call, sql, ordinal)?;
            }
            execute(call, MARK_MISSING, ordinal)?;
            execute(call, SEAL_SEGMENT, ordinal)?;
        } else if let Some(sql) = match action {
            2 => Some(REMOVE_HOLD),
            3 => Some(RESTORE_DONE),
            4 => Some(RESTORE_CLEANUP),
            _ => None,
        } {
            let changes = execute(call, sql, ordinal)?;
            if changes > 1 {
                return None;
            }
            if changes == 1 {
                execute(call, CLEAR_OMISSION, ordinal)?;
            }
        }
    }
    Some(())
}

/// 1: completed on the borrowed connection; INVALID: abort its transaction.
/// No reply is a commit receipt. The existing Python owner alone commits.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_apply_receipts_v1(
    count: u64, w0: u64, w1: u64, w2: u64, w3: u64, call: Option<Execute>,
) -> u64 {
    let Some(call) = call else { return INVALID; };
    if apply(count, [w0, w1, w2, w3], call).is_some() { 1 } else { INVALID }
}

// Matched package capability for the canonical direct archive writer. Older
// wheels retain the callback path. This is not a commit or plan receipt.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_direct_commit_v1() -> u64 {
    1
}
