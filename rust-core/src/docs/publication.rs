use crate::docs::error::{DocsErrorCode, DocsWebError, Result};
use crate::docs::journal::{DocumentJournal, new_transaction_id};
use crate::docs::recovery::{LINK_OWNERSHIP_PREFIX, docs_name, drive_creation_name};
use crate::docs::text_delta::{INDEX_RECEIPT_PREFIX, snapshot_sha256, split_document};
use crate::docs::transport::{DocsTransport, MAX_INSPECT_BATCH};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

// The SQLite column retains its legacy name. Policy 4 is an unfiltered snapshot.
pub const DEFAULT_OUTBOUND_POLICY: i64 = 4;
pub const MAX_NOTEBOOK_SOURCES: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookSource {
    pub id: String,
    pub drive_document_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedMapping {
    pub source_id: String,
    pub segment_id: String,
    pub content_hash: String,
    pub sha256: String,
    pub source_revision: i64,
    pub revision: i64,
}

/// Read-only publication eligibility. Historical policy 3 receipts remain
/// readable; this never authorizes a new outbound write under policy 3.
pub fn allowed_sources(
    conn: &Connection,
    include_staged: bool,
) -> Result<HashMap<String, AllowedMapping>> {
    let setting = |key: &str| -> Result<Value> {
        let raw: Option<String> = conn
            .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional()?;
        raw.map(|v| {
            serde_json::from_str(&v).map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain))
        })
        .transpose()
        .map(|v| v.unwrap_or(Value::Null))
    };
    let docs = crate::docs::journal::json_truthy(&setting("docs_web_session")?);
    let plan = if include_staged {
        Value::Null
    } else {
        setting("cold_archive_plan")?
    };
    let staged = if crate::docs::journal::json_truthy(&plan) && plan.get("cleanup").is_none() {
        plan.get("children")
            .filter(|v| v.is_array())
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?
            .to_string()
    } else {
        "[]".to_owned()
    };
    let sql = "WITH complete_docs AS (
        SELECT d.segment_id,d.ready_revision,d.part_count FROM google_docs_publications d
        WHERE ?1 AND d.updating=0 AND d.part_count>0 AND d.part_count=(
            SELECT count(*) FROM google_docs_parts p JOIN source_receipts r USING(source_id)
            JOIN outbound_revisions o ON o.segment_id=r.segment_id AND o.revision=r.revision
                AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
            WHERE p.segment_id=d.segment_id AND p.part<d.part_count
              AND r.segment_id=d.segment_id AND r.revision=d.ready_revision
              AND r.remote_state='ready')
        ), mappings AS (
        SELECT m.segment_id,m.source_id,m.revision FROM source_map m
        WHERE NOT ?1 OR NOT EXISTS (SELECT 1 FROM google_docs_parts p WHERE p.source_id=m.source_id)
          OR EXISTS (SELECT 1 FROM complete_docs d
            WHERE d.segment_id=m.segment_id AND d.ready_revision=m.revision)
        UNION ALL
        SELECT p.segment_id,p.source_id,m.revision FROM google_docs_parts p
        JOIN complete_docs d ON d.segment_id=p.segment_id
        JOIN source_map m ON m.segment_id=p.segment_id AND m.revision=d.ready_revision
        WHERE p.part>0 AND p.part<d.part_count AND p.source_id IS NOT NULL
        )
        SELECT m.source_id,m.segment_id,s.content_hash,m.revision,s.revision,r.sha256
        FROM mappings m JOIN segments s ON s.id=m.segment_id
        JOIN source_receipts r ON r.source_id=m.source_id AND r.segment_id=m.segment_id AND r.revision=m.revision
        JOIN outbound_revisions o ON o.segment_id=m.segment_id AND o.revision=m.revision
          AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
        WHERE s.state!='retired' AND r.masking_policy IN (3,4) AND r.remote_state='ready'
          AND s.id NOT IN (SELECT value FROM json_each(?2))
          AND NOT EXISTS(SELECT 1 FROM sync_jobs h WHERE h.segment_id=s.id AND h.stage='missing')
        ORDER BY m.segment_id";
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(rusqlite::params![docs, staged])?;
    let mut map = HashMap::new();
    while let Some(r) = rows.next()? {
        let mapping = AllowedMapping {
            source_id: r.get(0)?,
            segment_id: r.get(1)?,
            content_hash: r.get(2)?,
            source_revision: r.get(3)?,
            revision: r.get(4)?,
            sha256: r.get(5)?,
        };
        map.insert(mapping.source_id.clone(), mapping);
    }
    Ok(map)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsPartRow {
    pub segment_id: String,
    pub part: i64,
    pub document_id: Option<String>,
    pub source_id: Option<String>,
    pub creating: bool,
    pub linking: bool,
    pub written_hash: Option<String>,
    pub indexed_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedSegment {
    pub reason: String,
    pub document_segment: String,
}

pub trait NotebookClient {
    fn list_sources(&mut self) -> Result<Vec<NotebookSource>>;
    fn add_document(&mut self, document_id: &str, title: &str) -> Result<String>;
    fn refresh_document(&mut self, source_id: &str, receipt: &str, refresh: bool) -> Result<()>;
}

pub struct DocsPublisher<'a, T: DocsTransport + ?Sized, N: NotebookClient + ?Sized> {
    pub conn: &'a mut Connection,
    pub notebook: &'a mut N,
    pub client: &'a mut T,
    pub masking_policy: i64,
    pub write_payload_bytes: usize,
    pub before_mutation: Option<&'a dyn Fn() -> Result<()>>,
    pub progress: Option<&'a dyn Fn(&str, &str)>,
}

