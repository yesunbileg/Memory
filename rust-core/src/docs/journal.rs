use crate::docs::error::{DocsErrorCode, DocsWebError, ReconciliationObservation, Result};
use crate::docs::protocol::{editor_commands, is_sha256_hex};
use crate::docs::text_delta::{
    docs_text, next_target, snapshot_sha256, text_edits,
};
use crate::docs::transport::DocsTransport;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::File;
use std::io::Read;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingWrite {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairPending {
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightRoute {
    Pending,
    RepairPending,
    Hold,
    Noop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairRoute {
    Legacy,
    Fresh,
    Retained,
}

pub fn new_transaction_id() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = File::open("/dev/urandom") {
        let _ = f.read_exact(&mut bytes);
    } else {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes.copy_from_slice(&now.to_le_bytes());
    }
    // Format as UUIDv4-compatible 32-char lowercase hex.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn preflight_route(record: &Value) -> Result<PreflightRoute> {
    let Some(obj) = record.as_object() else {
        return Err(DocsWebError::reconciliation(
            ReconciliationObservation::ReadUnavailable,
        ));
    };
    if obj.contains_key("pending") {
        return Ok(PreflightRoute::Pending);
    }
    let repair_pending = obj.get("repair_pending");
    if repair_pending.is_some_and(json_truthy) {
        return Ok(PreflightRoute::RepairPending);
    }
    if obj.contains_key("repair") && !obj.contains_key("repair_pending") {
        return Ok(PreflightRoute::Hold);
    }
    Ok(PreflightRoute::Noop)
}

pub fn repair_route(record: &Value) -> Result<RepairRoute> {
    let Some(obj) = record.as_object() else {
        return Err(DocsWebError::reconciliation(
            ReconciliationObservation::ReadUnavailable,
        ));
    };
    if !obj.contains_key("repair") || obj.contains_key("pending") {
        return Err(DocsWebError::reconciliation(
            ReconciliationObservation::ReadUnavailable,
        ));
    }
    match obj.get("repair_pending") {
        None => Ok(RepairRoute::Legacy),
        Some(Value::Null) => Ok(RepairRoute::Fresh),
        Some(Value::Object(map)) => {
            let before_ok = map
                .get("before")
                .and_then(Value::as_str)
                .is_some_and(is_sha256_hex);
            let after_ok = map
                .get("after")
                .and_then(Value::as_str)
                .is_some_and(is_sha256_hex);
            if before_ok && after_ok {
                Ok(RepairRoute::Retained)
            } else {
                Err(DocsWebError::reconciliation(
                    ReconciliationObservation::ReadUnavailable,
                ))
            }
        }
        Some(_) => Err(DocsWebError::reconciliation(
            ReconciliationObservation::ReadUnavailable,
        )),
    }
}

pub struct DocumentJournal<'a, T: DocsTransport + ?Sized> {
    pub conn: &'a mut Connection,
    pub provider: &'a mut T,
    pub document_id: String,
    pub key: String,
    pub write_payload_bytes: usize,
    pub repaired: bool,
    pub before_mutation: Option<&'a dyn Fn() -> Result<()>>,
}

impl<'a, T: DocsTransport + ?Sized> DocumentJournal<'a, T> {
    pub fn new(
        conn: &'a mut Connection,
        provider: &'a mut T,
        document_id: impl Into<String>,
    ) -> Self {
        let document_id = document_id.into();
        let key = format!("docs-web:{document_id}");
        Self {
            conn,
            provider,
            document_id,
            key,
            write_payload_bytes: 0,
            repaired: false,
            before_mutation: None,
        }
    }

    pub fn with_before_mutation(mut self, hook: &'a dyn Fn() -> Result<()>) -> Self {
        self.before_mutation = Some(hook);
        self
    }

    fn check_mutation(&self) -> Result<()> {
        self.before_mutation
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?()
    }

    pub fn load(&self) -> Result<Value> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM checkpoints WHERE key=?1",
                [&self.key],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => serde_json::from_str(&s)
                .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain)),
            None => Ok(json!({"text": ""})),
        }
    }

    pub fn save(&mut self, record: &Value) -> Result<()> {
        self.check_mutation()?;
        let serialized = serde_json::to_string(record)
            .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?1,?2)",
            (&self.key, &serialized),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn record_text(record: &Value) -> Result<&str> {
        record
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))
    }

    fn send_pending(&mut self, record: &Value) -> Result<()> {
        let before = Self::record_text(record)?;
        let pending = record
            .get("pending")
            .and_then(Value::as_object)
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        let pending_id = pending
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        let after = pending
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        let edits = text_edits(before, after);
        let commands = editor_commands(&edits)?;
        self.check_mutation()?;
        match self.provider.write(
            &self.document_id,
            pending_id,
            &snapshot_sha256(before),
            &snapshot_sha256(after),
            &commands,
            false,
        ) {
            Ok(sent) => {
                self.write_payload_bytes += sent;
                self.save(&json!({"text": after}))?;
                Ok(())
            }
            Err(err) => {
                if err.is_not_sent() {
                    self.save(&json!({"text": before}))?;
                }
                Err(err)
            }
        }
    }

    /// Independently attest the committed model before linking or indexing it.
    pub fn verify_remote(&mut self, text: &str) -> Result<u64> {
        let text = docs_text(text);
        let record = self.load()?;
        if record != json!({"text": text}) {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
        }
        let remote = self
            .provider
            .call("check", json!({"id": self.document_id}))?;
        let hash = remote.get("hash").and_then(Value::as_str);
        if hash != Some(snapshot_sha256(&text).as_str()) {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebConflict));
        }
        let rev = remote
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        Ok(rev)
    }

    fn prove_pending_hash(&mut self, before: &str, after: &str) -> Result<(String, u64)> {
        let remote = self
            .provider
            .call("check", json!({"id": self.document_id}))
            .map_err(|_| {
                DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
            })?;
        let digest = remote
            .get("hash")
            .and_then(Value::as_str)
            .filter(|s| is_sha256_hex(s))
            .ok_or_else(|| {
                DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
            })?
            .to_owned();
        let revision = remote
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
            })?;
        if digest != after {
            let obs = if digest == before {
                ReconciliationObservation::PriorRevision
            } else {
                ReconciliationObservation::OtherRevision
            };
            return Err(DocsWebError::reconciliation(obs));
        }
        Ok((digest, revision))
    }

    /// Observe a held part before any other part of a batch can be changed.
    pub fn preflight_pending(&mut self) -> Result<()> {
        let record = self.load()?;
        match preflight_route(&record)? {
            PreflightRoute::Pending => {
                let before = Self::record_text(&record)?;
                let after = record
                    .get("pending")
                    .and_then(|p| p.get("text"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
                    })?;
                self.prove_pending_hash(&snapshot_sha256(before), &snapshot_sha256(after))?;
            }
            PreflightRoute::RepairPending => {
                let pending = record
                    .get("repair_pending")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
                    })?;
                let before = pending
                    .get("before")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
                    })?;
                let after = pending
                    .get("after")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
                    })?;
                self.prove_pending_hash(before, after)?;
            }
            PreflightRoute::Hold => {
                return Err(DocsWebError::reconciliation(
                    ReconciliationObservation::ReadUnavailable,
                ));
            }
            PreflightRoute::Noop => {}
        }
        Ok(())
    }

    /// A fresh editor read can confirm a save; it cannot authorize a replay.
    fn observe_pending_write(&mut self, record: &Value) -> Result<()> {
        let before = Self::record_text(record)?;
        let after = record
            .get("pending")
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
            })?;
        let (_remote_sha, _remote_rev) =
            self.prove_pending_hash(&snapshot_sha256(before), &snapshot_sha256(after))?;
        self.provider
            .call("close", json!({"id": self.document_id}))
            .map_err(|_| {
                DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
            })?;
        self.check_mutation()?;
        if self.load()? != *record {
            return Err(DocsWebError::reconciliation(
                ReconciliationObservation::JournalChanged,
            ));
        }
        self.save(&json!({"text": after}))?;
        Ok(())
    }

    pub fn sync(&mut self, text: &str) -> Result<usize> {
        self.write_payload_bytes = 0;
        self.repaired = false;
        let text = docs_text(text);
        let mut record = self.load()?;
        if record.get("repair").is_some() {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
        }
        if record.get("pending").is_some() {
            self.observe_pending_write(&record)?;
            record = self.load()?;
        }
        while Self::record_text(&record)? != text {
            let current_text = Self::record_text(&record)?.to_owned();
            let prepared = self.provider.call(
                "prepare",
                json!({"id": self.document_id, "known": snapshot_sha256(&current_text)}),
            )?;
            if prepared.get("status").and_then(Value::as_str) != Some("ready") {
                return Err(DocsWebError::new(DocsErrorCode::DocsWebConflict));
            }
            self.check_mutation()?;
            let target = next_target(&current_text, &text)?;
            let pending = json!({"id": new_transaction_id(), "text": target});
            let mut next_record = record.clone();
            next_record
                .as_object_mut()
                .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?
                .insert("pending".to_owned(), pending);
            self.save(&next_record)?;
            self.send_pending(&next_record)?;
            record = self.load()?;
        }
        Ok(self.write_payload_bytes)
    }

    pub fn matches_remote(&mut self, text: &str, editor_only: bool) -> Result<bool> {
        let known = snapshot_sha256(text);
        let actual = if editor_only {
            self.provider.inspect_editor(&self.document_id, &known)?
        } else {
            self.provider
                .call("inspect", json!({"id": self.document_id, "known": known}))?
        };
        let status = actual.get("status").and_then(Value::as_str);
        let received = actual.get("hash").and_then(Value::as_str);
        if status == Some("ready") && received == Some(known.as_str()) {
            return Ok(true);
        }
        if status == Some("changed")
            && let Some(r) = received
            && is_sha256_hex(r)
            && r != known
        {
            return Ok(false);
        }
        Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain))
    }

    /// Restore a managed copy from the archive, including remote-only edits.
    pub fn sync_mirror(
        &mut self,
        text: &str,
        repair_target: Option<&dyn Fn() -> Result<String>>,
    ) -> Result<usize> {
        self.write_payload_bytes = 0;
        self.repaired = false;
        let mut text = docs_text(text);
        let record = self.load()?;
        if record.get("repair").is_none() {
            let fast_path = if record == json!({"text": text}) {
                self.matches_remote(&text, false).map(
                    |matched| {
                        if matched { Some(0) } else { None }
                    },
                )
            } else {
                self.sync(&text).map(Some)
            };
            match fast_path {
                Ok(Some(bytes)) => return Ok(bytes),
                Ok(None) => {}
                Err(err) => {
                    if err.code != DocsErrorCode::DocsWebConflict
                        || self.load()?.get("pending").is_some()
                    {
                        return Err(err);
                    }
                }
            }
            let current = self.load()?;
            let current_text = Self::record_text(&current)?.to_owned();
            self.save(&json!({"text": current_text, "repair": true, "repair_pending": null}))?;
        }

        self.repaired = true;
        if let Some(target_fn) = repair_target {
            text = docs_text(&target_fn()?);
        }

        let mut previous_hash: Option<String> = None;
        loop {
            let mut record = self.load()?;
            let route = repair_route(&record)?;
            let requires_proof = route != RepairRoute::Fresh;
            let actual = match self.provider.read_repair_base(&self.document_id) {
                Ok(read) => read,
                Err(err) => {
                    if requires_proof {
                        return Err(DocsWebError::reconciliation(
                            ReconciliationObservation::ReadUnavailable,
                        ));
                    }
                    return Err(err);
                }
            };
            if snapshot_sha256(&actual.text) != actual.hash {
                if requires_proof {
                    return Err(DocsWebError::reconciliation(
                        ReconciliationObservation::ReadUnavailable,
                    ));
                }
                return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
            }
            self.check_mutation()?;
            if self.load()? != record {
                return Err(DocsWebError::reconciliation(
                    ReconciliationObservation::JournalChanged,
                ));
            }
            match route {
                RepairRoute::Retained => {
                    let retained = record
                        .get("repair_pending")
                        .and_then(Value::as_object)
                        .ok_or_else(|| {
                            DocsWebError::reconciliation(ReconciliationObservation::ReadUnavailable)
                        })?;
                    let retained_before = retained
                        .get("before")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let retained_after = retained
                        .get("after")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if actual.hash != retained_after {
                        let obs = if actual.hash == retained_before {
                            ReconciliationObservation::PriorRevision
                        } else {
                            ReconciliationObservation::OtherRevision
                        };
                        return Err(DocsWebError::reconciliation(obs));
                    }
                    self.provider
                        .call("close", json!({"id": self.document_id}))?;
                    self.check_mutation()?;
                    if self.load()? != record {
                        return Err(DocsWebError::reconciliation(
                            ReconciliationObservation::JournalChanged,
                        ));
                    }
                    record
                        .as_object_mut()
                        .expect("record is object")
                        .insert("repair_pending".to_owned(), Value::Null);
                    self.save(&record)?;
                }
                RepairRoute::Legacy => {
                    if actual.text != text {
                        return Err(DocsWebError::reconciliation(
                            ReconciliationObservation::OtherRevision,
                        ));
                    }
                }
                RepairRoute::Fresh => {}
            }

            if actual.text == text {
                self.save(&json!({"text": text}))?;
                return Ok(self.write_payload_bytes);
            }
            if previous_hash.as_deref() == Some(actual.hash.as_str()) {
                return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
            }
            previous_hash = Some(actual.hash.clone());
            let after = next_target(&actual.text, &text)?;
            let after_hash = snapshot_sha256(&after);
            let edits = text_edits(&actual.text, &after);
            let commands = editor_commands(&edits)?;
            record
                .as_object_mut()
                .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?
                .insert(
                    "repair_pending".to_owned(),
                    json!({"before": actual.hash, "after": after_hash}),
                );
            self.save(&record)?;

            self.check_mutation()?;
            match self.provider.write(
                &self.document_id,
                &new_transaction_id(),
                &actual.hash,
                &after_hash,
                &commands,
                false,
            ) {
                Ok(sent) => {
                    self.write_payload_bytes += sent;
                }
                Err(err) => {
                    if err.is_not_sent() {
                        record
                            .as_object_mut()
                            .expect("record is object")
                            .insert("repair_pending".to_owned(), Value::Null);
                        self.save(&record)?;
                    }
                    return Err(err);
                }
            }
            if after == text {
                self.save(&json!({"text": text}))?;
                return Ok(self.write_payload_bytes);
            }
        }
    }
}
