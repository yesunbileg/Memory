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

With rustup, this checkout uses Rust 1.100.1 via the root
`rust-toolchain.toml`. CI uses the same toolchain for formatting, Rust tests,
and Python integration tests. The core still declares Rust 1.85 as its
minimum, checked separately in CI.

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

## Installed catalog and private message pages

Install from your reviewed checkout into a directory you control; this
does not replace the Python Memory commands or change startup defaults.

```sh
cargo install --locked --path rust-core --bin memory-rust-catalog --root "$HOME/.local"
"$HOME/.local/bin/memory-rust-catalog" --snapshot /private/closed.sqlite --messages CX-0123456789ABCDEF --limit 10
```

The message page defaults to metadata only: message IDs, sequence, role, and
kind. Add `--include-body` only to read exact archived text locally from your
own closed copy. Such output can contain secrets: do not redirect it to
shared logs. If a page returns `next_after_sequence`, pass that value as
`--after-sequence` on the **same unchanged backup**. The row cap and 256 KiB
encoded page budget can shorten pages. A single item that cannot fit is
refused without printing its body. The existing Python `show` command remains
available for unpaged local inspection.

This Rust query uses the existing conversation+sequence SQLite keyset; it
does not build or modify an index. Its standalone execution is not a
citation, a remote eligibility check, a live TUI migration, or a benchmark
of existing Python paths. It refuses live WAL databases. The release and
Python wheels still do not ship/install a native binary; local Cargo install
on Linux is the supported experimental build path.

The existing `ai-memory show` command can also use that installed reader
without opening its usual `--db`:

```sh
ai-memory show CX-0123456789ABCDEF --snapshot /private/closed.sqlite \
  --rust-bin "$HOME/.local/bin/memory-rust-catalog" --limit 10
```

This explicit mode keeps the same metadata-only default, `--include-body`
option, and `next_after_sequence` cursor as the Rust binary. A request must
choose both the closed backup and the absolute path to a trusted local
binary. The existing `ai-memory show ID` behavior is unchanged.

## Verified Linux staging bundle

The Rust CI job builds the pinned release executables and runs its Rust/Python
integration tests against those binaries. On pushes it stages the same bytes in
`ai-memory-rust-runtime-linux-x86_64`, with a manifest for the commit, compiler,
architecture, and exact executable hashes. This is a verification artifact,
not an auto-installer or a default-runtime switch. It does not change the
Python wheel or the browser extension.

The Linux terminal can locally observe the existing publisher without opening
the database:

```sh
memory-rust-terminal --watch-sync /path/to/archive.sqlite
```

The monitor shows only verified active publisher telemetry. Acknowledged speed
does not indicate percent of bytes remaining; indexing is a separate phase.
Pressing `q` and Enter closes the viewer, not the publisher. The publisher
records the archive file identity at session start; readers ignore legacy
records without identity and hide telemetry from a replaced archive. This
affects visibility only and never stops or retries a sync.

The detached Rust MCP process supports optional aggregate source eligibility
with `--source-eligibility` alongside `--snapshot`. It reports counts for that
closed snapshot; it does not confirm current remote state or contact a
provider. On supported unbound snapshots this opt-in also exposes the
ordinary `memory_status` and the exact offline denial for both retrieval
tools. Retrieval never produces answers or citations in the detached
server. A configured or unproven snapshot does not advertise these tools.
The existing default tool list does not change.

## Exact-prefix append on a detached copy

The existing local `ai-memory rust-import-copy` workflow also accepts an
alias-free normalized transcript whose conversation metadata and every prior
message exactly match the current archive. The input must include the full
existing prefix and use dense sequence numbers. For a nonempty suffix, the
conversation timestamp may also advance if both clocks are supported
offset-aware ISO timestamps and the newer instant is proved exactly. Only
prior message-version checkpoints equal to the earlier clock may advance,
and only if the incoming version resolves to the new one. Other stored
versions must remain exact. These
updates, new suffix rows, and the single revision advance commit together.
The CLI reports
an `appended` count when at least one conversation was extended; it omits that
field otherwise. The source backup is unchanged, and an exact retry on another
copy does not advance the revision.

Other metadata edits, timestamp-only updates, stale or unknown clocks,
truncated or reordered snapshots, nonmatching prefix versions, alternate
captures, and published or segmented state remain unsupported. Use this only with a closed,
private backup and a new output, not a live archive or the normal collector.
This does not transfer live writer ownership or establish search-index parity.

## Read-only proof for incremental OpenCode source checkpoints

Given the exact previously selected OpenCode source path and a freshly
generated Python dependency fingerprint, the Rust library can compare it with
the source checkpoint in a caller-pinned read-only WAL snapshot. This is
limited to the ordinary single-source key, not Codex metadata or independent
directory entries. The probe returns a match decision, not the stored path,
fingerprint, or any message. It does not open source paths or advance a
checkpoint, and cannot itself authorize skipping a subsequent scan. The normal
collector and writer remain unchanged. Detached restore deliberately does not
retain normal source fingerprints; the probe is not a portable cache.

Run the optional real CLI comparison with Python 3.12, normal Memory Python
dependencies, and Node 24:

    AI_MEMORY_IMPORT_RESUME_TEST_PYTHON="$PWD/.venv/bin/python" \
      cargo test --locked --manifest-path rust-core/Cargo.toml \
      --test import_resume -- --include-ignored

The fixture checks that changing only a dependent OpenCode part invalidates
the old fingerprint, and that the ordinary Python collector and the Rust
probe agree before and after the new checkpoint. This is native-import
checkpoint parity, not a text search index or NotebookLM indexing.
