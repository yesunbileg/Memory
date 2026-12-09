pub mod background;
pub mod error;
pub mod journal;
pub mod protocol;
pub mod publication;
pub mod recovery;
pub mod text_delta;
pub mod transport;

#[cfg(test)]
mod tests {
    use super::error::{DocsErrorCode, DocsWebError, ReconciliationObservation, Result};
    use super::journal::DocumentJournal;
    use super::protocol::{ReceiptVerdict, confirmed_revision, editor_commands, submitted_receipt};
    use super::publication::{DocsPublisher, NotebookClient, NotebookSource};
    use super::recovery::{docs_recovery, docs_status, enable_web_docs};
    use super::text_delta::{docs_text, snapshot_sha256, split_document, text_edits};
    use super::transport::{DocsTransport, OperationOutput};
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use std::collections::HashMap;

    struct MockTransport {
        docs: HashMap<String, String>,
        revisions: HashMap<String, u64>,
        writes: usize,
        lose_next_reply: bool,
        not_sent_next: bool,
        next_doc_seq: usize,
    }

    impl MockTransport {
        fn new() -> Self {
            Self {
                docs: HashMap::new(),
                revisions: HashMap::new(),
                writes: 0,
                lose_next_reply: false,
                not_sent_next: false,
                next_doc_seq: 0,
            }
        }
    }

