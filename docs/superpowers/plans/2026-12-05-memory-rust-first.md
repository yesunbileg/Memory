# Memory Rust-first migration plan

**Spec:** [Memory Rust-first migration](../specs/2026-12-05-memory-rust-first-design.md).
**Execution baseline:** `f845986`. **Status:** in progress on `main`.

**Release goal:** the normal `ai-memory`, sync, MCP and terminal workflows use Rust by default wherever feasible. A separate binary, optional flag, or parity fixture is evidence, not completion. The browser extension is unchanged. Keep Google authentication or NotebookLM transport in a thin existing-language adapter only when functionality requires it or equivalent direct Rust is demonstrably slower.

**First privacy checkpoint:** Rust now recognizes credential query values, selected Google cookie values, and JWTs as advisory spans. The Rust advisory uses CPython 3.12-compatible Unicode word boundaries; Python still owns the complete detector and publication gate. The read-only migration preview now holds same-content merge lineages and restored histories that no longer carry provider journals; its Rust SQLite counterpart now agrees on the pinned synthetic cases. Neither applies a revision. Python still owns policy filtering, complete masking, and the final publication gate. Do not enable a new policy epoch or rewrite any outbound snapshot from this checkpoint. Rehearse migration with private copies; do not send or replay uncertain jobs. Continue with SQLite ownership, sync decisions, and normal MCP/TUI routing only as their gates pass.

**Writer cutover safety gate:** Changing SQLite's schema marker alone is not an ownership fence: a legacy connection opened before the change can still write. The current Python client revalidates on the write-capable connection before setup, which closes the tested probe/open window but does not revoke previously opened handles. Do not enable a new production writer in place. Prove that legacy writers are drained or denied access, publish a separately prepared archive behind an explicit single-owner boundary, and verify recovery on an unchanged portable copy before selecting Rust by default.

## Execution order and gates

| Phase | Work and dependency | Acceptance / rollback |
| --- | --- | --- |
| 0. Detached catalog | Verify the existing experimental crate with cargo test --locked from rust-core. Run memory-rust-catalog --snapshot PATH on synthetic closed v3 backups; compare six output keys and the bounded ID-ordered metadata pages to Python/SQLite | Missing, malformed, incompatible and sidecar inputs fail without writes or new files. No public CLI/host/install integration |
| 1. Reads and search | After 0, add typed status/pages/messages. Separately page or virtualize Textual list rows; do not wait on Rust UI. Prototype deterministic indexed search out-of-place; persisted indices wait on Phase 2 migration ownership | Exact fields/order, Unicode/CRLF, conflicts, missing/invalid DB; contracted live WAL visibility and one-snapshot semantics. Search rebuild/deletion/literal/paging parity; no Google calls. Config rollback for eligible read opt-in |
| 2. Writer / schema / ingest | After read/schema goldens, port SQLite transactions, migrations and backup/restore; transfer exclusive ownership explicitly. Normalize imports and replace vendored JS/TS parsers adapter by adapter | Fault-inject around commit, revision/dedup, tied conflicts, immutable rendered bytes, locks, disconnected restore/archive identity and old-client rejection. Verify backup restore/downgrade and export of any newer data before switch. No dual write or Python retry after ambiguous outcome |
| 3. Local policy, CLI, MCP, native host | After durable archive contract, port renderer/masking, eligibility/citation policy, CLI/MCP stdio and native bridge. Native uses proven Phase 2 pairing/ingest | Byte/hash and no-secrets fixtures; stale/foreign citations withheld; real MCP initialize/list/call; public flags, exits 0/1/2/130, native v2 frame, archive pairing, payload cap, receipts and wake after commit. Keep original registration/entrypoints until compatibility test passes |
| 4. Sync orchestration and transport | With policy and writer proven, Rust owns journals/retry/readiness/cleanup. Existing provider auth/Google I/O may use thin Python/JS adapters; replace provider transport when supported parity exists | Fake ambiguous upload, retries, cancellation, capacity and no deletion without proof/replacement. Separately authorized synthetic provider notebook only for live parity. No automatic replay of uncertain cloud operations with a different runtime |
| 5. Rust TUI and cleanup | Build Rust TUI against stable local/CLI interfaces. Compare against paginated Textual; retire old runtime only after parity, rollout and documented exceptions | Test keyboard/accessibility, narrow/wide layouts, first paint, navigation, archive replacement, setup, sync state and cancellation. Preserve prior runtime through opt-in and rollback. Keep permanent browser JS/DOM; re-evaluate other language exceptions on evidence |

