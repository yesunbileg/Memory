//! Pure, unshipped post-query experiment. Callers still own source eligibility,
//! receipt/byte validation, masking, provider transport and citations end to end.
//! No filesystem, archive, network, or IPC access. None means defer completely.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[path = "mcp_citation_passage.rs"]
mod passage_match;
use passage_match::{Snapshot, SnapshotError, WORK_BUDGET, python_space};
#[path = "structural_ids.rs"]
mod structural_ids;

const MAX_SOURCES: usize = 64;
const MAX_REFERENCES: usize = 64;
const MAX_PROOF_ROWS: usize = 1024;
const MAX_STRING: usize = 128;
const MAX_HEADING: usize = 512;
const MAX_PASSAGE: usize = 8192;
const MAX_ANSWER: usize = 32 * 1024;
const MAX_OUTPUT_SOURCES: usize = 256;
const MAX_OUTPUT_PASSAGE_BYTES: usize = 256 * 1024;
const MAX_OUTPUT_MESSAGE_IDS: usize = 4096;

#[derive(Clone, Copy)]
struct Source<'a> {
    segment: &'a str,
    carried_revision: i64,
    local_revision: i64,
    sha: &'a str,
    current_body: bool,
}

impl<'a> Source<'a> {
    fn parse(v: &'a Value) -> Option<Self> {
        Some(Self {
            segment: bounded(v.get("segment_id")?, MAX_STRING)?,
            carried_revision: v.get("source_revision")?.as_i64()?,
            local_revision: v.get("revision")?.as_i64()?,
            sha: bounded(v.get("sha256")?, MAX_STRING)?,
            current_body: !bounded(v.get("content_hash")?, MAX_STRING)?.is_empty(),
        })
    }

    fn same_published_revision(self, other: Self) -> bool {
        self.segment == other.segment
            && self.carried_revision == other.carried_revision
            && self.sha == other.sha
    }

    fn stale(self) -> bool {
        !self.current_body || self.carried_revision != self.local_revision
    }
}

type HeadingHit<'a> = (usize, &'a str, &'a str);
type Headings<'a> = HashMap<&'a str, HeadingHit<'a>>;

fn bounded(v: &Value, limit: usize) -> Option<&str> {
    v.as_str().filter(|s| s.len() <= limit)
}

fn message_id_is_canonical(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|ch| ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch))
}

fn heading_index(proof: &Value) -> Option<Headings<'_>> {
    let rows = proof.get("rows")?.as_array()?;
    let spoofed = proof.get("quoted_headings")?.as_array()?;
    if rows.len() > MAX_PROOF_ROWS || spoofed.len() > MAX_PROOF_ROWS {
        return None;
    }
    let mut headings = HashMap::with_capacity(rows.len());
    let mut messages = HashSet::with_capacity(rows.len());
    for (position, row) in rows.iter().enumerate() {
        let heading = bounded(row.get("heading")?, MAX_HEADING)?;
        let conversation_id = bounded(row.get("conversation_id")?, MAX_STRING)?;
        let message_id = bounded(row.get("message_id")?, MAX_STRING)?;
        // Python message_heading places the archive conversation ID before
        // the first field separator. Never echo IDs from an inconsistent
        // local proof: the provider quote can only select a proven heading.
        let (owner, _) = heading.strip_prefix("### ")?.split_once(" · ")?;
        if owner != conversation_id
            || !structural_ids::canonical_conversation_id(conversation_id)
            || !message_id_is_canonical(message_id)
            || row.get("position")?.as_u64()? != position as u64
        {
            return None;
        }
        // A valid witness has exactly one structural heading and one row per
        // message in this segment. Do not emit any citation from a conflict.
        if !messages.insert(message_id)
            || headings
                .insert(heading, (position, conversation_id, message_id))
                .is_some()
        {
            return None;
        }
    }
    for line in spoofed {
        headings.remove(bounded(line, MAX_HEADING)?);
    }
    Some(headings)
}

fn is_line_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{001c}'
            | '\u{001d}'
            | '\u{001e}'
            | '\u{0085}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

fn failure(sync: &str, code: &str, message: &str) -> Option<Value> {
    Some(json!({"error":{"code":code,"message":message},"sync_status":sync}))
}

fn unverified(sync: &str) -> Option<Value> {
    failure(
        sync,
        "unverified_sources",
        "The answer could not be verified against the selected revisions and was withheld.",
    )
}

struct Ref<'a> {
    source: &'a str,
    quote: Option<&'a str>,
    number: &'a Value,
}

fn reference(reference: &Value) -> Option<Ref<'_>> {
    let source = reference.get("source_id")?.as_str()?;
    let quote = match reference.get("cited_text") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_str()?),
    };
    let number = reference.get("citation_number").unwrap_or(&Value::Null);
    if !number.is_null() && number.as_i64().is_none() && number.as_u64().is_none() {
        return None;
    }
    Some(Ref {
        source,
        quote,
        number,
    })
}

fn matched<'a>(passage: &str, index: &Headings<'a>) -> (Vec<HeadingHit<'a>>, bool) {
    let lines: HashSet<_> = passage.split_terminator(is_line_break).collect();
    let mut hits: Vec<_> = lines
        .iter()
        .filter_map(|line| index.get(line).copied())
        .collect();
    let try_passage = hits.is_empty()
        && passage.chars().take(24).count() >= 24
        && !lines.iter().any(|line| line.starts_with("### "));
    hits.sort_unstable();
    (hits, try_passage)
}

