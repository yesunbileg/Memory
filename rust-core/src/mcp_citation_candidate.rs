//! Pure post-query citation candidates and the bounded exact-heading bridge. Callers still own source eligibility,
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

type Groups<'a> = Vec<(&'a str, Vec<&'a str>)>;

fn group_hits<'a>(hits: Vec<HeadingHit<'a>>, emitted_ids: &mut usize) -> Option<Groups<'a>> {
    let mut groups: Groups<'a> = Vec::new();
    let mut group_index = HashMap::new();
    for (_, conversation, message) in hits {
        *emitted_ids += 1;
        if *emitted_ids > MAX_OUTPUT_MESSAGE_IDS {
            return None;
        }
        let group = *group_index.entry(conversation).or_insert_with(|| {
            groups.push((conversation, Vec::new()));
            groups.len() - 1
        });
        groups[group].1.push(message);
    }
    Some(groups)
}

fn digest(value: &Value) -> Option<&str> {
    let value = value.as_str()?;
    message_id_is_canonical(value).then_some(value)
}

/// Exact heading matching only, with per-call HMAC digests replacing every raw
/// heading and provider quote. The trusted parent owns scope and provenance;
/// this projection cannot authorize retrieval or expand the evidence set.
pub(super) fn project_heading_digests(packet: &Value) -> Option<Value> {
    let root = packet.as_object()?;
    if root.len() != 3 || root.get("version")?.as_u64()? != 1 {
        return None;
    }
    let segments = root.get("segments")?.as_array()?;
    let refs = root.get("references")?.as_array()?;
    if segments.is_empty() || segments.len() > 16 || refs.is_empty() || refs.len() > MAX_REFERENCES
    {
        return None;
    }
    let mut rows = 0;
    let mut indexes = Vec::with_capacity(segments.len());
    for segment in segments {
        let values = segment.as_array()?;
        rows += values.len();
        if values.len() > 256 || rows > 512 {
            return None;
        }
        let mut index = Headings::with_capacity(values.len());
        let mut mids = HashSet::with_capacity(values.len());
        let mut orders = HashSet::with_capacity(values.len());
        for value in values {
            let [hashed, cid, mid, order]: &[Value; 4] =
                value.as_array()?.as_slice().try_into().ok()?;
            let hashed = digest(hashed)?;
            let cid = bounded(cid, MAX_STRING)?;
            let mid = digest(mid)?;
            let order = usize::try_from(order.as_u64()?).ok()?;
            if order >= 256
                || !structural_ids::canonical_conversation_id(cid)
                || !mids.insert(mid)
                || !orders.insert(order)
                || index.insert(hashed, (order, cid, mid)).is_some()
            {
                return None;
            }
        }
        indexes.push(index);
    }
    let mut emitted_ids = 0;
    let mut output = Vec::with_capacity(refs.len());
    let mut projected = 0;
    for reference in refs {
        if reference.is_null() {
            projected += 1;
            if projected > MAX_OUTPUT_SOURCES {
                return None;
            }
            output.push(Vec::new());
            continue;
        }
        let [slot, digests]: &[Value; 2] = reference.as_array()?.as_slice().try_into().ok()?;
        let index = indexes.get(usize::try_from(slot.as_u64()?).ok()?)?;
        let digests = digests.as_array()?;
        if digests.is_empty() || digests.len() > 64 {
            return None;
        }
        let mut seen = HashSet::new();
        let mut hits = Vec::new();
        for hashed in digests {
            let hashed = digest(hashed)?;
            if !seen.insert(hashed) {
                return None;
            }
            if let Some(hit) = index.get(hashed) {
                hits.push(*hit);
            }
        }
        hits.sort_unstable();
        let groups = group_hits(hits, &mut emitted_ids)?;
        projected += groups.len().max(1);
        if projected > MAX_OUTPUT_SOURCES {
            return None;
        }
        output.push(groups);
    }
    Some(json!({"version":1,"groups":output}))
}

fn exact_sync_health(value: &Value) -> Option<&'static str> {
    let proof = value.as_object()?;
    if let Some(coverage) = proof.get("coverage") {
        if proof.len() != 2 || !(1..=MAX_SOURCES as u64).contains(&proof.get("eligible")?.as_u64()?)
        {
            return None;
        }
        let chats = coverage.as_array()?;
        if chats.is_empty() || chats.len() > 256 {
            return None;
        }
        let mut waiting = false;
        let mut total_messages = 0_u64;
        for row in chats {
            let [total, ready]: &[Value; 2] = row.as_array()?.as_slice().try_into().ok()?;
            let (total, ready) = (total.as_u64()?, ready.as_u64()?);
            if total == 0 || ready > total {
                return None;
            }
            total_messages = total_messages.checked_add(total)?;
            waiting |= ready < total;
        }
        if total_messages < 4096 {
            return None;
        }
        return Some(if waiting { "pending" } else { "up_to_date" });
    }
    if proof.len() != 1 {
        return None;
    }
    if let Some(phase) = proof.get("job") {
        return (1..=9).contains(&phase.as_u64()?).then_some("pending");
    }
    let [state, missing, stale, empty]: &[Value; 4] = proof
        .get("segment")?
        .as_array()?
        .as_slice()
        .try_into()
        .ok()?;
    let marked = [missing.as_bool()?, stale.as_bool()?, empty.as_bool()?];
    (matches!(state.as_u64()?, 1 | 2) && marked.contains(&true)).then_some("pending")
}