Tasks in different lanes may run in parallel when their contracts and fixture ownership are independent. Use a focused RED/GREEN regression per change, then whole-suite replay and review the exact commit before integration. Rust is the target for every feasible component; an exception needs a functionality gap (or equivalent-workload evidence of slower Rust), an owner and a re-evaluation trigger. Equal speed with parity is sufficient for feasible scope.

## Current qualification and remaining cutover

- **Archive:** The detached importer appends only an exact normalized suffix, commits the suffix and its checkpoints together, and preserves the source backup. The separate OpenCode checkpoint probe matches the normal collector on a pinned snapshot. Neither claims the live writer fence or local text search parity.
- **Sync:** Synthetic tests prove durable Rust upload claims, ambiguous-outcome holds and single-witness adoption with no replay. They do not convert the normal publisher, authenticate a provider, or prove Google Docs/NotebookLM setup and readiness.
- **MCP/TUI:** The Rust server matches denials for proven unbound snapshots, not live retrieval or citation attribution. The terminal refuses stale telemetry after archive replacement. The ordinary MCP server and TUI still require live parity before switching.
- **Installation and measurement:** A verified managed v2 offline bundle enables ordinary flag-free `ai-memory show` on admitted protected WAL archives. The pinned frontend is sealed before execution and output is withheld when observed archive identity changes. The existing Python route remains for writable archives, unsupported hosts and other commands. Installed-wheel timings preserve exact output and untouched DB/WAL bytes; they do not qualify live writes, sync, or full CLI performance.

Next release gate: on isolated copies, establish exact masking/provenance and exclusive writer ownership; then test crash-restart and rollback through ordinary entry points before promoting any runtime default. This plan remains the single release goal.

## Current implementation wave (base `a1fe8af`)

Use one local `main` per independent worker; integrate on `main` in gate order.
Each row first reproduces the gap with a failing regression, then runs the
fixed path against the production Python oracle or actual I/O. Only the lead
updates the shared remote; no force push, provider traffic, or real archive
writes are part of this wave.

- [x] **Privacy:** `rust-core/src/partition.rs`: test a partially filled,
  pinned Markdown segment against the production Python planner. Preserve
  persisted positions and chronological render order, word limits, and
  deferral. `rust-core/src/detector.rs`: compare URL password byte ranges
  against Python's actual policy on Unicode boundaries and malformed URLs.
  Neither result alone authorizes masking or publication.
- [x] **Archive:** `src/ai_memory/rust_import_copy.py`: kill the real import
  after detached publication but before the parent-directory fsync. Recover
  only a fully verified, single-link destination or the unchanged backup.
  Never overwrite an existing archive or change the live-writer gate.
- [x] **Sync:** `src/ai_memory/sync.py` and Rust recovery: exercise a stale or
  mismatched receipt through normal Markdown reconciliation. Neither adopt
  the wrong source nor resend an ambiguous job; check exact retry deadlines.
- [x] **MCP:** `rust-core/src/mcp_citation_candidate.rs` and SDK tests: compare
  exact snapshot evidence and attribution with the stdio client, including
  stale or mixed bindings. A denied reference must not leak archive text.
- [x] **TUI:** Rust watch path and PTY tests: validate the publisher record at
  54 and 100 columns. Batch completion, acknowledged bytes/rate and indexing
  must remain separate, including missing, malformed and replaced state.
- [x] **Normal CLI:** `src/ai_memory/entrypoint.py` and installed CLI tests:
  verify the managed reader never reopens an already protected archive as a
  writable Python store after launch failure. Compare equivalent workloads
  at three sizes; do not expand default admission without measured parity.
- [x] **Integration:** run formatting, full Rust and Python suites, real SDK
  and PTY tests, the Rust MSRV, and existing browser regression tests. Record
  actual pass/skip counts and which production routes are still Python. —
  Recorded 2026-12-06 in `docs/rust-integration-wave-2026-12-06.md`: fmt clean,
  Rust 332/0 (+9 FFI), Python 3.12.16 full suite 1931 passed / 1 failed /
  102 skipped (the failure is a sandbox kernel-locking artifact with recorded
  evidence), browser 209/0. MSRV 1.85 declared but not runnable in the build
  sandbox (toolchain downloads blocked) — CI must run the 1.85 toolchain.

