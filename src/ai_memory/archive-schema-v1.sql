
CREATE TABLE IF NOT EXISTS conversations (
 id TEXT PRIMARY KEY, external_id TEXT NOT NULL, platform TEXT NOT NULL,
 account TEXT NOT NULL, title TEXT, project TEXT, models TEXT NOT NULL,
 created_at TEXT, updated_at TEXT, source_url TEXT,
 revision INTEGER NOT NULL DEFAULT 1, UNIQUE(platform,account,external_id)
);
CREATE TABLE IF NOT EXISTS messages (
 id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL REFERENCES conversations(id),
 native_id TEXT NOT NULL, sequence INTEGER NOT NULL CHECK(sequence>0),
 role TEXT NOT NULL CHECK(role IN ('user','assistant')),
 kind TEXT NOT NULL CHECK(kind IN ('text','progress','thinking_summary')),
 text TEXT NOT NULL, timestamp TEXT, model TEXT, content_hash TEXT NOT NULL,
 UNIQUE(conversation_id,native_id), UNIQUE(conversation_id,sequence)
);
CREATE TABLE IF NOT EXISTS segments (
 id TEXT PRIMARY KEY, state TEXT NOT NULL CHECK(state IN ('open','sealed','retired')),
 revision INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL,
 content_hash TEXT NOT NULL DEFAULT '', word_count INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS one_open_segment ON segments(state) WHERE state='open';
CREATE TABLE IF NOT EXISTS segment_messages (
 segment_id TEXT NOT NULL REFERENCES segments(id), message_id TEXT NOT NULL REFERENCES messages(id),
 position INTEGER NOT NULL, PRIMARY KEY(segment_id,message_id), UNIQUE(segment_id,position)
);
CREATE INDEX IF NOT EXISTS segment_message_lookup ON segment_messages(message_id);
CREATE TABLE IF NOT EXISTS segment_metadata (
 segment_id TEXT NOT NULL REFERENCES segments(id), conversation_id TEXT NOT NULL REFERENCES conversations(id),
 metadata TEXT NOT NULL, PRIMARY KEY(segment_id,conversation_id)
);
CREATE TABLE IF NOT EXISTS segment_parents (
 segment_id TEXT NOT NULL REFERENCES segments(id), parent_id TEXT NOT NULL REFERENCES segments(id),
 PRIMARY KEY(segment_id,parent_id)
);
CREATE TABLE IF NOT EXISTS source_map (
 segment_id TEXT PRIMARY KEY REFERENCES segments(id), source_id TEXT NOT NULL UNIQUE,
 revision INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sync_jobs (
 id INTEGER PRIMARY KEY, segment_id TEXT NOT NULL REFERENCES segments(id), revision INTEGER NOT NULL,
 title TEXT NOT NULL, stage TEXT NOT NULL DEFAULT 'pending', new_source_id TEXT,
 old_source_ids TEXT NOT NULL DEFAULT '[]', attempts INTEGER NOT NULL DEFAULT 0,
 next_attempt REAL NOT NULL DEFAULT 0, error TEXT, UNIQUE(segment_id,revision)
);
CREATE TABLE IF NOT EXISTS checkpoints (key TEXT PRIMARY KEY,value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY,value TEXT NOT NULL);
PRAGMA user_version=1;
