# Rust migration: first integrated source tranche

Baseline: `e6fbad1`. Rust is the destination for every feasible Memory
component. This tranche adds testable Rust implementations of **bounded
contracts**, not a switch of the Python application's production entry points.
The public CLI, Textual app, MCP stdio service, live SQLite writer, native host,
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

The next cutover candidate is a single optional local read route after live
archive opening, WAL, paging, and parity tests. Disabling that route must
leave the same archive and public behavior without a migration. Writes,
authoritative receipts, provider calls, terminal rendering and MCP stdio
need their own fixture, crash/recovery and deployment gates. See the
[Rust-first plan](superpowers/plans/2026-12-05-memory-rust-first.md).
