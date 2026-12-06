# Rust migration: first integrated source tranche

Baseline: `e6fbad1`. Rust is the destination for every feasible Memory
component. This tranche adds testable Rust implementations of **bounded
contracts**, not a switch of the Python application's production defaults. An
explicit diagnostic CLI command is available for detached backup metadata.
The existing CLI, Textual app, MCP stdio service, live SQLite writer, native host,
and publisher continue on the existing paths. A built Rust module is not
evidence that its surrounding workflow has migrated.

## Scope and ownership

| Surface | This tranche | Still owned by the current runtime |
| --- | --- | --- |
| SQLite/read index | Bounded read projection on an already pinned read-only archive transaction | Connection and sidecar policy, writes/migrations, backup/restore, persistent search indexes |
| Ingest and dedup | Normalized-record checks and deterministic identity/replay evidence | Provider parsing, canonical merge/conflicts/order, atomic writes, authoritative receipt |
| Markdown and masking | Deterministic framing/application of already-verified mask spans | Secret recognition and verification, full metadata generation and outbound publication |
| Sync | Pure decisions for due/no-op/retry/recovery | Durable queue transitions, scheduling, upload/readiness verification, ownership and cleanup, provider I/O |
| UI and MCP | Sync-progress projection; MCP tool input bounds and safe errors | Textual screens, command/process lifecycle, public CLI, MCP transport, tools/citations/answers |

The Chromium extension and browser-side DOM code are outside the migration.
Google authentication and NotebookLM/Docs transport remain in supported
adapters until a viable equivalent has functional parity. Retain an adapter
only while its functional gap or equivalent-workload regression is documented;
revisit it when the relevant API, fixture, or measurement changes. No parallel
writers or publishers are introduced.

## Verification and next cutover

Run `cargo fmt --manifest-path rust-core/Cargo.toml --check` and
`cargo test --locked --manifest-path rust-core/Cargo.toml`. Run the existing
Python and JS contract suites without enabling any experimental route. Tests
use synthetic fixtures; an offline policy/projection result is not evidence
of signed-in Google behavior or an end-to-end latency improvement.

The next cutover candidate is a single optional **live** local read route
after WAL, paging, and parity tests. Disabling that route must leave the same
archive and public behavior without a migration. Writes,
authoritative receipts, provider calls, terminal rendering and MCP stdio
need their own fixture, crash/recovery and deployment gates. See the
[Rust-first plan](superpowers/plans/2026-12-05-memory-rust-first.md).


## Opt-in backup catalog

Build a trusted local Rust binary and pass its absolute path explicitly:

```sh
cargo build --locked --release --manifest-path rust-core/Cargo.toml
ai-memory --db /path/to/archive.sqlite backup /private/new-backup.sqlite
ai-memory rust-catalog --snapshot /private/new-backup.sqlite \
  --rust-bin "$PWD/rust-core/target/release/memory-rust-catalog" --limit 50
```

Begin only after the backup command has completed. Keep the backup private
and closed to writers until the catalog exits. Do not use a raw copy of an
active SQLite archive: WAL-format files and any WAL/SHM/journal sidecars are
rejected. The files and their containing directories must not be replaced
during the read. Header checks cannot prove that all writers are stopped.

The command returns the first 1–100 chats by descending conversation time
(with archive ID tie-break), containing only IDs, timestamp, message count,
and revision, along with whether there are more matches. The metadata still
belongs to the private archive. This is not the live TUI, full status,
publication readiness, or a search result. This endpoint does not support
chronological continuation or timestamps outside its documented profile;
errors are reported, not retried through a different backend. Existing CLI,
TUI, MCP and capture paths keep their previous defaults.

## Sync decision advisory

The Rust `sync_decision` module combines validated local queue facts and a
separately verified provider preflight into a typed result. It performs no
I/O and cannot start the worker, create a source, retry an ambiguous upload,
or delete anything. Python still owns scheduling, credentials, account
binding, persistent state transitions, and provider calls. Existing behavior
does not consult this module.

The explicit `sync-plan` dry run reads a **closed v3 portable backup**, not
the live archive. It does not change `sync` or the automatic worker. The
adapter reads active binding
presence, opt-in, the status/queue projection, holds and local schedule from
one pinned read-only snapshot. It does not open an archive with a constructor
that can initialize or migrate it, fetch remote inventory, refresh Google
auth, start background work, or emit raw binding or credential values.
Report provider/Docs access as unknown unless separately verified against the
current archive, notebook and account with a defined freshness window. A
recorded login path or an old preflight result is not proof of permission.