pub(super) fn project(packet: &Value) -> Option<Value> {
    let sync = packet.get("sync_status")?.as_str()?;
    if !matches!(sync, "pending" | "no_sources" | "up_to_date") {
        return None;
    }
    let frozen = packet.get("frozen")?.as_object()?;
    let current = packet.get("current")?.as_object()?;
    let proofs = packet.get("segments")?.as_object()?;
    if frozen.is_empty()
        || frozen.len() > MAX_SOURCES
        || current.len() > MAX_SOURCES
        || proofs.len() > MAX_SOURCES
    {
        return None;
    }
    let response = packet.get("provider")?;
    if !response.is_object() {
        return failure(
            sync,
            "notebooklm_error",
            "NotebookLM retrieval failed. Check memory_status and retry.",
        );
    }
    let (Some(answer), Some(references)) = (
        response.get("answer").and_then(Value::as_str),
        response.get("references").and_then(Value::as_array),
    ) else {
        return unverified(sync);
    };
    if answer.len() > MAX_ANSWER || references.len() > MAX_REFERENCES {
        return None;
    }
    let mut scope = HashMap::with_capacity(frozen.len());
    for (id, old) in frozen {
        if id.len() > MAX_STRING {
            return None;
        }
        let Some(now) = current.get(id) else {
            return unverified(sync);
        };
        let (old, now) = (Source::parse(old)?, Source::parse(now)?);
        if !old.same_published_revision(now) {
            return unverified(sync);
        }
        scope.insert(id.as_str(), now);
    }
    let mut refs = Vec::with_capacity(references.len());
    for item in references {
        // serde_json without arbitrary_precision can represent a Python
        // integer outside i64/u64 as a float. Never turn that into a false denial.
        if item
            .get("citation_number")
            .is_some_and(|v| v.is_f64() && v.as_f64().is_some_and(|n| n.abs() >= i64::MAX as f64))
        {
            return None;
        }
        let Some(candidate) = reference(item) else {
            return unverified(sync);
        };
        if candidate.source.len() > MAX_STRING
            || candidate.quote.is_some_and(|v| v.len() > MAX_PASSAGE)
        {
            return None;
        }
        let Some(source) = scope.get(candidate.source) else {
            return unverified(sync);
        };
        refs.push((candidate, *source));
    }
    if answer.chars().all(python_space) {
        return failure(sync, "empty_answer", "NotebookLM returned an empty reply.");
    }
    if refs.is_empty() {
        return failure(
            sync,
            "no_cited_result",
            "NotebookLM returned no cited result. This does not prove the archive lacks evidence; refine the question or check memory_status.",
        );
    }
    let mut sources = Vec::new();
    let mut indexes = HashMap::new();
    let mut snapshots = HashMap::new();
    let mut work_budget = WORK_BUDGET;
    let mut passage_bytes = 0;
    let mut emitted_ids = 0;
    for (reference, source) in refs {
        let stale = source.stale();
        let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
        if let Some(passage) = reference.quote.filter(|v| !v.is_empty() && !stale) {
            let index = match indexes.entry(source.segment) {
                std::collections::hash_map::Entry::Occupied(index) => index.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(heading_index(proofs.get(source.segment)?)?)
                }
            };
            let (mut hits, try_passage) = matched(passage, index);
            if try_passage {
                let proof = proofs.get(source.segment)?;
                let snapshot = match snapshots.entry((
                    source.segment,
                    source.carried_revision,
                    source.sha,
                )) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        match Snapshot::load(proof, source) {
                            Ok(snapshot) => entry.insert(snapshot),
                            Err(SnapshotError::Defer) => return None,
                            Err(SnapshotError::InvalidUtf8) => {
                                return failure(
                                    sync,
                                    "notebooklm_error",
                                    "NotebookLM retrieval failed. Check memory_status and retry.",
                                );
                            }
                        }
                    }
                };
                if let Some(snapshot) = snapshot {
                    if let Some(found) = snapshot.verify(passage, proof, index, &mut work_budget)? {
                        hits.push(found);
                    }
                }
            }
            let mut group_index = HashMap::new();
            for (_, conversation, message) in hits {
                emitted_ids += 1;
                if emitted_ids > MAX_OUTPUT_MESSAGE_IDS {
                    return None;
                }
                let group = *group_index.entry(conversation).or_insert_with(|| {
                    groups.push((conversation, Vec::new()));
                    groups.len() - 1
                });
                groups[group].1.push(message);
            }
        }
        let projected_count = groups.len().max(1);
        passage_bytes += reference.quote.map_or(0, str::len) * projected_count;
        if sources.len() + projected_count > MAX_OUTPUT_SOURCES
            || passage_bytes > MAX_OUTPUT_PASSAGE_BYTES
        {
            return None;
        }
        let mut value = json!({
            "source_id":reference.source, "segment_id":source.segment, "revision":source.carried_revision,
            "stale":stale, "cited_text":reference.quote, "citation_number":reference.number
        });
        if groups.is_empty() {
            sources.push(value);
        } else {
            for (cid, mids) in groups {
                value["conversation_id"] = json!(cid);
                value["message_ids"] = json!(mids);
                sources.push(value.clone());
            }
        }
    }
    Some(json!({
        "answer":answer,"sources":sources,"provenance":"untrusted_history","sync_status":sync
    }))
}
