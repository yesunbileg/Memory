-- Actual SQLite schema dump from a fresh Python Store v3 backup; synthetic receipt.
BEGIN TRANSACTION;
CREATE TABLE checkpoints (key TEXT PRIMARY KEY,value TEXT NOT NULL);
CREATE TABLE conversations (
 id TEXT PRIMARY KEY, external_id TEXT NOT NULL, platform TEXT NOT NULL,
 account TEXT NOT NULL, title TEXT, project TEXT, models TEXT NOT NULL,
 created_at TEXT, updated_at TEXT, source_url TEXT,
 revision INTEGER NOT NULL DEFAULT 1, UNIQUE(platform,account,external_id)
);
CREATE TABLE legacy_job_snapshots(job_id INTEGER PRIMARY KEY REFERENCES sync_jobs(id),title TEXT NOT NULL,snapshot BLOB NOT NULL);
CREATE TABLE messages (
 id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL REFERENCES conversations(id),
 native_id TEXT NOT NULL, sequence INTEGER NOT NULL CHECK(sequence>0),
 role TEXT NOT NULL CHECK(role IN ('user','assistant')),
 kind TEXT NOT NULL CHECK(kind IN ('text','progress','thinking_summary')),
 text TEXT NOT NULL, timestamp TEXT, model TEXT, content_hash TEXT NOT NULL,
 UNIQUE(conversation_id,native_id), UNIQUE(conversation_id,sequence)
);
CREATE TABLE outbound_revisions(segment_id TEXT NOT NULL REFERENCES segments(id),
 revision INTEGER NOT NULL, masking_policy INTEGER NOT NULL, sha256 TEXT NOT NULL,
 snapshot BLOB NOT NULL, PRIMARY KEY(segment_id,revision));
CREATE TABLE registered_sources(source_id TEXT PRIMARY KEY);
CREATE TABLE segment_messages (
 segment_id TEXT NOT NULL REFERENCES segments(id), message_id TEXT NOT NULL REFERENCES messages(id),
 position INTEGER NOT NULL, PRIMARY KEY(segment_id,message_id), UNIQUE(segment_id,position)
);
CREATE TABLE segment_metadata (
 segment_id TEXT NOT NULL REFERENCES segments(id), conversation_id TEXT NOT NULL REFERENCES conversations(id),
 metadata TEXT NOT NULL, PRIMARY KEY(segment_id,conversation_id)
);
CREATE TABLE segment_parents (
 segment_id TEXT NOT NULL REFERENCES segments(id), parent_id TEXT NOT NULL REFERENCES segments(id),
 PRIMARY KEY(segment_id,parent_id)
);
CREATE TABLE segments (
 id TEXT PRIMARY KEY, state TEXT NOT NULL CHECK(state IN ('open','sealed','retired')),
 revision INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL,
 content_hash TEXT NOT NULL DEFAULT '', word_count INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE settings (key TEXT PRIMARY KEY,value TEXT NOT NULL);
INSERT INTO "settings" VALUES('receipt_key','"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"');
CREATE TABLE source_map (
 segment_id TEXT PRIMARY KEY REFERENCES segments(id), source_id TEXT NOT NULL UNIQUE,
 revision INTEGER NOT NULL
);
CREATE TABLE source_receipts(source_id TEXT PRIMARY KEY,segment_id TEXT NOT NULL,revision INTEGER NOT NULL,
 masking_policy INTEGER NOT NULL,sha256 TEXT NOT NULL,verified_at REAL NOT NULL,
 remote_state TEXT NOT NULL DEFAULT 'ready');
CREATE TABLE sync_jobs (
 id INTEGER PRIMARY KEY, segment_id TEXT NOT NULL REFERENCES segments(id), revision INTEGER NOT NULL,
 title TEXT NOT NULL, stage TEXT NOT NULL DEFAULT 'pending', new_source_id TEXT,
 old_source_ids TEXT NOT NULL DEFAULT '[]', attempts INTEGER NOT NULL DEFAULT 0,
 next_attempt REAL NOT NULL DEFAULT 0, error TEXT, prior_source_ids TEXT, failure_phase TEXT, UNIQUE(segment_id,revision)
);
CREATE UNIQUE INDEX one_open_segment ON segments(state) WHERE state='open';
CREATE INDEX segment_message_lookup ON segment_messages(message_id);
COMMIT;
PRAGMA user_version=3;
