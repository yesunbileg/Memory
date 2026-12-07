//! Bounded reconstruction of an exact, never-dispatched pending revision.
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::PathBuf,
};

use rusqlite::{OptionalExtension, Transaction, params};
use rustix::{
    fs::{Mode, OFlags, open},
    process::geteuid,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{owner_transaction, read_request};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    archive: PathBuf,
    device: u64,
    inode: u64,
    binding: [Option<String>; 4],
    job: i64,
    segment: String,
    revision: i64,
    content_hash: String,
    old_title: String,
    title: String,
    text: String,
    snapshot: PathBuf,
}

fn staged(r: &Request) -> Option<bool> {
    let path = &r.snapshot;
    let parent = path.parent()?;
    if !path.is_absolute()
        || path.file_name()?.to_str()? != r.title
        || fs::canonicalize(parent).ok()? != parent
    {
        return Some(false);
    }
    if r.title != r.old_title {
        match fs::symlink_metadata(parent.join(&r.old_title)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Some(false),
        }
    }
    let file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    let before = file.metadata().ok()?;
    if !before.is_file()
        || before.uid() != geteuid().as_raw()
        || before.mode() & 0o077 != 0
        || before.nlink() != 1
        || before.len() != r.text.len() as u64
    {
        return Some(false);
    }
    let mut raw = Vec::new();
    file.take(before.len() + 1).read_to_end(&mut raw).ok()?;
    let current = fs::symlink_metadata(path).ok()?;
    Some(
        raw == r.text.as_bytes()
            && current.is_file()
            && (
                before.dev(),
                before.ino(),
                before.ctime(),
                before.ctime_nsec(),
            ) == (
                current.dev(),
                current.ino(),
                current.ctime(),
                current.ctime_nsec(),
            ),
    )
}

fn commit(tx: &Transaction<'_>, r: &Request, sha: &str) -> Option<bool> {
    for (key, expected) in [
        "notebook_id",
        "archive_instance_id",
        "notebook_identity",
        "storage_path",
    ]
    .into_iter()
    .zip(&r.binding)
    {
        let observed: Option<String> = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .ok()?;
        if &observed != expected {
            return Some(false);
        }
    }
    if !staged(r)? {
        return Some(false);
    }
    let changed = tx.execute(
        "UPDATE main.sync_jobs AS j SET title=?1,error=NULL
         WHERE j.id=?2 AND j.segment_id=?3 AND j.revision=?4 AND j.title=?5
           AND j.stage='pending' AND j.attempts=0 AND j.next_attempt=0 AND j.error IS NULL
           AND j.new_source_id IS NULL AND j.prior_source_ids IS NULL AND j.failure_phase IS NULL
           AND EXISTS(SELECT 1 FROM main.segments s WHERE s.id=j.segment_id
                      AND s.state IN ('open','sealed') AND s.revision=j.revision AND s.content_hash=?6)
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots WHERE job_id=j.id)
           AND NOT EXISTS(SELECT 1 FROM main.settings
                 WHERE key IN ('docs_web_session','cold_archive_plan','cold_archive_enabled'))
           AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema
                 WHERE name IN ('google_docs_parts','google_docs_publications'))
           AND NOT EXISTS(SELECT 1 FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')
           AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')
           AND NOT EXISTS(SELECT 1 FROM main.sync_jobs h WHERE h.segment_id=j.segment_id AND h.stage='missing')
           AND NOT EXISTS(SELECT 1 FROM main.segment_messages member
             JOIN main.messages m ON m.id=member.message_id
             JOIN main.conversations c ON c.id=m.conversation_id
             WHERE member.segment_id=j.segment_id AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')",
        params![r.title, r.job, r.segment, r.revision, r.old_title, r.content_hash],
    ).ok()?;
    if changed != 1 {
        return Some(false);
    }
    tx.execute(
        "INSERT OR IGNORE INTO main.outbound_revisions
         (segment_id,revision,masking_policy,sha256,snapshot) VALUES(?1,?2,3,?3,?4)",
        params![r.segment, r.revision, sha, r.text.as_bytes()],
    )
    .ok()?;
    let matches: bool = tx
        .query_row(
            "SELECT masking_policy=3 AND sha256=?3 AND snapshot=?4 FROM main.outbound_revisions
         WHERE segment_id=?1 AND revision=?2",
            params![r.segment, r.revision, sha, r.text.as_bytes()],
            |row| row.get(0),
        )
        .ok()?;
    Some(matches && staged(r)?)
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let r: Request = read_request(fd, "/memfd:memory-sync-pending-revision (deleted)")?;
    if r.binding[1].as_ref().is_none_or(String::is_empty)
        || r.job < 1
        || r.revision < 1
        || r.segment.is_empty()
        || r.segment.len() > 128
        || !r
            .segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || r.content_hash.len() != 64
        || !r
            .content_hash
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        || r.text.split_whitespace().count() > 500_000
    {
        return None;
    }
    let sha = format!("{:x}", Sha256::digest(r.text.as_bytes()));
    if r.title != format!("{}-r{}-{}.md", r.segment, r.revision, &sha[..16])
        || r.old_title != format!("{}-r{}-{}.md", r.segment, r.revision, &r.content_hash[..16])
    {
        return None;
    }
    let status = owner_transaction(&r.archive, r.device, r.inode, |tx| commit(tx, &r, &sha))?;
    writeln!(output, "memory-sync-pending-revision-v1 {status}").ok()?;
    output.flush().ok()
}
