# Native Rust migration — agent dispatch pack

Pinned GitHub baseline: `bf23e61d4b2d472866daa73f2adb9610afd74250`.

Leader owns integration. Each worker receives the common prompt plus exactly one lane prompt. Start independent audit/test design in parallel; implementation uses exclusive paths and agreed contracts. GitHub is the canonical handoff, not personal machines or private chat files. Existing unpublished changes are not assumed absent or available.

## Common prompt

You are an isolated ChatGPT worker for yesunbileg/Memory, not the leader. Start from GitHub commit bf23e61d4b2d472866daa73f2adb9610afd74250 unless the leader explicitly supplies a newer pinned integration SHA. Existing verified code must be reused. The repository is public: never upload personal data, credentials or private transcripts. Work only in your own cloud environment or GitHub Actions; do not call Universal Developer, remote desktop tools, or use the user's computer. Use synthetic HOME, SQLite fixtures and fake providers; no real login, provider writes, or browser profile. Keep the browser extension unchanged. Use Superpowers planning/TDD/verification and Rust Anything pinned workflow when applicable; verify command syntax, never fabricate tests or timings. First inspect actual code and prior GitHub work; post your proposed exclusive file ownership and dependencies in the coordination issue. Analysis and nonoverlapping test design can begin immediately; wait for leader acknowledgement before modifying shared paths or wiring against unapproved interfaces. Create only your own branch migration/<lane>-<slug> from pinned baseline as necessary; do not merge, force-push or alter main/integration/other branches. Use own cloud clone or GitHub connector; if no execution runtime, submit a draft PR with unverified status and rely on appropriate CI, or report HOLD. Shared manifests, lockfiles, entrypoints, packaging and CI changes require leader approval. Native Rust owns ordinary runtime; no generic Python fallback; any required non-Rust provider adapter must be justified with reproducible evidence. Deliver a draft PR targeting migration/rust-integration with exact SHA, changed paths, commands, raw test/CI evidence, known gaps, and PASS/HOLD/FAIL; comments in the coordination issue are the shared handoff. Do not claim module tests prove installed runtime ownership. Do not expose secrets or waive failures.

## Individual prompts

### Agent 01 — repo-audit

Your lane: 01. Branch: `migration/01-repo-audit`.

Audit current HEAD, existing Rust owners, prior commits/PRs and runtime fallbacks. Map entrypoints to actual owners, propose exclusive paths for lanes, list missing prior work. Read-only source; publish inventory.

Dependencies: none. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 02 — rust-anything

Your lane: 02. Branch: `migration/02-rust-anything`.

Reproduce pinned Rust Anything 5.1.1 (055a7742820991a751a5f41beac31d8e59716dac) in disposable cloud; verify actual commands, analyze and produce repeatable diff/gate/bench/lift scaffold. No production launcher changes.

Dependencies: none. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 03 — baseline

Your lane: 03. Branch: `migration/03-baseline`.

Record/replay Python reference on synthetic HOME/database and fake providers. Capture stdout/stderr/exit, logical rows, output hashes and side effects. Reject same_failure and missed cases.

Dependencies: none. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 04 — architecture

Your lane: 04. Branch: `migration/04-architecture`.

Map shared Rust APIs, errors, ownership boundaries and dependency contracts from existing code. Propose minimal shared wiring and exact file assignments; no shared edits before leader approval.

Dependencies: 01 for implementation contract. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 05 — sqlite-reader

Your lane: 05. Branch: `migration/05-sqlite-reader`.

Complete native read/query/index/pagination/snapshot handling; differential tests for malformed inputs, IDs/order and concurrent WAL. Own only allocated reader code.

Dependencies: 04,03 for wiring. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 06 — sqlite-writer

Your lane: 06. Branch: `migration/06-sqlite-writer`.

Complete authenticated single-writer ownership for active/bound archives; transactions, revisions, dedup, alias and unknown-commit safety. Test synthetic WAL and crash paths.

Dependencies: 04,03 for wiring. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 07 — backup-restore

Your lane: 07. Branch: `migration/07-backup-restore`.

Native schema migrations, backup/restore and recovery with atomic writes, rollback and old-format fixtures. Preserve qualified existing native paths.

Dependencies: 06 contract. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 08 — secret-detector

Your lane: 08. Branch: `migration/08-secret-detector`.