impl<'a, T: DocsTransport + ?Sized, N: NotebookClient + ?Sized> DocsPublisher<'a, T, N> {
    pub fn new(conn: &'a mut Connection, notebook: &'a mut N, client: &'a mut T) -> Self {
        Self {
            conn,
            notebook,
            client,
            masking_policy: DEFAULT_OUTBOUND_POLICY,
            write_payload_bytes: 0,
            before_mutation: None,
            progress: None,
        }
    }

    pub fn with_before_mutation(mut self, hook: &'a dyn Fn() -> Result<()>) -> Self {
        self.before_mutation = Some(hook);
        self
    }

    pub fn with_progress(mut self, hook: &'a dyn Fn(&str, &str)) -> Self {
        self.progress = Some(hook);
        self
    }

    fn check_mutation(&self) -> Result<()> {
        self.before_mutation
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?()
    }

    fn emit_progress(&self, phase: &str, segment_id: &str) {
        if let Some(hook) = self.progress {
            hook(phase, segment_id);
        }
    }

    fn part(&self, segment_id: &str, number: i64) -> Result<DocsPartRow> {
        self.conn
            .query_row(
                "SELECT segment_id,part,document_id,source_id,creating,linking,written_hash,indexed_hash
                 FROM google_docs_parts WHERE segment_id=?1 AND part=?2",
                (segment_id, number),
                Self::row_to_part,
            )
            .map_err(DocsWebError::from)
    }

    fn row_to_part(row: &rusqlite::Row<'_>) -> rusqlite::Result<DocsPartRow> {
        Ok(DocsPartRow {
            segment_id: row.get(0)?,
            part: row.get(1)?,
            document_id: row.get(2)?,
            source_id: row.get(3)?,
            creating: row.get::<_, i64>(4)? != 0,
            linking: row.get::<_, i64>(5)? != 0,
            written_hash: row.get(6)?,
            indexed_hash: row.get(7)?,
        })
    }

