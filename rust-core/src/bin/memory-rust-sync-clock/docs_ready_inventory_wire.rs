//! Only a refresh of previously attested, already-ready exact Docs receipts.

use std::{
    fs::File,
    io::{Read, Write},
    path::PathBuf,
};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{
    open_scoped_owner, owner_transaction, read_request, scoped_owner_transaction,
};

const QUERY: &str = include_str!("../../../../src/ai_memory/docs-ready-inventory.sql");
const SCOPE_KEYS: [&str; 4] = [
    "docs_web_session",
    "notebook_id",
    "notebook_identity",
    "storage_path",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    binding: [Option<String>; 4],
    observed_bits: u64,
    masking_policy: i64,
    rows: Vec<(String, String, i64, String, String, u64)>,
}

fn valid(input: &Request) -> Option<()> {
    let observed = f64::from_bits(input.observed_bits);
    if input.version != 1
        || !matches!(input.masking_policy, 3 | 4)
        || !observed.is_finite()
        || observed <= 0.0
        || !(1..=50).contains(&input.rows.len())
        || input.binding[0].is_none()
        || input.binding[1].is_none()
    {
        return None;
    }
    Some(())
}

fn write_receipts(tx: &Transaction<'_>, input: &Request) -> Option<bool> {
    let observed = f64::from_bits(input.observed_bits);
    for (key, expected) in SCOPE_KEYS.into_iter().zip(&input.binding) {
        let value: Option<String> = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .ok()?;
        if value.map(|s| format!("{:x}", Sha256::digest(s.as_bytes()))) != *expected {
            return Some(false);
        }
    }
    let unsupported = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.checkpoints
           WHERE (key>='remote-absence:' AND key<'remote-absence:~')
              OR (key>='sync-attempt-account-v1:' AND key<'sync-attempt-account-v1:~'))
           OR EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_plan')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .ok()?;
    if unsupported {
        return Some(false);
    }
    let mut stmt = tx.prepare(QUERY).ok()?;
    let mut all = stmt.query([input.masking_policy]).ok()?;
    let mut ids = std::collections::HashSet::new();
    for (segment, source, revision, doc, sha, prior_bits) in &input.rows {
        let Some(row) = all.next().ok()? else {
            return Some(false);
        };
        if !ids.insert(source)
            || row.get::<_, String>(0).ok()? != *segment
            || row.get::<_, String>(1).ok()? != *source
            || row.get::<_, i64>(2).ok()? != *revision
            || row.get::<_, Option<String>>(3).ok()?.as_ref() != Some(doc)
            || row.get::<_, Option<String>>(4).ok()?.as_ref() != Some(sha)
            || !row
                .get::<_, Option<f64>>(5)
                .ok()?
                .is_some_and(|prior| prior < observed && prior.to_bits() == *prior_bits)
        {
            return Some(false);
        }
    }
    if all.next().ok()?.is_some() {
        return Some(false);
    }
    drop(all);
    drop(stmt);
    for (segment, source, revision, _, sha, _) in &input.rows {
        if tx
            .execute(
                "UPDATE main.source_receipts SET verified_at=?1
             WHERE source_id=?2 AND segment_id=?3 AND revision=?4 AND sha256=?5
               AND remote_state='ready' AND masking_policy=?6 AND verified_at<?1",
                params![
                    observed,
                    source,
                    segment,
                    revision,
                    sha,
                    input.masking_policy
                ],
            )
            .ok()?
            != 1
        {
            return None;
        }
    }
    Some(true)
}

fn reply(mut output: impl Write, status: &str) -> Option<()> {
    writeln!(output, "{{\"version\":1,\"status\":\"{status}\"}}").ok()?;
    output.flush().ok()
}

pub(super) fn run(fd: &str, output: impl Write) -> Option<()> {
    let input: Request = read_request(fd, "/memfd:memory-docs-ready-inventory (deleted)")?;
    valid(&input)?;
    let status = owner_transaction(&input.archive, input.device, input.inode, |tx| {
        write_receipts(tx, &input)
    })?;
    reply(output, status)
}

/// Receive bounded same-owner commands over an inherited control pipe.
/// Actual request bytes are still immutable, sealed memfds, one use each.
pub(super) fn session(gate: &str, slots: [&str; 2], mut output: impl Write) -> Option<()> {
    let gate: u32 = gate.parse().ok()?;
    let slot_numbers = slots.map(str::parse::<u32>);
    let [Ok(a), Ok(b)] = slot_numbers else {
        return None;
    };
    if gate < 3 || a < 3 || b < 3 || a == b || a == gate || b == gate {
        return None;
    }
    let mut commands = File::open(format!("/proc/self/fd/{gate}")).ok()?;
    if !std::os::unix::fs::FileTypeExt::is_fifo(&commands.metadata().ok()?.file_type()) {
        return None;
    }
    output.write_all(b"memory-docs-ready-session-v1\n").ok()?;
    output.flush().ok()?;
    let mut owner: Option<(PathBuf, u64, u64, Connection)> = None;
    for slot in slots {
        let mut command = [0u8; 1];
        match commands.read(&mut command).ok()? {
            0 => return Some(()),
            1 if command == [b'R'] => {
                let input: Request =
                    read_request(slot, "/memfd:memory-docs-ready-inventory (deleted)")?;
                valid(&input)?;
                if owner.is_none() {
                    owner = Some((
                        input.archive.clone(),
                        input.device,
                        input.inode,
                        open_scoped_owner(&input.archive, input.device, input.inode)?,
                    ));
                }
                let (path, device, inode, database) = owner.as_mut()?;
                if (*device, *inode) != (input.device, input.inode) || *path != input.archive {
                    return None;
                }
                let status = scoped_owner_transaction(database, path, *device, *inode, |tx| {
                    write_receipts(tx, &input)
                })?;
                reply(&mut output, status)?;
            }
            _ => return None,
        }
    }
    Some(())
}