Separate a locally due queue from the automatic worker's debounce and actual
scheduling. Preserve manual vs. automatic semantics: a future automatic
retry is not due; a missing-source hold is reconciliation, not a new upload;
an uncertain or existing attempt must be inspected, not retried
automatically. Only an explicit execution path can recheck current archive
state and authorize any operation. A “due” advisory never grants permission.

Run the opt-in command from an installed Python package and a trusted Rust binary:

```sh
cargo build --locked --release --bin memory-rust-sync-advisory --manifest-path rust-core/Cargo.toml
ai-memory --db /path/to/archive.sqlite backup /private/sync-plan.sqlite
ai-memory sync-plan --snapshot /private/sync-plan.sqlite \
  --rust-bin "$PWD/rust-core/target/release/memory-rust-sync-advisory" --mode automatic
```

The backup command creates the portable artifact; the subsequent adviser
does not modify it. Use manual mode to inspect the local distinction between
“automatic disabled” and “not configured”; it does not grant permission to
sync. Rust receives only a bounded scalar projection via stdin, not the
backup path or credentials. With provider access unverified it can report
local backlog, no-op, blocked, reconciliation or unknown, but never due for
execution. Its JSON timing is derived from the backup's captured local data,
not a live schedule or an authorization. Test opt-out, pending/unbound
archives, sidecar refusal and safe errors with both real processes.


## Partial credential span detector

The bounded Rust advisory reports candidate spans for provider tokens,
Slack/Discord webhooks, PEM payloads, credential query parameters, database
password flags, Google cookies, JWTs, and selected command, pgpass, SQL, and
URL password forms. It also has separate entropy and YAML-default checks.
Candidate spans use UTF-8 byte offsets. An empty scan is **not** a clean result:
the advisory does not cover the full credential-assignment grammar or make
publication decisions. Python still owns production masking and outbound
verification.

## Opt-in Rust terminal and MCP previews

The terminal command shows a bounded chronological metadata page from a
closed v3 backup. It does not implement a conversation viewer, interactive
Textual UI or real sync progress. The optional progress example is explicitly
synthetic and disabled by default.

```sh
cargo run --locked --manifest-path rust-core/Cargo.toml --bin memory-rust-terminal -- \\
  --snapshot /private/new-backup.sqlite --width 80 --limit 20
```

A separate MCP stdio binary exposes only `memory_snapshot_counts`. Configure
an MCP client with its absolute executable path and the arguments
`["--snapshot", "/private/new-backup.sqlite"]`. Do not replace the existing
Memory MCP server with it if you need `memory_ask`, Google, or verified
citations. The lightweight server captures only local counts at start, never
opens a remote service, and refuses a live WAL archive.

```sh
cargo build --locked --release --bins --manifest-path rust-core/Cargo.toml
# Test-only server path: rust-core/target/release/memory-rust-mcp
```

The original `cargo run` default remains the catalog. Neither binary is
auto-selected or installed by the Python package.

## Detached import writer experiment

The Rust `import_writer` module applies a normalized packet to a trusted,
private detached v3 database using a caller-owned read-write connection.
It has no production route and does not accept a path. The connection must
be idle, use normal SQLite locking with DELETE journaling and synchronous
FULL/EXTRA, enforce foreign keys, and disable trusted schema. Live WAL,
archives with provider binding/segments/jobs/receipts and unusual trigger
or table setups are out of scope.

This pilot inserts alias-free, dense-sequence records, recognizes exact
replays, and can append a strict message suffix to an unchanged existing
prefix. Replays and supported appends preserve Python row and checkpoint
parity. An edited prefix, tied alternate, or conflicting state requires
reconciliation by the existing owner and rolls back the packet. The returned counts are local transaction results, not browser
capture or publishing receipts. A failed commit is explicitly unconfirmed;
never replay that result using another writer. End-to-end production use
requires explicit single-writer handoff, schema/recovery parity, backup and
rollback before activation.

### Opt-in import into a new copy

