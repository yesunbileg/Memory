# Experimental Memory archive catalog

A standalone Linux command for counting rows in a **closed, private Memory
SQLite backup**. This experiment is not invoked by the Python application,
does not change its default behavior, and has no provider or browser code.
It does not implement full `ai-memory status`, source eligibility, or retrieval.

```sh
ai-memory --db /path/to/current/archive.sqlite backup /private/new-backup.sqlite
cargo run --locked --manifest-path rust-core/Cargo.toml --release -- \
  --snapshot /private/new-backup.sqlite
```

Use a completed, standalone backup with rollback journal format
(`journal_mode=DELETE` is recommended). Do not point the command at a live
archive, or use a raw file copy of a live SQLite database. The backup contains
private data even though the command only prints counts. Store and remove
the backup as appropriate.

The command requires schema v3, the Memory v3 table set, and the structural
receipt marker. It rejects WAL-format headers and any `-wal`, `-shm`, or
`-journal` sibling, even an empty one. It does not authenticate a file or prove
its provenance. The caller must keep the backup closed to writers and avoid
renaming/replacing it or its parent while inspecting it. Header and sidecar
checks cannot prove that no other process is writing. SQLite is opened in
immutable, read-only mode **only after** these checks for a caller-designated
snapshot, using no sidecars or archive lock. Data changes, migrations,
database creation, and changes to file permissions are not supported.

The JSON fields are `schema_version`, `conversations`, `messages`,
`active_segments` (segment state not `retired`), `mapped_sources` (local
`source_map` rows, not a provider readiness check), and `pending_jobs`
(stages other than `done` and `superseded`, including missing-source holds).
Failures produce a fixed category on stderr without paths, contents, values
from settings, or SQLite diagnostics.

Run the isolated Rust test suite with:

```sh
cargo test --locked --manifest-path rust-core/Cargo.toml
```

## Optional conversation metadata pages

Add `--list` after the snapshot path to return a metadata page instead
of counts:

```sh
cargo run --locked --manifest-path rust-core/Cargo.toml --release -- \
  --snapshot /private/new-backup.sqlite --list --limit 50
```

Use `--after <next_after>` on the same snapshot for the next page. The cursor
is an archive conversation ID and is returned only if another row exists.
The default limit is 50, with 1–100 allowed. This is binary ID order for bulk
traversal, not chronological UI order.

Page version 1 returns `items` with `id`, known `platform` (or `other`),
`created_at` and `updated_at` (UTC milliseconds, or null if SQLite cannot
interpret them as dates), and `message_count`. Conversation metadata remains
private even though the reader does not return titles, account names,
external IDs, or messages. Keep page output and cursors within the intended
local workflow.

## Experimental live-WAL library

The Rust library (not the command) exposes `live_counts(&Transaction)` for
six typed counts taken from one **already pinned** Memory v3 read snapshot.
The owner must open a trusted local archive read-only with normal SQLite WAL
locking, set `trusted_schema=OFF`, begin a transaction, and read from
`main` to pin the snapshot before calling. `BEGIN` alone (or `SELECT 1`)
does not pin it. The library rejects an unpinned transaction, a writable
owner, and connections that do not report WAL mode, including an immutable
open of a live WAL archive.

The helper has no path argument and does not open files, commit, checkpoint,
manage locks, or set options. SQLite's **owner connection** may create or
update WAL coordination sidecars, which is why this is not a standalone
path-based live command. Keep the owner connection alive during the read
and close/reopen it on coordinated archive replacement. Take a fresh
transaction to observe new committed writes; an already pinned transaction
keeps its earlier view. This is not yet called by the Python backend or TUI.