/// Correlate the opaque receipt witnesses and source slots selected by the
/// canonical parent. A labelled heading proof can only be used for the same
/// local segment as that source, and is never used for stale revisions.
pub(super) fn project_scoped_headings(mut packet: Value) -> Option<Value> {
    let root = packet.as_object_mut()?;
    let version = root.get("version")?.as_u64()?;
    let has_health = matches!(version, 4 | 5);
    if root.len() != if has_health { 5 } else { 4 } || !matches!(version, 2..=5) {
        return None;
    }
    let sync_status = if has_health {
        let witness = root.remove("sync_health")?;
        if version == 5 && witness.get("coverage").is_none() {
            return None;
        }
        Some(exact_sync_health(&witness)?)
    } else {
        None
    };
    let mut segments = root.remove("segments")?;
    let segments = segments.as_array_mut()?;
    if segments.is_empty() || segments.len() > 16 {
        return None;
    }
    let mut by_segment = HashMap::with_capacity(segments.len());
    let mut proofs = Vec::with_capacity(segments.len());
    for (slot, record) in segments.iter_mut().enumerate() {
        let [tag, proof]: &mut [Value; 2] =
            record.as_array_mut()?.as_mut_slice().try_into().ok()?;
        if by_segment.insert(digest(tag)?.to_owned(), slot).is_some() {
            return None;
        }
        proofs.push(proof.take());
    }
    let scope = root.remove("scope")?;
    let scope = scope.as_array()?;
    if scope.is_empty() || scope.len() > MAX_SOURCES {
        return None;
    }
    let mut witnesses = HashSet::with_capacity(scope.len());
    let mut sources = Vec::with_capacity(scope.len());
    for source in scope {
        let [
            frozen,
            current,
            frozen_segment,
            current_segment,
            stale,
            tail @ ..,
        ] = source.as_array()?.as_slice()
        else {
            return None;
        };
        let snapshot = match (version, tail) {
            (2 | 4, []) => None,
            (3 | 5, [old, new]) if digest(old)? == digest(new)? => Some(digest(new)?),
            _ => return None,
        };
        let frozen = digest(frozen)?;
        let segment = digest(frozen_segment)?;
        if frozen != digest(current)?
            || segment != digest(current_segment)?
            || !witnesses.insert(frozen)
        {
            return None;
        }
        sources.push((by_segment.get(segment).copied(), stale.as_bool()?, snapshot));
    }
    let mut refs = root.remove("references")?;
    let refs = refs.as_array_mut()?;
    if refs.is_empty() || refs.len() > MAX_REFERENCES {
        return None;
    }
    let mut referenced_proofs = HashSet::new();
    let mut matched = Vec::with_capacity(refs.len());
    for reference in refs {
        let [source, digests]: &mut [Value; 2] =
            reference.as_array_mut()?.as_mut_slice().try_into().ok()?;
        let (slot, stale, snapshot) = *sources.get(usize::try_from(source.as_u64()?).ok()?)?;
        if digests.is_null() {
            matched.push(Value::Null);
        } else if !stale {
            let slot = slot?;
            referenced_proofs.insert(slot);
            if digests.is_object() {
                let hit = passage_match::compact_witness(digests, snapshot?)?;
                matched.push(match hit {
                    Some(witness) => {
                        // A passage can only return an existing heading
                        // witness from its own segment, not invent a row.
                        if !proofs[slot].as_array()?.iter().any(|row| {
                            row.get(0)
                                .and_then(Value::as_str)
                                .is_some_and(|heading| heading == witness)
                        }) {
                            return None;
                        }
                        json!([slot, [witness]])
                    }
                    None => Value::Null,
                });
            } else {
                matched.push(json!([slot, digests.take()]));
            }
        } else {
            return None;
        }
    }
    if referenced_proofs.len() != proofs.len() {
        return None;
    }
    let mut projected = serde_json::Map::new();
    projected.insert("version".into(), Value::from(1));
    projected.insert("segments".into(), Value::Array(proofs));
    projected.insert("references".into(), Value::Array(matched));
    let mut result = project_heading_digests(&Value::Object(projected))?;
    if let Some(sync_status) = sync_status {
        result
            .as_object_mut()?
            .insert("sync_status".into(), sync_status.into());
    }
    Some(result)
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
        let mut groups = Vec::new();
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
            groups = group_hits(hits, &mut emitted_ids)?;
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