Port remaining detection and Unicode/entropy/key cases, using only fabricated credentials; exact differential and negative tests; never print detected values.

Dependencies: 03 for final replay. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 09 — publication-privacy

Your lane: 09. Branch: `migration/09-publication-privacy`.

Port masking, residual gate, fail-closed output, policy migration behavior; test blocked publication, preview parity, and source identity. No actual provider writes.

Dependencies: 08 contract. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 10 — markdown

Your lane: 10. Branch: `migration/10-markdown`.

Port remaining segment/render/hash operations; prove exact bytes, ordering, Unicode, stable IDs and SHA-256 with synthetic fixtures.

Dependencies: 03 for final replay. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 11 — codex-collector

Your lane: 11. Branch: `migration/11-codex-collector`.

Port Codex donor parsing, incremental import, Stop hooks and receipt checks; synthetic transcripts, checkpoint and interrupted import tests.

Dependencies: 06 writer contract. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 12 — opencode-collector

Your lane: 12. Branch: `migration/12-opencode-collector`.

Port OpenCode SQLite/JSON donor parsing, idle hooks and checkpoints; validate identity and dependency changes, never retry ambiguous writes.

Dependencies: 06 writer contract. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 13 — web-native-host

Your lane: 13. Branch: `migration/13-web-native-host`.

Port ChatGPT/Claude/Dots native messaging host and stable identity capture; framing/origin/discovery/idempotency tests; extension unchanged; no real browser profile.

Dependencies: 06 writer contract. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 14 — sync-engine

Your lane: 14. Branch: `migration/14-sync-engine`.

Port durable queue, scheduling, retries/cancellation, uncertain-state recovery and background ownership; fake transports and no duplicate effects.

Dependencies: 06,09,10,15,16 contracts. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 15 — notebooklm

Your lane: 15. Branch: `migration/15-notebooklm`.

Keep NotebookLM as retrieval engine. Inventory provider calls; implement typed Rust boundary and fake transport tests, prove any unavoidable non-Rust adapter requirement. No real login/writes.

Dependencies: 04 contract. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 16 — google-docs

Your lane: 16. Branch: `migration/16-google-docs`.

Port publication/reconciliation/recovery interface and receipt state using fakes; document independently justified adapter limits. No real Google writes or login.

Dependencies: 04,09 contract. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 17 — native-cli

Your lane: 17. Branch: `migration/17-native-cli`.

Port remaining commands/dispatch from actual installed ai-memory, preserve flags/output/errors; no general fallback. Coordinate common launcher/packaging changes with leader.

Dependencies: 05–16 contracts. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 18 — native-mcp

Your lane: 18. Branch: `migration/18-native-mcp`.

Port ordinary native MCP stdio, tool schemas, bound retrieval and citation verification, cancellation and fake provider behavior; exercise installed endpoint.

Dependencies: 05,15 contracts. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 19 — native-tui

Your lane: 19. Branch: `migration/19-native-tui`.

Port ordinary mem interactive session: setup/chats/progress/keyboard/cancellation and terminal cleanup; PTY tests; no read-only-only success claim.

Dependencies: 05,14,15,17 contracts. Report blockers instead of guessing interfaces; continue independent work where possible.

### Agent 20 — integration-lift

Your lane: 20. Branch: `migration/20-integration-lift`.

Independently validate packaging, installed CLI/TUI/MCP/host, replay, benchmark, rollback, zero general fallback and 12 gates; own integration only when leader authorizes.

Dependencies: all accepted lanes. Report blockers instead of guessing interfaces; continue independent work where possible.

## Acceptance gates (not yet verified)

1. Installed ordinary ai-memory Rust-owned.
2. Ordinary mem Rust-owned.
3. SQLite archive, migration, backup/restore Rust-owned.
4. Collector/native messaging contracts pass.
5. MCP stdio and citation verification pass.
6. Privacy/masking/residual gate pass.
7. Sync/recovery state machine Rust-owned.
8. Required recorded behavior replays without unexplained misses.
9. General Python runtime fallback zero.
10. Provider exceptions independently justified.
11. Equivalent performance and rollback rehearsal pass.
12. Browser extension unchanged.

Benchmarks: synthetic 1k/100k/1M archives where relevant, equivalent workloads, raw p50/p95/CPU/peak RSS; distinguish provider waits. No production installation or live archive changes.