```sh
cargo build --locked --release --bin memory-rust-detached-import --manifest-path rust-core/Cargo.toml
ai-memory rust-import-copy --snapshot /private/closed-backup.sqlite \\
  --records /private/normalized-conversations.json --output /private/new-detached.sqlite \\
  --rust-bin "$PWD/rust-core/target/release/memory-rust-detached-import"
```

Use an already closed portable v3 backup, not an active archive. Keep the
source and destination directories private and stationary during import.
The backup must not contain segments, upload jobs, publication receipts, or Docs
publication tables. The destination must be a new filename in an existing
directory. Supply a JSON array of normalized records within 16 MiB (including
the internal wire envelope); raw browser captures or bound browser receipts
are not input. For example:

```json
[{"platform":"chatgpt","account":"local","external_id":"example-1","title":"Example","models":[],"messages":[{"native_id":"first","sequence":1,"role":"user","kind":"text","text":"Сайн байна уу"}]}]
```

Each packet must consist only of fresh insertions, byte-equivalent
replays, or supported strict suffix appends. Unsupported edits, alternate
captures and IDs/aliases are rejected as a group, with no automatic fallback. Python creates a private
temporary copy and removes the old binding from the copy, rekeys identity,
checks the resulting database, and publishes by atomic no-overwrite link.
The trusted Rust subprocess writes only in staging; no original archive,
record file, or existing output is modified. It cannot send a browser
receipt, network request or automatic publication. Existing capture and
import entry points are not routed through Rust.

## Opt-in Rust inside existing app commands

The portable Python package still works without Rust. The checked Linux x86-64
native wheel bundles the Rust sync clock: ordinary sync checks it without a
runtime flag, with the Python clock retained for unsupported reads. The
managed native `show` reader is selected only after a verified runtime install
and only for protected read-only WAL archives. The routes below are opt-in;
they are not default replacements for their Python entry points. Build from a
reviewed checkout into a private prefix:

```sh
cargo install --locked --path rust-core --root "$HOME/.local"
```

Use explicit trusted binary paths:

- `ai-memory show ID --snapshot /private/closed.sqlite --rust-bin "$HOME/.local/bin/memory-rust-catalog"`
  pages a closed v3 backup without opening the normal archive. Text is omitted
  unless `--include-body` is requested. Existing unpaged `show ID` is unchanged.
- `uv run mem.py --rust-progress-bin "$HOME/.local/bin/memory-rust-progress"`
  opts the existing TUI progress displays into cached local Rust rendering.
- Set `AI_MEMORY_RUST_SYNC_RETRY_BIN` to the absolute
  `memory-rust-sync-advisory` path to opt into Rust retry arithmetic. The engine
  falls back to the Python arithmetic on a helper failure; it never repeats
  an upload because of that failure.
- Set `AI_MEMORY_RUST_MCP_VALIDATOR` to the absolute `memory-rust-mcp` path
  for Rust input-shape checking inside `ai-memory mcp`. The subprocess does
  not see question text. Python still decides eligible sources and citations.

These routes do not replace the live writer, Google adapters, Textual shell,
or Python privacy and publishing authority. Process launch and IPC are
included in application latency; no speed claim is made for the opt-in hooks.

The owner-safe live ranking prototype was not enabled: interleaved synthetic
10,000-chat tests with the same outputs measured 25.57 ms median in Python
and 34.23 ms through the Rust child, including metadata transfer. The native
closed-backup reader is a different path and does not have this row-transfer
cost.

## Measuring manual sync reconciliation

To separate the slow “reconciling existing sources” step on a **normal,
intended** sync run, start the launcher with `AI_MEMORY_SYNC_TRACE=1`
(for example, `AI_MEMORY_SYNC_TRACE=1 ai-memory sync` with your usual options).
The flag does not make sync read-only; do not run it just to inspect an
unresolved publication. Automatic runs do not emit this diagnostic.

One `memory_sync_reconcile` JSON line on stderr reports elapsed time and
request counts for NotebookLM inventory, Docs batch export, editor-only
checks, and individual proof (which can include a fallback). The remaining
`local_and_enqueue_ms` includes local candidate selection and enqueueing;
it is not upload time or a pure SQLite benchmark. No document IDs, account
identifiers, text, paths, tokens or remote errors are printed. This instruments
the existing Python reconciliation path and does not change Rust routing.