    fn receipt_state_from(conn: &Connection, document_id: &str) -> Value {
        let key = format!("docs-receipt:{document_id}");
        conn.query_row("SELECT value FROM checkpoints WHERE key=?1", [&key], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
    }

    fn write_receipt_state(conn: &Connection, document_id: &str, state: &Value) -> Result<()> {
        let key = format!("docs-receipt:{document_id}");
        let val = serde_json::to_string(state)
            .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        conn.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?1,?2)",
            (&key, &val),
        )?;
        Ok(())
    }

    fn receipt(&self, document_id: &str, part_hash: &str) -> String {
        let state = Self::receipt_state_from(self.conn, document_id);
        let nonce = state.get("nonce").and_then(Value::as_str);
        let digest = match nonce {
            Some(n) => snapshot_sha256(&format!("{n}:{part_hash}")),
            None => part_hash.to_owned(),
        };
        digest.chars().take(24).collect()
    }

    fn reconciliation_prefix(&self, row: &DocsPartRow) -> String {
        let doc_id = row.document_id.as_deref().unwrap_or_default();
        let wh = row.written_hash.as_deref().unwrap_or_default();
        let r = self.receipt(doc_id, wh);
        format!("{INDEX_RECEIPT_PREFIX}{r}\n")
    }

    fn mark_repair_in_tx(conn: &Connection, row: &DocsPartRow) -> Result<()> {
        let Some(document_id) = row.document_id.as_deref() else {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
        };
        let key = format!("docs-receipt:{document_id}");
        let state: Value = conn
            .query_row("SELECT value FROM checkpoints WHERE key=?1", [&key], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        if !state
            .get("pending")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            Self::write_receipt_state(
                conn,
                document_id,
                &json!({"nonce": new_transaction_id(), "pending": true}),
            )?;
        }
        conn.execute(
            "UPDATE google_docs_parts SET indexed_hash=NULL WHERE document_id=?1",
            [document_id],
        )?;
        conn.execute(
            "UPDATE google_docs_publications SET updating=1 WHERE segment_id=?1",
            [&row.segment_id],
        )?;
        Ok(())
    }

    fn stable_mirror_parts(&self) -> Result<Vec<DocsPartRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.segment_id,p.part,p.document_id,p.source_id,p.creating,p.linking,p.written_hash,p.indexed_hash
             FROM google_docs_parts p
             JOIN google_docs_publications d USING(segment_id)
             WHERE d.updating=0 AND p.part<d.part_count AND p.document_id IS NOT NULL
               AND p.written_hash=p.indexed_hash AND NOT EXISTS(
                   SELECT 1 FROM sync_jobs j WHERE j.segment_id=p.segment_id
                   AND j.stage NOT IN ('done','superseded','missing')
                   AND j.error='docs_web_reconciliation_required'
               ) ORDER BY p.segment_id,p.part",
        )?;
        let rows = stmt.query_map([], Self::row_to_part)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn allowed_sources(&self) -> Result<HashMap<String, AllowedMapping>> {
        allowed_sources(self.conn, false)
    }

    /// Queue repairs to current managed copies even if SQLite content is unchanged.
    pub fn reconcile_mirrors(
        &mut self,
        inventory: &HashMap<String, NotebookSource>,
    ) -> Result<Vec<BlockedSegment>> {
        self.check_mutation()?;
        let allowed = self.allowed_sources()?;
        let rows = self.stable_mirror_parts()?;
        let mut blocked = Vec::new();

        struct Candidate {
            row: DocsPartRow,
            mapping: AllowedMapping,
            document_id: String,
            text: String,
            prefix: String,
        }

        let mut candidates = Vec::new();
        for row in rows {
            let Some(source_id) = row.source_id.as_deref() else {
                continue;
            };
            let Some(document_id) = row.document_id.as_deref() else {
                continue;
            };
            let Some(mapping) = allowed.get(source_id) else {
                continue;
            };
            let remote_doc = inventory
                .get(source_id)
                .and_then(|item| item.drive_document_id.as_deref());
            let eligible = mapping.segment_id == row.segment_id
                && !mapping.content_hash.is_empty()
                && mapping.source_revision == mapping.revision
                && remote_doc == Some(document_id);
            if !eligible {
                continue;
            }
            let prefix = self.reconciliation_prefix(&row);
            let journal = DocumentJournal::new(self.conn, self.client, document_id);
            let recorded = journal.load()?;
            let committed_only = recorded
                .as_object()
                .is_some_and(|o| o.len() == 1 && o.contains_key("text"));
            let written_hash = row.written_hash.as_deref().unwrap_or_default();
            let valid_journal = committed_only
                && recorded
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| {
                        t.strip_prefix(prefix.as_str())
                            .is_some_and(|body| snapshot_sha256(body) == written_hash)
                    });
            if !valid_journal {
                blocked.push(BlockedSegment {
                    reason: "docs_web_uncertain".to_owned(),
                    document_segment: row.segment_id.clone(),
                });
                continue;
            }
            let text = recorded["text"].as_str().unwrap_or_default().to_owned();
            let document_id = document_id.to_owned();
            candidates.push(Candidate {
                row,
                mapping: mapping.clone(),
                document_id,
                text,
                prefix,
            });
        }

        let mut drift: HashMap<(String, i64), Candidate> = HashMap::new();
        for chunk in candidates.chunks(MAX_INSPECT_BATCH) {
            let mut matches: Vec<Option<bool>> = vec![None; chunk.len()];
            if chunk.len() > 1 {
                let hashes: Vec<String> = chunk.iter().map(|c| snapshot_sha256(&c.text)).collect();
                let reqs: Vec<(&str, &str)> = chunk
                    .iter()
                    .zip(hashes.iter())
                    .map(|(c, h)| (c.document_id.as_str(), h.as_str()))
                    .collect();
                if let Ok(proofs) = self.client.inspect_many(&reqs) {
                    if proofs.len() == chunk.len() {
                        matches = proofs.into_iter().map(Some).collect();
                    }
                }
            }
            for (cand, matched) in chunk.iter().zip(matches.into_iter()) {
                if matched == Some(true) {
                    continue;
                }
                let editor_only = matched == Some(false);
                let mut journal = DocumentJournal::new(self.conn, self.client, &cand.document_id);
                match journal.matches_remote(&cand.text, editor_only) {
                    Ok(true) => continue,
                    Ok(false) => {
                        drift.insert(
                            (cand.row.segment_id.clone(), cand.row.part),
                            Candidate {
                                row: cand.row.clone(),
                                mapping: cand.mapping.clone(),
                                document_id: cand.document_id.clone(),
                                text: cand.text.clone(),
                                prefix: cand.prefix.clone(),
                            },
                        );
                    }
                    Err(err) => {
                        blocked.push(BlockedSegment {
                            reason: err.code.code_str().to_owned(),
                            document_segment: cand.row.segment_id.clone(),
                        });
                    }
                }
            }
        }

        if !drift.is_empty() {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_rows: HashMap<(String, i64), DocsPartRow> = {
                let mut stmt = tx.prepare(
                    "SELECT p.segment_id,p.part,p.document_id,p.source_id,p.creating,p.linking,p.written_hash,p.indexed_hash
                     FROM google_docs_parts p
                     JOIN google_docs_publications d USING(segment_id)
                     WHERE d.updating=0 AND p.part<d.part_count AND p.document_id IS NOT NULL
                       AND p.written_hash=p.indexed_hash AND NOT EXISTS(
                           SELECT 1 FROM sync_jobs j WHERE j.segment_id=p.segment_id
                           AND j.stage NOT IN ('done','superseded','missing')
                           AND j.error='docs_web_reconciliation_required'
                       ) ORDER BY p.segment_id,p.part",
                )?;
                let rows = stmt.query_map([], Self::row_to_part)?;
                let mut map = HashMap::new();
                for r in rows {
                    let part = r?;
                    map.insert((part.segment_id.clone(), part.part), part);
                }
                map
            };
            let current_allowed = allowed_sources(&tx, false)?;
            let mut prefixes = HashMap::new();
            let mut journal_texts = HashMap::new();
            for (key, cand) in &drift {
                let doc_id = cand.row.document_id.as_deref().unwrap_or_default();
                let wh = cand.row.written_hash.as_deref().unwrap_or_default();
                let receipt_key = format!("docs-receipt:{doc_id}");
                let receipt_state: Value = tx
                    .query_row(
                        "SELECT value FROM checkpoints WHERE key=?1",
                        [&receipt_key],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!({}));
                let nonce = receipt_state.get("nonce").and_then(Value::as_str);
                let digest = match nonce {
                    Some(n) => snapshot_sha256(&format!("{n}:{wh}")),
                    None => wh.to_owned(),
                };
                let r_prefix: String = digest.chars().take(24).collect();
                prefixes.insert(
                    key.clone(),
                    format!(
                        "{INDEX_RECEIPT_PREFIX}{r_prefix}
"
                    ),
                );

                let j_key = format!("docs-web:{}", cand.document_id);
                let j_val: Value = tx
                    .query_row(
                        "SELECT value FROM checkpoints WHERE key=?1",
                        [&j_key],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .map(|s| {
                        serde_json::from_str(&s)
                            .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain))
                    })
                    .transpose()?
                    .unwrap_or_else(|| json!({"text": ""}));
                journal_texts.insert(key.clone(), j_val);
            }
            let mut revisions: HashMap<String, i64> = HashMap::new();
            for (key, cand) in &drift {
                let source_id = cand.row.source_id.as_deref().unwrap_or_default();
                let current_match = current_rows.get(key) == Some(&cand.row);
                let allowed_match = current_allowed.get(source_id) == Some(&cand.mapping);
                let inv_match = inventory
                    .get(source_id)
                    .and_then(|s| s.drive_document_id.as_deref())
                    == cand.row.document_id.as_deref();
                let prefix_match = prefixes.get(key).map(String::as_str) == Some(&cand.prefix);
                let journal_match = journal_texts.get(key) == Some(&json!({"text": cand.text}));
                if !current_match || !allowed_match || !inv_match || !prefix_match || !journal_match
                {
                    blocked.push(BlockedSegment {
                        reason: "docs_web_uncertain".to_owned(),
                        document_segment: key.0.clone(),
                    });
                    continue;
                }
                Self::mark_repair_in_tx(&tx, &cand.row)?;
                revisions.insert(key.0.clone(), cand.mapping.revision);
            }
            for (seg_id, rev) in revisions {
                tx.execute(
                    "UPDATE segments SET revision=revision+1 WHERE id=?1 AND revision=?2",
                    (&seg_id, rev),
                )?;
            }
            tx.commit()?;
        }

        Ok(blocked)
    }

    fn ensure_document(&mut self, segment_id: &str, number: i64, title: &str) -> Result<String> {
        let row = self.part(segment_id, number)?;
        let document_id = if let Some(doc_id) = row.document_id {
            if !row.creating {
                return Ok(doc_id);
            }
            doc_id
        } else {
            let creation_title = drive_creation_name(self.conn, segment_id, number, !row.creating)?
                .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebCreateUncertain))?;
            let doc_id = if row.creating {
                let result = self
                    .client
                    .call("find", json!({"title": creation_title}))
                    .map_err(|err| {
                        if err.code == DocsErrorCode::DocsWebAuthRequired {
                            err
                        } else {
                            DocsWebError::new(DocsErrorCode::DocsWebCreateUncertain)
                        }
                    })?;
                let ids = result
                    .get("ids")
                    .and_then(Value::as_array)
                    .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebCreateUncertain))?;
                if ids.len() != 1 {
                    return Err(DocsWebError::new(DocsErrorCode::DocsWebCreateUncertain));
                }
                ids[0]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebCreateUncertain))?
                    .to_owned()
            } else {
                {
                    self.check_mutation()?;
                    let tx = self
                        .conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)?;
                    tx.execute(
                        "UPDATE google_docs_parts SET creating=1 WHERE segment_id=?1 AND part=?2",
                        (segment_id, number),
                    )?;
                    tx.commit()?;
                }
                self.check_mutation()?;
                match self.client.create(&creation_title) {
                    Ok(id) => id,
                    Err(err) => {
                        if err.definitely_not_sent {
                            let tx = self.conn.transaction()?;
                            tx.execute(
                                "UPDATE google_docs_parts SET creating=0 WHERE segment_id=?1 AND part=?2",
                                (segment_id, number),
                            )?;
                            tx.commit()?;
                        }
                        return Err(err);
                    }
                }
            };
            let tx = self.conn.transaction()?;
            tx.execute(
                "UPDATE google_docs_parts SET document_id=?1 WHERE segment_id=?2 AND part=?3",
                (&doc_id, segment_id, number),
            )?;
            tx.commit()?;
            doc_id
        };

        self.check_mutation()?;
        self.client.confirm_title(&document_id, title)?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE google_docs_parts SET creating=0 WHERE segment_id=?1 AND part=?2",
            (segment_id, number),
        )?;
        tx.commit()?;
        Ok(document_id)
    }

    fn ensure_source(
        &mut self,
        row: &DocsPartRow,
        document_id: &str,
        title: &str,
        inventory: &mut Vec<NotebookSource>,
    ) -> Result<(String, bool)> {
        if let Some(source_id) = row.source_id.as_deref() {
            let registered = inventory.iter().find(|item| item.id == source_id);
            let Some(reg) = registered else {
                return Err(DocsWebError::new(DocsErrorCode::RemoteMissing));
            };
            if reg.drive_document_id.as_deref() != Some(document_id) {
                return Err(DocsWebError::new(DocsErrorCode::RemoteMissing));
            }
            return Ok((source_id.to_owned(), false));
        }

        let matches: Vec<&NotebookSource> = inventory
            .iter()
            .filter(|item| item.drive_document_id.as_deref() == Some(document_id))
            .collect();
        if matches.len() > 1 {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebLinkUncertain));
        }

        let request_key = format!("docs-link-result:{}:{}", row.segment_id, row.part);
        let source_id = if let Some(m) = matches.first() {
            m.id.clone()
        } else {
            if row.linking {
                return Err(DocsWebError::new(DocsErrorCode::DocsWebLinkUncertain));
            }
            {
                self.check_mutation()?;
                let tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute(
                    "UPDATE google_docs_parts SET linking=1 WHERE segment_id=?1 AND part=?2",
                    (&row.segment_id, row.part),
                )?;
                tx.commit()?;
            }
            self.check_mutation()?;
            let added_id = match self.notebook.add_document(document_id, title) {
                Ok(id) => {
                    if !id.is_empty() && !inventory.iter().any(|item| item.id == id) {
                        let tx = self.conn.transaction()?;
                        tx.execute(
                            "INSERT OR REPLACE INTO checkpoints(key,value) VALUES(?1,?2)",
                            (&request_key, json!([document_id, id]).to_string()),
                        )?;
                        tx.commit()?;
                    }
                    let refreshed = self.notebook.list_sources()?;
                    let linked: Vec<NotebookSource> = refreshed
                        .into_iter()
                        .filter(|item| item.drive_document_id.as_deref() == Some(document_id))
                        .collect();
                    if linked.len() != 1 || linked[0].id != id {
                        return Err(DocsWebError::new(DocsErrorCode::DocsWebLinkUncertain));
                    }
                    if !inventory.iter().any(|item| item.id == id) {
                        inventory.push(linked[0].clone());
                    }
                    id
                }
                Err(err) => {
                    if err.definitely_not_sent {
                        let tx = self.conn.transaction()?;
                        tx.execute(
                            "UPDATE google_docs_parts SET linking=0 WHERE segment_id=?1 AND part=?2",
                            (&row.segment_id, row.part),
                        )?;
                        tx.commit()?;
                        return Err(err);
                    }
                    let refreshed = self.notebook.list_sources()?;
                    let linked: Vec<NotebookSource> = refreshed
                        .into_iter()
                        .filter(|item| item.drive_document_id.as_deref() == Some(document_id))
                        .collect();
                    if linked.len() != 1 {
                        return Err(err);
                    }
                    let found = linked[0].clone();
                    if !inventory.iter().any(|item| item.id == found.id) {
                        inventory.push(found.clone());
                    }
                    found.id
                }
            };
            added_id
        };

        let tx = self.conn.transaction()?;
        let stored_req: Option<String> = tx
            .query_row(
                "SELECT value FROM checkpoints WHERE key=?1",
                [&request_key],
                |r| r.get(0),
            )
            .optional()?;
        let created = stored_req
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .is_some_and(|v| v == json!([document_id, source_id]));

        tx.execute(
            "UPDATE google_docs_parts SET source_id=?1,linking=0 WHERE segment_id=?2 AND part=?3",
            (&source_id, &row.segment_id, row.part),
        )?;
        let ownership_key = format!("{LINK_OWNERSHIP_PREFIX}{source_id}");
        tx.execute(
            "INSERT OR IGNORE INTO checkpoints(key,value) VALUES(?1,?2)",
            (
                &ownership_key,
                if created { "created" } else { "discovered" },
            ),
        )?;
        if created {
            tx.execute(
                "INSERT OR IGNORE INTO registered_sources VALUES(?1)",
                [&source_id],
            )?;
        }
        tx.execute("DELETE FROM checkpoints WHERE key=?1", [&request_key])?;
        tx.commit()?;

        Ok((source_id, true))
    }

    fn verify_part(
        &mut self,
        segment_id: &str,
        number: i64,
        document_id: &str,
        model: &str,
    ) -> Result<u64> {
        let mut journal = DocumentJournal::new(self.conn, self.client, document_id);
        match journal.verify_remote(model) {
            Ok(rev) => Ok(rev),
            Err(err) => {
                if matches!(
                    err.code,
                    DocsErrorCode::DocsWebConflict | DocsErrorCode::DocsWebUncertain
                ) {
                    let tx = self.conn.transaction()?;
                    tx.execute(
                        "UPDATE google_docs_parts SET written_hash=NULL,indexed_hash=NULL
                         WHERE segment_id=?1 AND part=?2",
                        (segment_id, number),
                    )?;
                    tx.commit()?;
                }
                Err(err)
            }
        }
    }

    pub fn recheck_index(&mut self, part: &DocsPartRow) -> Result<()> {
        self.check_mutation()?;
        let Some(indexed_hash) = part.indexed_hash.as_deref() else {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
        };
        let Some(doc_id) = part.document_id.as_deref() else {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
        };
        let Some(source_id) = part.source_id.as_deref() else {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
        };
        let receipt = self.receipt(doc_id, indexed_hash);
        self.notebook.refresh_document(source_id, &receipt, true)
    }

    pub fn publish(
        &mut self,
        segment_id: &str,
        text: &str,
        replaceable: &[String],
    ) -> Result<Vec<String>> {
        self.write_payload_bytes = 0;
        let parts = split_document(text);
        self.check_mutation()?;
        let mut inventory = self.notebook.list_sources()?;
        let mut ids = HashSet::new();
        if inventory
            .iter()
            .any(|source| source.id.is_empty() || !ids.insert(&source.id))
        {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
        }

        let mut existing = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT segment_id,part,document_id,source_id,creating,linking,written_hash,indexed_hash
                 FROM google_docs_parts WHERE segment_id=?1 ORDER BY part",
            )?;
            let rows = stmt.query_map([segment_id], Self::row_to_part)?;
            for r in rows {
                existing.push(r?);
            }
        }

        if parts.len() > 1 || existing.len() > 1 {
            for row in &existing {
                if let Some(doc_id) = row.document_id.as_deref() {
                    let mut journal = DocumentJournal::new(self.conn, self.client, doc_id);
                    journal.preflight_pending()?;
                }
            }
        }

        let registered: HashMap<String, NotebookSource> = inventory
            .iter()
            .map(|item| (item.id.clone(), item.clone()))
            .collect();
        let mut covered = HashSet::new();
        for row in existing.iter().filter(|r| (r.part as usize) < parts.len()) {
            let doc_id = row.document_id.as_deref();
            if let Some(source_id) = row.source_id.as_deref() {
                let Some(item) = registered.get(source_id) else {
                    return Err(DocsWebError::new(DocsErrorCode::RemoteMissing));
                };
                if doc_id.is_none() || item.drive_document_id.as_deref() != doc_id {
                    return Err(DocsWebError::new(DocsErrorCode::RemoteMissing));
                }
                covered.insert(source_id.to_owned());
            } else if let Some(d_id) = doc_id {
                let matches: Vec<&str> = inventory
                    .iter()
                    .filter(|item| item.drive_document_id.as_deref() == Some(d_id))
                    .map(|item| item.id.as_str())
                    .collect();
                if matches.len() > 1 {
                    return Err(DocsWebError::new(DocsErrorCode::DocsWebLinkUncertain));
                }
                if let Some(&m) = matches.first() {
                    covered.insert(m.to_owned());
                }
            }
        }

        let new_slots = parts.len().saturating_sub(covered.len());
        let total = inventory.len() + new_slots;
        if total > MAX_NOTEBOOK_SOURCES {
            return Err(DocsWebError::new(DocsErrorCode::SourceQuota));
        }
        if new_slots > 0 && total == MAX_NOTEBOOK_SOURCES {
            let has_replaceable = replaceable
                .iter()
                .any(|id| registered.contains_key(id) && !covered.contains(id));
            if !has_replaceable {
                return Err(DocsWebError::new(DocsErrorCode::SpareSlotNeeded));
            }
        }

        {
            let tx = self.conn.transaction()?;
            tx.execute(
                "INSERT INTO google_docs_publications(segment_id,updating) VALUES(?1,1)
                 ON CONFLICT(segment_id) DO UPDATE SET updating=1",
                [segment_id],
            )?;
            for number in 0..parts.len() {
                tx.execute(
                    "INSERT OR IGNORE INTO google_docs_parts(segment_id,part) VALUES(?1,?2)",
                    (segment_id, number as i64),
                )?;
            }
            tx.commit()?;
        }

        let mut sources = Vec::with_capacity(parts.len());
        let mut verified_parts: Vec<(i64, String, String)> = Vec::with_capacity(parts.len());

        for (idx, part) in parts.iter().enumerate() {
            let number = idx as i64;
            let title = docs_name(segment_id, number);
            let document_id = self.ensure_document(segment_id, number, &title)?;
            let wanted_hash = snapshot_sha256(part);
            let row = self.part(segment_id, number)?;
            let owned = row
                .source_id
                .as_deref()
                .and_then(|sid| {
                    let doc_match = registered
                        .get(sid)
                        .and_then(|item| item.drive_document_id.as_deref())
                        == Some(document_id.as_str());
                    if !doc_match {
                        return None;
                    }
                    self.conn
                        .query_row(
                            "SELECT 1 FROM source_receipts WHERE source_id=?1 AND segment_id=?2 AND masking_policy=?3",
                            (sid, segment_id, self.masking_policy),
                            |r| r.get::<_, i64>(0),
                        )
                        .optional()
                        .ok()
                        .flatten()
                })
                .is_some();

            self.emit_progress("upload", segment_id);
            let mut receipt = self.receipt(&document_id, &wanted_hash);
            let mut model = format!("{INDEX_RECEIPT_PREFIX}{receipt}\n{part}");

            {
                let mut journal = DocumentJournal::new(self.conn, self.client, &document_id);
                if let Some(hook) = self.before_mutation {
                    journal = journal.with_before_mutation(hook);
                }
                let res = if owned {
                    let sync_res = journal.sync_mirror(&model, None);
                    self.write_payload_bytes += journal.write_payload_bytes;
                    sync_res
                } else {
                    let sync_res = journal.sync(&model);
                    self.write_payload_bytes += journal.write_payload_bytes;
                    sync_res
                };
                res?;
            }

            if owned {
                receipt = self.receipt(&document_id, &wanted_hash);
                model = format!("{INDEX_RECEIPT_PREFIX}{receipt}\n{part}");
            }

            let _revision = self.verify_part(segment_id, number, &document_id, &model)?;
            {
                let tx = self.conn.transaction()?;
                tx.execute(
                    "UPDATE google_docs_parts SET written_hash=?1 WHERE segment_id=?2 AND part=?3",
                    (&wanted_hash, segment_id, number),
                )?;
                tx.commit()?;
            }

            let row = self.part(segment_id, number)?;
            let (source_id, newly_linked) =
                self.ensure_source(&row, &document_id, &title, &mut inventory)?;
            if newly_linked || row.indexed_hash.as_deref() != Some(wanted_hash.as_str()) {
                self.emit_progress("readiness", segment_id);
                self.check_mutation()?;
                self.notebook
                    .refresh_document(&source_id, &receipt, !newly_linked)?;
                let tx = self.conn.transaction()?;
                tx.execute(
                    "UPDATE google_docs_parts SET indexed_hash=?1 WHERE source_id=?2",
                    (&wanted_hash, &source_id),
                )?;
                let mut state = Self::receipt_state_from(&tx, &document_id);
                if state
                    .get("pending")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    if let Some(obj) = state.as_object_mut() {
                        obj.insert("pending".to_owned(), Value::Bool(false));
                    }
                    Self::write_receipt_state(&tx, &document_id, &state)?;
                }
                tx.commit()?;
            }

            sources.push(source_id);
            verified_parts.push((number, model, document_id));
        }

        // Multipart consistency re-verification after indexing.
        for (number, model, document_id) in verified_parts {
            self.verify_part(segment_id, number, &document_id, &model)?;
        }

        Ok(sources)
    }
}
