# Memory — Updated Rust System Design & Architecture (`docs/migration-architecture.md`)

> Aligns with Lane 04 of `docs/migration-repo-audit.md`, `docs/migration-board.md`, and `docs/rust-whole-app-migration.md`.

## 1. Architectural Principles & Trust Boundaries

1. **Rust-first Core (`#![forbid(unsafe_code)]`, MSRV `1.85.0`):**
   - `rust-core` (`memory-rust-catalog`) owns archive validation, read-only WAL snapshots, single-writer imports, backup/restore, outbound privacy masking, Native Messaging framing, ordinary MCP JSON-RPC 2.0 routing, Codex plugin dispatch, and the sync state machine.
   - Zero `unsafe` code, zero `.unwrap()` in production paths, and deterministic UTF-8 byte-offset handling.
2. **Single-Writer SQLite WAL Isolation:**
   - Only the admitted archive owner writes to `main` (v3 schema, 14 tables, 64-hex `receipt_key` marker).
   - Readers (`live_counts`, `storage.rs`, `show.rs`, `isolated_service_read.rs`) enforce `readonly`, `trusted_schema=OFF`, `journal_mode=wal`, and pinned read transactions.
3. **Fail-Closed Outbound Privacy Gate (`privacy.rs`):**
   - An empty partial scan (`detector::scan_explicit`) **never** authorizes outbound upload.
   - Every outbound payload passes `privacy::redact_sensitive` + `privacy::verify_outbound_clean` (explicit recognizers + entropy preview + YAML credential-default guard + post-mask residual check) before leaving the process.
4. **Uncertain Cloud Write Invariant (`sync_engine.rs`):**
   - `UploadOutcome::Uncertain` (dropped ACK, timeout, ambiguous remote state) transitions to `JobDisposition::HeldUncertain { auto_retry_allowed: false }`. Uncertain uploads are **never** automatically retried.
5. **Thin External Runtime Adapters:**
   - Browser extension (`vendor/hstry/extension/**`) remains JavaScript (MV3) and communicates over 4-byte LE Native Messaging (`native_messaging.rs`).
   - Google OAuth / NotebookLM transport stays behind the `SyncProvider` trait until Rust HTTP/auth parity is verified.

## 2. System Component Map

```text
+-----------------------------------------------------------------------+
|                         External Entrypoints                          |
|  ai-memory CLI | mem TUI | Chromium MV3 Ext | Codex/MCP Host (stdio)  |
+--------+------------+------------+-------------------+----------------+
         |            |            |                   |
         v            v            v                   v
+----------------+ +------+ +--------------+ +--------------------------+
| codex_plugin   | | TUI  | | native_      | | mcp_gateway              |
| hooks.json     | | shell| | messaging    | | JSON-RPC 2.0 router      |
| validator      | |      | | 4B LE framing| | initialize/tools/cancel  |
+--------+-------+ +--+---+ +------+-------+ +------------+-------------+
         |            |            |                      |
         +------------+------------+----------------------+
                      |
                      v
+-----------------------------------------------------------------------+
|                    Core Archive & Privacy Layer                       |
|  storage / show / catalog_views  (Read-Only Pinned WAL Snapshots)     |
|  import_writer / init / backup / restore  (Single-Writer Owner)       |
|  privacy + detector + render  (Fail-Closed Masking & Residual Gate)   |
+------------------------------------+----------------------------------+
                                     |
                                     v
+-----------------------------------------------------------------------+
|                     Sync & Provider Orchestration                     |
|  sync_engine (SyncEngine<P: SyncProvider>)                            |
|  sync_decision / sync_queue / sync_batch / sync_recovery / docs       |
|  -> Thin Provider Adapters (Google Docs / NotebookLM / FakeProvider)  |
+-----------------------------------------------------------------------+
```

## 3. Core Data Flows

### 3.1 Read Path (Phase 1)
1. Caller opens SQLite in `readonly` WAL mode with `trusted_schema=OFF`.
2. `lib::validate_live_owner` verifies pinned `TransactionState::Read`, `wal` mode, and `valid_archive` (14 tables + `receipt_key` shape).
3. `storage.rs` / `show.rs` / `catalog_views/` return immutable snapshot views to `mcp_gateway` and `memory-rust-terminal`.

### 3.2 Single-Writer & Archive Lifecycle (Phase 2)
1. Legacy writers are stopped; distinct-UID/service isolation (`isolated_owner.rs`) or canonical owner admission guards `import_writer.rs`.
2. `init_archive.rs`, `backup_archive.rs`, and `restore_archive.rs` enforce schema v3 invariants and fail-closed recovery snapshots.

### 3.3 Outbound Privacy & Sync Path (Phases 3 & 5)
1. `sync_queue` / `sync_decision` select eligible segments.
2. `sync_engine::SyncEngine::execute_job` runs:
   - `privacy::redact_sensitive(raw_content)` (merges explicit + range + entropy spans, masks while preserving UTF-8 positions and `\r`/`\n`).
   - `privacy::verify_outbound_clean(&masked)` (runs all residual checks + YAML default guard).
   - Computes `privacy::snapshot_sha256(&masked)` and invokes `SyncProvider::upload_segment`.
3. Outcomes:
   - `Confirmed { remote_id }` -> `JobDisposition::Completed`
   - `DefinitiveFailure { reason }` -> `JobDisposition::RetryableFailure` (eligible for `sync_queue::retry` backoff)
   - `Uncertain { reason }` -> `JobDisposition::HeldUncertain { auto_retry_allowed: false }`

### 3.4 Native Messaging & Ordinary MCP (Phase 4)
- **Native Messaging (`native_messaging.rs`):** Reads 4-byte LE frames (`<= 1 MiB`), validates `chrome-extension://<32-char-id>/` origin, generates `NativeHostManifest`, and routes `Discover` / `Check` / `Capture` to `browser_capture_normalize.rs` and `import_writer.rs`.
- **MCP Gateway (`mcp_gateway.rs`):** Handles `initialize` (`2024-11-05`), `ping`, `tools/list` (`memory_status`, `memory_search`, `memory_show`, `memory_sync_status`), `tools/call`, and `notifications/cancelled` via the `McpBackend` trait.
- **Codex Plugin (`codex_plugin.rs`):** Validates `ai-memory-hooks-v1` `hooks.json` with absolute paths and builds exact `codex` / `mcp` CLI invocation plans without Python startup.

## 4. Cutover & Verification Invariants (Phases 6–7)
- No default route switches from Python to Rust until:
  1. Python-vs-Rust parity tests pass on synthetic fixtures.
  2. `p50` / `p95` latency and peak RSS meet or beat the Python baseline.
  3. Zero general Python fallback paths remain in `installed_command.rs` and `entrypoint.py`.