### What is still required to switch production defaults

These checkmarks qualify the bounded work above, not the end-state default.
The released switch remains gated by the full redaction and masking authority,
an independently isolated writer with legacy clients drained, and real
Google Docs + NotebookLM readiness/recovery and retrieval/citation parity.

The installed-wheel benchmark used 25 fresh CLI subprocesses per route on
warm cache. On private protected WAL fixtures with 100 / 1,000 / 10,000
conversations, p95 was 87 / 72 / 72 ms for the managed Rust reader versus
245 / 221 / 169 ms for the Python baseline. Output matched byte for byte, and
DB/WAL contents did not change. This evidence applies to ordinary `show`
on the admitted local archive only, not sync, TUI, or writable import.

## Next executable tasks

### Phase 0 verification

- [x] Run `cargo test --locked --manifest-path rust-core/Cargo.toml` and
  `cargo fmt --manifest-path rust-core/Cargo.toml --check`; confirm catalog
  fixture parity, error handling, privacy, and no filesystem changes. —
  Done 2026-12-06: 332 passed / 0 failed (+~28 env-gated ignored), fmt clean.
- [x] Build the release crate and run `python scripts/benchmark_rust_catalog.py
  --rust-binary rust-core/target/release/memory-rust-catalog --chats 10000
  --repetitions 25`. Verify all six fields and record p50/p95 plus backup cost.
  — Done 2026-12-06: six fields exact; Rust 4.53/5.14 ms p50/p95 versus Python
  24.30/25.61 ms on the same 100k-message snapshot; detached snapshot (backup)
  242.7 ms. Details in `docs/rust-integration-wave-2026-12-06.md`.
- [x] Run the existing Python and JS suites unchanged; verify the opt-in
  probe adds no dependency to the default launch paths. — Done 2026-12-06:
  Python 1931 passed / 1 failed (sandbox kernel-locking artifact) / 102
  skipped on CPython 3.12.16; JS 209 passed; the opt-in probe remains
  test-covered (`tests/test_mem_cli.py`) with no new default-path dependency.

### Phase 1: live local projections

- [x] Prove an internal Rust v3 counts operation over an existing read-only,
  pinned WAL transaction. Verify committed/uncommitted visibility across
  transactions, reject immutable/unpinned/writeable owners, and keep database
  and WAL payload bytes unchanged during the operation. The helper never
  opens a path; normal sidecar lifecycle belongs to the owner connection.
  Python integration, live path ownership and chronological parity are open.

- [ ] Write RED cross-runtime parity for a bounded first visible page,
  page boundaries with equal timestamps, mixed offsets, missing timestamps,
  Unicode, filter/selection preservation, and a new message committed in WAL
  between reads. Use `mem_backend.py` as the Python projection oracle.
- [ ] Add a versioned private request/response DTO in the Rust core. Validate
  ID/cursor and limit before I/O. Keep chronological TUI order distinct from
  offline ID-ordered traversal; do not approximate timestamps silently.
- [ ] Implement one live read-only snapshot with explicit WAL/sidecar policy.
  Prove no unintended writes, no stale reads caused by immutable mode, no
  path or secret leakage, and correct behavior for busy/replace/schema cases.
  Migration and writes stay with the current owner until Phase 2.
- [ ] Wire an explicit opt-in into the existing TUI backend; render only
  needed widgets per page. Add narrow/wide Textual tests. Measure actual first
  paint, scroll, small and large p95; disable the opt-in and verify fallback
  to the same archive without a migration or restart of background work.

## Shared evidence

- Run scripts/check.py, cargo test --locked, the Python CLI and true MCP stdio suites, gateway citation tests, TUI archive/status/progress tests, extension/native pairing and hook install, package tests, and relevant isolated provider simulations. Test fresh HOME and supported Linux architecture/libc artifacts; distinguish supported from independently tested.
- Time the same workload at each phase (100/10k chats and 1k/100k messages; local query, process startup, full first visible page/scroll, steady ingest). Separate snapshot-generation, cold/warm, p50/p95, CPU/RSS and network. No speed claim for UI, cloud, or writes from the six-count reader.
- Fresh review focus: live/unclosed WAL, crash at transaction boundaries, text/identifier/redaction drift, stale foreign citations, duplicate publisher/writer, native installation regressions, and identical UX under terminal width/cancellation. Each phase owns its cutover/rollback evidence. No production default switch from Phase 0.
