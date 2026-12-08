
CREATE TABLE outbound_revisions(segment_id TEXT NOT NULL REFERENCES segments(id),
 revision INTEGER NOT NULL, masking_policy INTEGER NOT NULL, sha256 TEXT NOT NULL,
 snapshot BLOB NOT NULL, PRIMARY KEY(segment_id,revision));
CREATE TABLE source_receipts(source_id TEXT PRIMARY KEY,segment_id TEXT NOT NULL,revision INTEGER NOT NULL,
 masking_policy INTEGER NOT NULL,sha256 TEXT NOT NULL,verified_at REAL NOT NULL,
 remote_state TEXT NOT NULL DEFAULT 'ready');
CREATE TABLE legacy_job_snapshots(job_id INTEGER PRIMARY KEY REFERENCES sync_jobs(id),title TEXT NOT NULL,snapshot BLOB NOT NULL);
CREATE TABLE registered_sources(source_id TEXT PRIMARY KEY);
ALTER TABLE sync_jobs ADD COLUMN prior_source_ids TEXT;
ALTER TABLE sync_jobs ADD COLUMN failure_phase TEXT;
INSERT INTO settings(key,value) VALUES('receipt_key',json_quote(lower(hex(randomblob(32)))));