    fn apply_commands(text: &str, commands: &Value) -> String {
        let mut units: Vec<u16> = text.encode_utf16().collect();
        if let Some(arr) = commands.as_array() {
            for multi in arr {
                if let Some(mts) = multi.get("mts").and_then(Value::as_array) {
                    for op in mts {
                        match op.get("ty").and_then(Value::as_str) {
                            Some("ds") => {
                                let si = op["si"].as_u64().unwrap() as usize - 1;
                                let ei = op["ei"].as_u64().unwrap() as usize;
                                units.drain(si..ei);
                            }
                            Some("is") => {
                                let ibi = op["ibi"].as_u64().unwrap() as usize - 1;
                                let s: Vec<u16> =
                                    op["s"].as_str().unwrap().encode_utf16().collect();
                                units.splice(ibi..ibi, s);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        String::from_utf16(&units).unwrap()
    }

    impl DocsTransport for MockTransport {
        fn operation(&mut self, action: &str, payload: Value) -> Result<OperationOutput> {
            match action {
                "create" => {
                    self.next_doc_seq += 1;
                    let id = format!("doc_{:0>20}", self.next_doc_seq);
                    self.docs.insert(id.clone(), String::new());
                    self.revisions.insert(id.clone(), 0);
                    Ok(OperationOutput {
                        result: json!({"id": id}),
                        content: None,
                    })
                }
                "title" => Ok(OperationOutput {
                    result: json!({"status": "named"}),
                    content: None,
                }),
                "prepare" => {
                    let id = payload["id"].as_str().unwrap();
                    let known = payload["known"].as_str().unwrap();
                    let text = self.docs.get(id).map(String::as_str).unwrap_or("");
                    let status = if snapshot_sha256(text) == known {
                        "ready"
                    } else {
                        "conflict"
                    };
                    Ok(OperationOutput {
                        result: json!({"status": status}),
                        content: None,
                    })
                }
                "check" => {
                    let id = payload["id"].as_str().unwrap();
                    let text = self.docs.get(id).map(String::as_str).unwrap_or("");
                    let rev = *self.revisions.get(id).unwrap_or(&0);
                    Ok(OperationOutput {
                        result: json!({"hash": snapshot_sha256(text), "revision": rev}),
                        content: None,
                    })
                }
                "inspect" | "inspect_editor" => {
                    let id = payload["id"].as_str().unwrap();
                    let known = payload["known"].as_str().unwrap();
                    let text = self.docs.get(id).map(String::as_str).unwrap_or("");
                    let digest = snapshot_sha256(text);
                    let status = if digest == known { "ready" } else { "changed" };
                    Ok(OperationOutput {
                        result: json!({"status": status, "hash": digest}),
                        content: None,
                    })
                }
                "read_repair_base" => {
                    let id = payload["id"].as_str().unwrap();
                    let text = self.docs.get(id).cloned().unwrap_or_default();
                    let rev = *self.revisions.get(id).unwrap_or(&0);
                    Ok(OperationOutput {
                        result: json!({"hash": snapshot_sha256(&text), "revision": rev}),
                        content: Some(text),
                    })
                }
                "close" => Ok(OperationOutput {
                    result: json!({}),
                    content: None,
                }),
                "write" => {
                    if self.not_sent_next {
                        self.not_sent_next = false;
                        return Err(DocsWebError::new(DocsErrorCode::DocsWebNotSent).not_sent());
                    }
                    let id = payload["id"].as_str().unwrap().to_owned();
                    let before = payload["before"].as_str().unwrap();
                    let after = payload["after"].as_str().unwrap();
                    let current = self.docs.get(&id).cloned().unwrap_or_default();
                    if snapshot_sha256(&current) != before {
                        return Ok(OperationOutput {
                            result: json!({"status": "conflict"}),
                            content: None,
                        });
                    }
                    let updated = apply_commands(&current, &payload["commands"]);
                    assert_eq!(snapshot_sha256(&updated), after);
                    let prev_rev = *self.revisions.get(&id).unwrap_or(&0);
                    self.docs.insert(id.clone(), updated);
                    self.revisions.insert(id, prev_rev + 1);
                    self.writes += 1;
                    if self.lose_next_reply {
                        self.lose_next_reply = false;
                        return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
                    }
                    Ok(OperationOutput {
                        result: json!({
                            "status": "submitted",
                            "previous": prev_rev,
                            "bytes": 64,
                            "ack": {
                                "http": 200,
                                "metadata": {
                                    "needsTransformOnClient": false,
                                    "serverRevision": prev_rev
                                },
                                "revisionRanges": [[prev_rev + 1, prev_rev + 1]]
                            }
                        }),
                        content: None,
                    })
                }
                _ => Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain)),
            }
        }
    }

    struct MockNotebook {
        sources: Vec<NotebookSource>,
        seq: usize,
    }

    impl MockNotebook {
        fn new() -> Self {
            Self {
                sources: Vec::new(),
                seq: 0,
            }
        }
    }

    impl NotebookClient for MockNotebook {
        fn list_sources(&mut self) -> Result<Vec<NotebookSource>> {
            Ok(self.sources.clone())
        }

        fn add_document(&mut self, document_id: &str, _title: &str) -> Result<String> {
            self.seq += 1;
            let id = format!("src_{}", self.seq);
            self.sources.push(NotebookSource {
                id: id.clone(),
                drive_document_id: Some(document_id.to_owned()),
            });
            Ok(id)
        }

        fn refresh_document(
            &mut self,
            _source_id: &str,
            _receipt: &str,
            _refresh: bool,
        ) -> Result<()> {
            Ok(())
        }
    }

    fn setup_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE checkpoints(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE segments(id TEXT PRIMARY KEY, state TEXT NOT NULL, revision INTEGER NOT NULL);
             CREATE TABLE sync_jobs(id INTEGER PRIMARY KEY, segment_id TEXT, revision INTEGER,
                 title TEXT, stage TEXT, prior_source_ids TEXT, new_source_id TEXT,
                 failure_phase TEXT, error TEXT);
             CREATE TABLE source_map(segment_id TEXT, source_id TEXT, revision INTEGER);
             CREATE TABLE source_receipts(source_id TEXT, segment_id TEXT, revision INTEGER,
                 remote_state TEXT, masking_policy INTEGER, sha256 TEXT);
             CREATE TABLE outbound_revisions(segment_id TEXT, revision INTEGER,
                 masking_policy INTEGER, sha256 TEXT);
             CREATE TABLE registered_sources(source_id TEXT PRIMARY KEY);
             INSERT INTO settings VALUES('notebook_id', '\"nb-1\"');
             INSERT INTO settings VALUES('archive_instance_id', '\"inst-1234567890\"');
             INSERT INTO segments VALUES('SEG-001', 'open', 1);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn receipt_and_commands_parity() {
        let edits = text_edits("hello\nworld", "hello\nrust");
        let cmds = editor_commands(&edits).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            confirmed_revision(
                &json!({"metadata": {"needsTransformOnClient": false, "serverRevision": 4}, "revisionRanges": [[5, 5]]}),
                4
            ),
            Some(5)
        );
        assert_eq!(
            submitted_receipt(&json!({
                "previous": 4,
                "bytes": 10,
                "ack": {
                    "http": 200,
                    "metadata": {"needsTransformOnClient": false, "serverRevision": 4},
                    "revisionRanges": [[5, 5]]
                }
            })),
            ReceiptVerdict::Confirmed
        );
        assert_eq!(
            submitted_receipt(&json!({
                "previous": 4,
                "bytes": 10,
                "ack": {
                    "http": 200,
                    "metadata": {"needsTransformOnClient": true, "serverRevision": 4},
                    "revisionRanges": [[6, 6]]
                }
            })),
            ReceiptVerdict::Conflict
        );
    }

    #[test]
    fn mirror_recovery_never_replays_lost_ack() {
        let mut conn = setup_db();
        enable_web_docs(&mut conn, "background").unwrap();
        let admit_fixture = || Ok(());
        let mut transport = MockTransport::new();
        let doc_id = "doc_00000000000000000001".to_owned();
        let trusted = "authoritative text\n".to_owned();
        transport
            .docs
            .insert(doc_id.clone(), "manual edit".to_owned());
        transport.revisions.insert(doc_id.clone(), 0);
        transport.lose_next_reply = true;

        {
            let mut journal = DocumentJournal::new(&mut conn, &mut transport, &doc_id)
                .with_before_mutation(&admit_fixture);
            journal.save(&json!({"text": trusted})).unwrap();
            let err = journal.sync_mirror(&trusted, None).unwrap_err();
            assert_eq!(err.code, DocsErrorCode::DocsWebUncertain);
            assert_eq!(transport.writes, 1);
            assert_eq!(transport.docs[&doc_id], trusted);
        }

        // Second run observes retained write without replaying.
        {
            let mut journal = DocumentJournal::new(&mut conn, &mut transport, &doc_id)
                .with_before_mutation(&admit_fixture);
            let bytes = journal.sync_mirror(&trusted, None).unwrap();
            assert_eq!(bytes, 0);
            assert!(journal.repaired);
            assert_eq!(journal.load().unwrap(), json!({"text": trusted}));
            assert_eq!(transport.writes, 1);
        }
    }

    #[test]
    fn publisher_and_recovery_projection() {
        let mut conn = setup_db();
        enable_web_docs(&mut conn, "background").unwrap();
        let admit_fixture = || Ok(());
        let mut transport = MockTransport::new();
        let mut notebook = MockNotebook::new();

        {
            let mut pub_engine = DocsPublisher::new(&mut conn, &mut notebook, &mut transport)
                .with_before_mutation(&admit_fixture);
            let sources = pub_engine
                .publish("SEG-001", &docs_text("line1\r\nline2"), &[])
                .unwrap();
            assert_eq!(sources.len(), 1);
        }

        let status = docs_status(&conn).unwrap();
        assert_eq!(status.documents, 1);
        assert_eq!(status.written_parts, 1);
        assert_eq!(status.indexed_parts, 1);

        // Simulate unconfirmed write in journal and verify read-only recovery projection.
        let doc_id = transport.docs.keys().next().unwrap().clone();
        conn.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?1, ?2)",
            (
                format!("docs-web:{doc_id}"),
                json!({"text": "a", "pending": {"id": "tx1", "text": "b"}}).to_string(),
            ),
        )
        .unwrap();
        let report = docs_recovery(&conn, None).unwrap();
        assert_eq!(report.docs_recovery.len(), 1);
        assert_eq!(report.docs_recovery[0].state, "write_unconfirmed");

        let mut journal = DocumentJournal::new(&mut conn, &mut transport, &doc_id)
            .with_before_mutation(&admit_fixture);
        let err = journal.preflight_pending().unwrap_err();
        assert_eq!(
            err.code,
            DocsErrorCode::ReconciliationRequired(ReconciliationObservation::OtherRevision)
        );
        assert_eq!(split_document("abc").len(), 1);
    }

    #[test]
    fn missing_mutation_admission_leaves_sqlite_and_provider_untouched() {
        let mut conn = setup_db();
        enable_web_docs(&mut conn, "background").unwrap();
        let mut transport = MockTransport::new();
        let mut notebook = MockNotebook::new();
        let doc_id = "doc_00000000000000000001";
        {
            let mut journal = DocumentJournal::new(&mut conn, &mut transport, doc_id);
            assert_eq!(
                journal.save(&json!({"text":"synthetic"})).unwrap_err().code,
                DocsErrorCode::DocsWebUncertain
            );
        }
        {
            let mut publisher = DocsPublisher::new(&mut conn, &mut notebook, &mut transport);
            assert_eq!(
                publisher
                    .publish("SEG-001", "synthetic", &[])
                    .unwrap_err()
                    .code,
                DocsErrorCode::DocsWebUncertain
            );
        }
        assert_eq!(transport.writes, 0);
        assert!(transport.docs.is_empty() && notebook.sources.is_empty());
        let count: i64 = conn
            .query_row("SELECT count(*) FROM checkpoints", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn raw_publication_preserves_credential_shaped_text() {
        let mut conn = setup_db();
        enable_web_docs(&mut conn, "background").unwrap();
        let admit_fixture = || Ok(());
        let mut transport = MockTransport::new();
        let mut notebook = MockNotebook::new();
        let text = "database_password:\n  default: \"synthetic-example-only\"\n";

        {
            let mut publisher = DocsPublisher::new(&mut conn, &mut notebook, &mut transport)
                .with_before_mutation(&admit_fixture);
            assert_eq!(publisher.publish("SEG-001", text, &[]).unwrap().len(), 1);
        }
        let (header, body) = transport
            .docs
            .values()
            .next()
            .unwrap()
            .split_once('\n')
            .unwrap();
        assert!(header.starts_with("Memory publication receipt "));
        assert_eq!(body, text);
        assert_eq!(transport.writes, 1);
    }
}
