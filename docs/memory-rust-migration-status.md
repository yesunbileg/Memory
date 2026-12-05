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

The next observable slice is an explicit `sync-plan` dry run, not a change to
`sync` or the automatic worker. An adapter should read active binding
presence, opt-in, the status/queue projection, holds and local schedule from
one pinned read-only snapshot. It must not open an archive with a constructor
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

The dry-run adapter must first replay synthetic cases for disabled/unbound
automatic sync, pending and clean archives, bounded retry deadlines,
missing-only holds mixed with runnable work, ambiguous operations, unknown
or stale preflight, Docs requirements, and archive changes during a read.
Compare SQLite content/sidecars, provider call and spawn counts before and
after: no write, network, or worker action belongs to this route.

## Partial credential span detector

The Rust detector recognizes the current provider-token, Slack/Discord
webhook, and complete or malformed PEM span patterns on bounded text.
Its spans are immutable byte offsets. A partial scan is **not** a clean
result, even when it finds zero spans. Python's full detector and outbound
verification are still authoritative; no production code changes its
masking or publication behavior. Google cookies/JWT boundaries,
generic/quoted credentials, URLs/commands, localized assignments and entropy
are not covered by this slice.
