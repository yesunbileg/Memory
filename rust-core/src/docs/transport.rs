use crate::docs::error::{DocsDiagnostic, DocsErrorCode, DocsWebError, Result};
use crate::docs::protocol::{
    MultiCommand, ReceiptVerdict, submitted_receipt, validate_document_id,
};
use serde_json::{Value, json};

pub const MAX_INSPECT_BATCH: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairBaseRead {
    pub text: String,
    pub hash: String,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationOutput {
    pub result: Value,
    pub content: Option<String>,
}

pub trait DocsTransport {
    fn operation(&mut self, action: &str, payload: Value) -> Result<OperationOutput>;

    fn call(&mut self, action: &str, payload: Value) -> Result<Value> {
        Ok(self.operation(action, payload)?.result)
    }

    fn release(&mut self) -> Result<Value> {
        self.call("release", json!({}))
    }

    /// Return matching export proofs only; false requires authoritative inspection.
    fn inspect_many(&mut self, entries: &[(&str, &str)]) -> Result<Vec<bool>> {
        let payload_entries: Vec<Value> = entries
            .iter()
            .map(|(doc, known)| json!({"id": doc, "known": known}))
            .collect();
        let result = self.call("inspect_many", json!({ "entries": payload_entries }))?;
        if result.get("status").and_then(Value::as_str) != Some("inspected") {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
        }
        let matches = result
            .get("matches")
            .and_then(Value::as_array)
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        if matches.len() != entries.len() {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
        }
        let mut out = Vec::with_capacity(matches.len());
        for value in matches {
            let b = value
                .as_bool()
                .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
            out.push(b);
        }
        Ok(out)
    }

    fn inspect_editor(&mut self, doc: &str, known: &str) -> Result<Value> {
        self.call("inspect_editor", json!({ "id": doc, "known": known }))
    }

    fn read_repair_base(&mut self, doc: &str) -> Result<RepairBaseRead> {
        let output = self.operation("read_repair_base", json!({ "id": doc }))?;
        let text = output
            .content
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        let hash = output
            .result
            .get("hash")
            .and_then(Value::as_str)
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?
            .to_owned();
        let revision = output
            .result
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        Ok(RepairBaseRead {
            text,
            hash,
            revision,
        })
    }

    fn create(&mut self, title: &str) -> Result<String> {
        let result = self.call("create", json!({ "title": title }))?;
        let doc = result
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        validate_document_id(doc)?;
        Ok(doc.to_owned())
    }

    fn confirm_title(&mut self, doc: &str, title: &str) -> Result<()> {
        let result = self.call("title", json!({ "id": doc, "title": title }))?;
        if result.get("status").and_then(Value::as_str) != Some("named") {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebTitleUnconfirmed));
        }
        Ok(())
    }

    fn write(
        &mut self,
        doc: &str,
        transaction: &str,
        before: &str,
        after: &str,
        commands: &[MultiCommand],
        recovering: bool,
    ) -> Result<usize> {
        let result = self.call(
            "write",
            json!({
                "id": doc,
                "transaction": transaction,
                "before": before,
                "after": after,
                "commands": commands,
                "recover": recovering,
            }),
        )?;
        let status = result.get("status").and_then(Value::as_str);
        let diagnostic = result
            .get("diagnostic")
            .and_then(Value::as_str)
            .and_then(DocsDiagnostic::from_str);
        match status {
            Some("committed") => {
                let bytes = result
                    .get("bytes")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
                if bytes != 0 {
                    return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain));
                }
                Ok(0)
            }
            Some("conflict") => Err(DocsWebError::new(DocsErrorCode::DocsWebConflict)),
            Some("not_sent") => {
                Err(DocsWebError::new(DocsErrorCode::DocsWebNotSent).with_diagnostic(diagnostic))
            }
            Some("submitted") => match submitted_receipt(&result) {
                ReceiptVerdict::Conflict => Err(DocsWebError::new(DocsErrorCode::DocsWebConflict)),
                ReceiptVerdict::Uncertain => {
                    Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain)
                        .with_diagnostic(Some(DocsDiagnostic::SaveAckInvalid)))
                }
                ReceiptVerdict::Confirmed => {
                    let bytes = result
                        .get("bytes")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
                    Ok(bytes as usize)
                }
            },
            _ => {
                Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain).with_diagnostic(diagnostic))
            }
        }
    }
}

/// Extract `AI_MEMORY_DOCS_RESULT={...}` payloads from worker stdout.
pub fn parse_driver_result(action: &str, output: &str, status: i32) -> Result<Value> {
    let prefix = "AI_MEMORY_DOCS_RESULT=";
    let mut matches = Vec::new();
    for line in output.lines() {
        let candidate = line.strip_prefix("[log] ").unwrap_or(line);
        if let Some(json_part) = candidate.strip_prefix(prefix) {
            matches.push(json_part);
        }
    }
    if status != 0 || matches.len() != 1 {
        if matches!(action, "create" | "write") && output.contains("extension is not connected") {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebNotSent).not_sent());
        }
        return Err(DocsWebError::new(DocsErrorCode::DocsWebUnavailable)
            .with_diagnostic(Some(DocsDiagnostic::WorkerResponseInvalid)));
    }
    let parsed: Value = serde_json::from_str(matches[0]).map_err(|_| {
        DocsWebError::new(DocsErrorCode::DocsWebUncertain)
            .with_diagnostic(Some(DocsDiagnostic::WorkerResponseInvalid))
    })?;
    if !parsed.is_object() {
        return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain)
            .with_diagnostic(Some(DocsDiagnostic::WorkerResponseInvalid)));
    }
    let diagnostic = parsed
        .get("diagnostic")
        .and_then(Value::as_str)
        .and_then(DocsDiagnostic::from_str);
    match parsed.get("status").and_then(Value::as_str) {
        Some("unavailable") => Err(DocsWebError::new(DocsErrorCode::DocsWebUnavailable)),
        Some("auth_required") => {
            Err(DocsWebError::new(DocsErrorCode::DocsWebAuthRequired).with_diagnostic(diagnostic))
        }
        _ => Ok(parsed),
    }
}
