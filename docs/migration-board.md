# Memory Rust Migration — Unified Work Board (Phase 7)

Consolidated tracking board unifying `docs/rust-whole-app-migration.md`, `docs/migration-repo-audit.md` (fallback inventory), `docs/memory-rust-migration-status.md`, and `docs/migration-agent-dispatch.md`.

> **Phase 7 acceptance:** Runtime ownership is Rust-first and fail-closed. Source scans and formatting do not establish behavioral parity; accept only after integrated Rust, wheel and replay gates pass.

## Baseline & CI Commands (Phase 0 Gate)

Run in order before accepting any phase cutover:

```sh
cargo fmt --manifest-path rust-core/Cargo.toml --check
cargo test --locked --manifest-path rust-core/Cargo.toml
cargo build --locked --release --manifest-path rust-core/Cargo.toml
cargo test --locked --manifest-path rust-core/inventory-ffi/Cargo.toml
# MSRV 1.85.0 verification:
cargo +1.85.0 check --locked --manifest-path rust-core/Cargo.toml
# Python & JS suites:
uv run pytest
npm test
```

## Phase Status Board

| Phase | Scope | Key Modules (Rust / Python) | Status |
|---|---|---|---|
| **0 – Foundation** | Unify migration docs into one board; establish green CI baseline & MSRV 1.85.0 check | `docs/migration-board.md`, `docs/migration-repo-audit.md`, `.github/workflows/checks.yml` | Board consolidated; CI/MSRV pending Rust toolchain |
| **1 – Live Read Path** | Python-oracle parity tests; live read-only WAL snapshot; opt-in TUI wiring with p50/p95 | `rust-core/src/storage.rs`, `show.rs`, `catalog_views/`, `isolated_service_read.rs` | Existing Rust readers present; parity & p50/p95 pending |
| **2 – Single Writer** | Stop legacy writers; distinct UID/service isolation; archive identity + backup/restore; `store.py` | `rust-core/src/import_writer.rs`, `init_archive.rs`, `backup_archive.rs`, `restore_archive.rs` | Isolated two-UID writer exists; canonical active/bound takeover pending |
| **3 – Privacy / Masking** | Full Rust `privacy.py` parity; fail-closed outbound gate (empty partial scan != clean) | `rust-core/src/privacy.rs`, `detector.rs`, `render.rs`, `mask_migration.rs` | `privacy.rs` outbound gate & `redact_sensitive` added; parity tests pending |
| **4 – Eliminate General Fallback** | Remaining CLI, ordinary MCP (`gateway.py`), Native Messaging (`native.py`), Codex `run.py` | `rust-core/src/mcp_gateway.rs`, `native_messaging.rs`, `codex_plugin.rs`, `bin/memory-rust-cli.rs` | Core Rust modules added; CLI/installed entrypoint cutover pending |
| **5 – Sync & Provider** | `sync.py`, `publication`, `web_docs` in Rust; fake-provider tests; no auto-retry on uncertain upload | `rust-core/src/sync_engine.rs`, `sync_decision.rs`, `sync_queue.rs`, `sync_recovery.rs`, `docs/` | `sync_engine.rs` + `SyncProvider` trait added; live provider adapter parity pending |
| **6 – Rust TUI** | Replace `mem.py` (Textual); narrow/wide terminal, cancel, setup, sync progress | `rust-core/src/bin/memory-rust-terminal.rs`, `terminal_chat.rs`, `tui_progress.rs` | Read-only/protected shell exists; full editable PTY parity pending |
| **7 – Final Gate** | Zero general fallback, replay suite, rollback check; JS extension stays JS; remove Python last | `docs/migration-repo-audit.md` fallback inventory | Cutover in progress; integrated build, replay and wheel gates pending |

## Fallback Inventory Reference

Authoritative entrypoint & fallback table is maintained in `docs/migration-repo-audit.md` ("Entrypoints and fallback inventory"):
1. Installed Linux native `ai-memory` (`installed_command.rs`)
2. Portable install & `python -m ai_memory` (`entrypoint.py`)
3. Installed `mem` (`installed_mem.rs` / `mem.py`)
4. Automatic sync (`sync.py`, `sync_schedule.py`, `auto_publish.py`)
5. Ordinary MCP (`gateway.py` -> `mcp_gateway.rs`)
6. Browser Native Messaging (`native.py` -> `native_messaging.rs`)
7. Codex plugin MCP/Stop (`plugins/ai-memory/scripts/run.py` -> `codex_plugin.rs`)
8. Optional legacy receiver (`ai-memory-receiver.service.example`)

## Phase 7 — Zero-fallback ownership

- Native Linux release: `ai-memory` and `mem` are Rust executables. MCP, native messaging, Codex hooks, sync and provider dispatch are assigned to Rust owners. Unsupported or unconfirmed operations fail closed rather than launching a compatibility interpreter.
- The Python module entrypoint dispatches to the current environment's installed native ELF launcher, never a PATH-selected script. The older protected Rust show/status reader remains eligible under existing archive and receipt guards; otherwise the module exits nonzero.
- The Hatch hook verifies prebuilt binaries before packaging them. The native CLI requires native MCP; native discovery is installed as a script when supplied with a native command wheel. Helper-only/development builds and explicit Python oracle/compatibility code remain outside the production native dispatch contract.
- `vendor/hstry/extension/**` remains JavaScript and is excluded from Rust conversion.
- Acceptance requires a literal fallback scan with no matches, native regression suites, installed-wheel checks and replay/parity tests. Explicit legacy scripts and Python dependencies are not claimed removed by this checkpoint.
- A native refusal does not demonstrate parity. Do not report publication success without verified provider completion or bypass ownership, UID, WAL or Policy 4 checks.
