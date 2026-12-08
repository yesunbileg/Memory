//! Local attestation of the trusted parent's authenticated fresh-claim scope.
//! Does not authenticate a provider, read credentials, or authorize an upload.
use rusqlite::{Connection, params};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct AttemptBinding {
    marker: String,
    archive_instance_json: String,
    notebook_json: String,
    identity_json: String,
    account_email: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    version: u8,
    archive_instance: String,
    job_id: i64,
    segment: String,
    revision: i64,
    title: String,
    masking_policy: i64,
    snapshot_sha256: String,
    issuer: String,
    account_subject: String,
    notebook_id: String,
}

fn bounded(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

impl AttemptBinding {
    pub(in super::super) fn matches_claim(
        &self,
        job: i64,
        segment: &str,
        revision: i64,
        title: &str,
        sha: &str,
        policy: i64,
    ) -> Option<bool> {
        if self.marker.len() > 4096
            || [
                &self.archive_instance_json,
                &self.notebook_json,
                &self.identity_json,
            ]
            .iter()
            .any(|s| s.len() > 8192)
        {
            return Some(false);
        }
        let marker: Marker = serde_json::from_str(&self.marker).ok()?;
        let instance: String = serde_json::from_str(&self.archive_instance_json).ok()?;
        let notebook: String = serde_json::from_str(&self.notebook_json).ok()?;
        let identity: serde_json::Value = serde_json::from_str(&self.identity_json).ok()?;
        Some(
            marker.version == 1
                && marker.job_id == job
                && marker.segment == segment
                && marker.revision == revision
                && marker.title == title
                && matches!(policy, 3 | 4)
                && marker.masking_policy == policy
                && marker.snapshot_sha256 == sha
                && marker.issuer == "https://accounts.google.com"
                && bounded(&marker.account_subject, 256)
                && !marker.account_subject.contains('@')
                && bounded(&instance, 256)
                && marker.archive_instance == instance
                && super::super::register_upload_wire::valid_id(&notebook)
                && marker.notebook_id == notebook
                && bounded(&self.account_email, 254)
                && self.account_email.contains('@')
                && identity.get("id").and_then(|v| v.as_str()) == Some(notebook.as_str())
                && identity.get("account").and_then(|v| v.as_str())
                    == Some(self.account_email.as_str())
                && identity.get("can_write").and_then(|v| v.as_bool()) == Some(true),
        )
    }

    pub(in super::super) fn current(
        &self,
        db: &Connection,
        job: i64,
        committed: bool,
    ) -> Option<bool> {
        let matches = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='archive_instance_id' AND value=?1)
                AND EXISTS(SELECT 1 FROM main.settings WHERE key='notebook_id' AND value=?2)
                AND EXISTS(SELECT 1 FROM main.settings WHERE key='notebook_identity' AND value=?3)",
            params![self.archive_instance_json, self.notebook_json, self.identity_json], |r| r.get::<_, bool>(0),
        ).ok()?;
        if !matches {
            return Some(false);
        }
        if !committed {
            return unbound(db, job);
        }
        db.query_row("SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key='markdown-attempt-binding:'||?1 AND value=?2)",
            params![job, self.marker], |r| r.get(0)).ok()
    }

    pub(in super::super) fn insert(&self, db: &Connection, job: i64) -> Option<()> {
        (db.execute(
            "INSERT INTO main.checkpoints(key,value) VALUES('markdown-attempt-binding:'||?1,?2)",
            params![job, self.marker],
        )
        .ok()?
            == 1)
            .then_some(())
    }
}

pub(in super::super) fn unbound(db: &Connection, job: i64) -> Option<bool> {
    db.query_row("SELECT NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key='markdown-attempt-binding:'||?1)", [job], |r| r.get(0)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> (Connection, AttemptBinding) {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        let binding = AttemptBinding {
            archive_instance_json: json!("archive-A").to_string(),
            notebook_json: json!("notebook-A").to_string(),
            identity_json:
                json!({"id":"notebook-A","account":"a@example.invalid","can_write":true})
                    .to_string(),
            account_email: "a@example.invalid".into(),
            marker: json!({"version":1,"archive_instance":"archive-A","job_id":1,
                "segment":"SEG-001","revision":1,"title":"fixture.md","masking_policy":3,
                "snapshot_sha256":"fixture-sha","issuer":"https://accounts.google.com",
                "account_subject":"fixture-subject-A","notebook_id":"notebook-A"})
            .to_string(),
        };
        for (key, value) in [
            ("archive_instance_id", &binding.archive_instance_json),
            ("notebook_id", &binding.notebook_json),
            ("notebook_identity", &binding.identity_json),
        ] {
            db.execute("INSERT INTO settings VALUES(?1,?2)", params![key, value])
                .unwrap();
        }
        (db, binding)
    }

    #[test]
    fn marker_insert_rollback_and_committed_guard() {
        let (mut db, binding) = fixture();
        assert_eq!(
            binding.matches_claim(1, "SEG-001", 1, "fixture.md", "fixture-sha", 3),
            Some(true)
        );
        assert_eq!(binding.current(&db, 1, false), Some(true));
        {
            let tx = db.transaction().unwrap();
            binding.insert(&tx, 1).unwrap();
            assert_eq!(binding.current(&tx, 1, true), Some(true));
            assert!(binding.insert(&tx, 1).is_none());
            // No commit: the first marker insert rolls back with its owner.
        }
        assert_eq!(unbound(&db, 1), Some(true));
        let tx = db.transaction().unwrap();
        binding.insert(&tx, 1).unwrap();
        tx.commit().unwrap();
        assert_eq!(binding.current(&db, 1, true), Some(true));
        assert_eq!(binding.current(&db, 1, false), Some(false));
        assert_eq!(unbound(&db, 1), Some(false));
    }

    #[test]
    fn exact_identity_setting_and_attempt_mismatch_hold() {
        let (db, binding) = fixture();
        binding.insert(&db, 1).unwrap();
        assert_eq!(
            binding.matches_claim(2, "SEG-001", 1, "fixture.md", "fixture-sha", 3),
            Some(false)
        );
        assert_eq!(
            binding.matches_claim(1, "SEG-001", 2, "fixture.md", "fixture-sha", 3),
            Some(false)
        );
        db.execute(
            "UPDATE settings SET value=? WHERE key='notebook_identity'",
            [
                json!({"id":"notebook-A","account":"b@example.invalid","can_write":true})
                    .to_string(),
            ],
        )
        .unwrap();
        assert_eq!(binding.current(&db, 1, true), Some(false));
    }
}
