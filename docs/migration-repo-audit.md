# Lane 01 — repository ownership audit

Baseline: `bf23e61d4b2d472866daa73f2adb9610afd74250`. Static audit through GitHub connector only; no local computer, archive, credentials, browser or provider calls. Claim: [issue #3](https://github.com/yesunbileg/Memory/issues/3#issuecomment-7461832638). Source and line references below refer to the baseline, not this document's commit.

## Verdict and previous work

Baseline CI PASS; whole-app migration HOLD. A native binary at the entrypoint does not imply native ownership of the invoked operation. Reuse the qualified paths; do not restart the migration or remove compatibility routes until their replacements are proven. The zero-general-fallback gate is not met.

GitHub recursive tree response was not truncated. At inspection, main was the pinned baseline; integration was 840a95f6df812d52063904d8d73194fdea813b0a, one commit ahead, adding only docs/migration-agent-dispatch.md. Other visible branches were feature/event-hooks-sidebar-sync-list (ec02c2d2ce4561ba22c7fb81f7fbdcfae3b0070c) and fix/audit-fixes (066d589eadebd84d92b44d5b52f7d77fcae0477a). Historical PRs #1 and #2 were merged; neither was a new migration-lane PR. The branch/PR snapshot is point-in-time and concurrent work can change it.

Prior GitHub commits to retain:
- 0d62e418fceaf771c5f751366307b6ddc373c63c — Migrate qualified Memory runtime paths to Rust.
- 58f797b0a708dafd97aed0845f7ef0e97fe7b181 — Route installed sync cleanup decisions through Rust.
- 784364ee8c20929465a8a6e634f4cb02456c9e79 — Port guarded status and replay additional Rust migration boundaries.
- 555b82becfb9177b54ee7f0d1e97f9d54924ef39, 92910d2890477d69534b2c1bfc10613c7f5888ab, bf23e61d4b2d472866daa73f2adb9610afd74250 — subsequent CI fixture corrections.
- Prior unpublished local lanes: not available from the inspected GitHub refs; existence, correctness and SHAs not established. Leader can arrange a separately authorized GitHub handoff; this lane must not obtain them from the user's machine.

## Entrypoints and fallback inventory

| Actual entry | Existing Rust owner / qualified route | Remaining owner and boundary |
|---|---|---|
| Installed Linux native ai-memory | scripts/build_linux_wheel.sh:19–27 enables native flags; hatch_build.py packages executable and verifies protocol; memory-rust-cli.rs:139–149 calls installed dispatch. installed_command.rs:204–308 handles admitted init, restore, backup, status, show, auto and Docs recovery. | installed_command.rs:332–375 execs trusted sibling ai-memory-python if no native result. Uncertain native writes must not be retried through compatibility. |
| Portable install and python -m ai_memory | hatch_metadata.py:10–20 chooses scripts according to native build flags; entrypoint.py:224–320 selects guarded reader. | __main__.py -> entrypoint.py:390–405 -> cli.main for unsupported routes. Portable entry still Python. |
| Installed mem | memory-rust-terminal/installed_mem.rs:266–324 handles enrolled service/snapshot, protected archive, explicitly requested local browse or prompt pilot. | :326–329 execs mem-python; tui.py:137 imports packaged _mem_ui (mem.py); normal editable flows remain Python/Textual. scripts/mem:1–22 also execs checkout mem.py absent installed ELF. |
| Automatic sync | config/ai-memory-sync.service -> mem --background-sync; checkout scripts/mem -> ai-memory --db ... sync --automatic; installed_command.rs:226–231 qualified idle route. | Python cli.sync_archive, sync.SyncEngine, sync_schedule/auto_publish and provider adapters retain orchestration beyond qualified Rust branches. Do not mistake helper success for complete queue ownership. |
| Ordinary MCP | Installed CLI paired isolated helper exists (installed_command.rs:309–320); Rust memory-rust-mcp supports protected local/reviewed service; citation/input/snapshot workers. | entrypoint.py:340–346 and :390–405 route ordinary stock MCP through gateway.stdio_main; mcp_stdio_relay.rs:1–4 explicitly leaves mutable state, cancellation and provider work to SDK child. gateway.MemoryApplication remains ordinary owner. |
| Browser Native Messaging | native.py:630–642 selects bundled native discovery; ordinary_stdio.rs:276–365 qualified capture; stable-identity and isolated writer code exists. | native.py:440 legacy interpreter registration; ordinary_stdio.rs:424–441 runs python -m ai_memory.native; :545–583 unsupported packets, unqualified capture or identity use fallback. No extension modification needed for native-side ownership changes. |
| Codex plugin MCP/Stop | plugins/ai-memory/.mcp.json and hooks/hooks.json start python3 -I scripts/run.py; run.py validates settings and execs configured CLI. Native lifecycle hook and codex_first_rollout exist. | Python plugin dispatch and CLI collector compatibility remain; any host-required glue exception needs evidence. config/install_hooks.py and config/opencode-memory.js are shared installer/integration glue. |
| Optional legacy receiver | config/ai-memory-receiver.service.example -> ai-memory --db ... connect. | Legacy HTTP gateway/connection path; ordinary CLI contract must be classified rather than silently dropped. |
| Cloud/portable bootstrap | config/cloud-install.sh runs uv/Python checks. | Packaging/build tools are distinct from production runtime; do not infer runtime ownership from build language. |

Source: [pinned tree](https://github.com/yesunbileg/Memory/tree/bf23e61d4b2d472866daa73f2adb9610afd74250), [whole-app status](https://github.com/yesunbileg/Memory/blob/bf23e61d4b2d472866daa73f2adb9610afd74250/docs/rust-whole-app-migration.md). The older memory-rust-migration-status.md describes the first tranche; reconcile with the actual entrypoints above rather than assuming every earlier opt-in statement remains current.

## Advisory exclusive-path partition (not leader approval)

Paths below are existing source unless described as a new deliverable. Prefix R = rust-core/src/; P = src/ai_memory/. All source inspection is shared/read-only. Python oracle inputs remain unchanged by default; shared file splits require explicit approval. Tests should have unique lane-specific filenames or separately approved existing test edits; do not mass-claim tests/.

| Lane | Proposed exclusive implementation / deliverable paths | Contract boundary |
|---|---|---|
| 01 | docs/migration-repo-audit.md | inventory only |
| 02 | new docs/migration-rust-anything.md | reproducible pinned tool; no production changes |
| 03 | new docs/migration-baseline-replay.md and separately named replay fixtures | synthetic Python oracle, preserve baseline |
| 04 | new docs/migration-architecture.md | ownership APIs, errors, shared wiring proposals |
| 05 | R/storage.rs, R/show.rs, R/catalog_views/, R/archive_status.rs, R/archive_state_witness.rs, R/isolated_service_read.rs | immutable snapshot/read contract to MCP/TUI |
| 06 | R/import_writer.rs and R/import_writer/ except lifecycle_codex_index.rs and local_lifecycle_hook.rs; R/import.rs, R/import_resume.rs, R/archive_clock.rs | single writer, authenticated receipt, crash semantics; collector callers need approval |
| 07 | R/init_archive.rs, R/backup_archive.rs, R/restore_archive.rs; R/bin/memory-rust-cli/portable_restore.rs, protected_backup.rs | writer contract; schema SQL shared with 06 |
| 08 | R/detector.rs, R/detector/ | span/entropy/negative contract to 09 |
| 09 | R/mask_migration.rs, R/mask_migration_rehearsal.rs; dedicated new privacy modules if approved | P/privacy.py has detector and masker in same file; keep reference frozen |
| 10 | R/partition.rs, R/render.rs, R/render/, R/structural_ids.rs, R/bin/memory-rust-cli/segment_plan.rs | exact bytes and stable IDs |
| 11 | R/codex_first_rollout.rs, R/codex_rollout_decode.rs, R/bin/memory-rust-codex-first.rs, R/import_writer/lifecycle_codex_index.rs | donor decoding vs writer; shared local lifecycle hook held |
| 12 | R/opencode_configured_local.rs, R/opencode_json_decode.rs, R/opencode_json_rollout.rs, R/opencode_sqlite_decode.rs, R/opencode_receipt_rehearsal.rs | donor parsing and writer contract |
| 13 | R/browser_capture_normalize.rs, R/native_discovery_envelope.rs, R/bin/memory-rust-native-discovery.rs and its subdirectory | protocol/registration, writer; P/native.py remains reference pending shared route approval |
| 14 | R/sync_batch.rs, R/sync_cleanup.rs, R/sync_decision.rs, R/sync_journal.rs, R/sync_queue.rs, R/sync_recovery.rs | durable queue, provider and privacy contracts |
| 15 | P/notebook.py reference, new dedicated Rust NotebookLM module(s) after architecture agreement | typed fakeable transport; no blanket SDK exception |
| 16 | R/bin/memory-rust-cli/docs_recovery.rs and docs_recovery.sql, new dedicated Docs module(s) after architecture agreement | separate provider facts from 14 state transitions; P/web_docs_* and P/publication.py shared reference |
| 17 | R/bin/memory-rust-cli/installed_command.rs only after leader approval; new CLI-specific dispatch modules after agreement | installed argv, errors, exit; no general fallback |
| 18 | R/mcp_*.rs, R/bin/memory-rust-mcp.rs | reader/provider contract; P/gateway.py reference |
| 19 | R/bin/memory-rust-terminal.rs and its subdirectory, R/terminal_*.rs, R/tui_progress.rs | ordinary editable PTY, cancellation, sync/provider contracts |
| 20 | new docs/migration-integration-evidence.md | integrated verification; packaging/CI by leader authorization only |

Reserved shared wiring: rust-core/Cargo.toml and Cargo.lock, rust-core/src/lib.rs, rust-core/src/bin/memory-rust-cli.rs, rust-core/src/bin/memory-rust-sync-clock.rs and its wire subdirectory (privacy, Docs, queue callers overlap), R/import_writer/local_lifecycle_hook.rs and CLI local_lifecycle_hook.rs, Python entrypoint/CLI/tui and common installers, schema SQL, pyproject.toml, hatch_build.py, hatch_metadata.py, scripts/build_linux_wheel.sh, config hooks, .github/workflows/checks.yml. P/store.py, P/collectors.py, P/privacy.py, P/publication.py, P/sync.py are cross-boundary reference code, not unilaterally editable. Browser extension vendor/hstry/extension/** is frozen. inventory-ffi and its ABI are shared sync/packaging boundaries. This partition is a proposal, not a claim on anyone else's files, and must be reconciled against other issue comments.

## Evidence and test design

Prior exact-baseline GitHub [Checks run 47673770873](https://github.com/yesunbileg/Memory/actions/runs/47673770873) returned success for:
- rust-core job 146158711876: cargo fmt/test locked; release build; Rust inventory FFI; synthetic parity; paired native and portable wheels; installed mem, CLI, MCP relay and lifecycle/collector checks; runtime staging.
- offline job 146158712096: Ruff, pytest, Node, synthetic Chromium/MV3; normal wheel and fresh-environment MCP.
- rust-msrv job 146158712210: Rust 1.85.0 check.

Source workflow: .github/workflows/checks.yml. Commands observed in workflow, NOT rerun by this lane:
```sh
cargo fmt --manifest-path rust-core/Cargo.toml --check
cargo test --locked --manifest-path rust-core/Cargo.toml
cargo build --locked --release --manifest-path rust-core/Cargo.toml
cargo test --locked --manifest-path rust-core/inventory-ffi/Cargo.toml
```
Job/step conclusions verified through Actions API. No raw logs downloaded and no test counts inferred. Baseline CI success is not evidence for all acceptance gates or this draft's new CI.

Proposed migration qualification (lanes 03/20, not executed):
1. Build both native and portable wheels at exact commit; install into distinct clean synthetic HOME environments, outside checkout. Keep portable oracle separate. Record binary hashes, argv, stdout/stderr/exit and logical SQLite state, not real data.
2. Inventory commands using cli.py parser, including nested runtime/catalog/migration/auto/connect/hook commands. Test valid/invalid args, absent archive, corrupt archive, protected/unbound/bound scope, WAL concurrency and uncertain commits. A matching error alone is not parity for a success case.
3. For each native command trace descendant process launches (including Python shims, shell wrappers, SDK children and nested CLI invocations); deny generic compatibility executable in a disposable fixture, with explicit separately justified adapter allowlist. Assert complete expected effects, not just no fallback. Native init/restore/backup should preserve current fail-closed behavior.
4. Exercise actual installed mem ordinary editable sessions through PTY (setup, chat, sync progress/cancel, terminal restoration), actual ai-memory mcp (initialize, tools/list, retrieval via fake provider, citations, cancellation, denied scopes), installed Native Messaging (framing, malformed and oversize, origin, discover/check/capture, idempotency and no duplicate writes), Codex/OC hooks.
5. Fake provider operation journal records no real network or writes, tests lost acknowledgement and ambiguous outcomes. Privacy tests fabricate values, assert masking before dispatch and fail-closed residual gate. Benchmarks compare equivalent 1k/100k/1M synthetic cases; raw p50/p95/CPU/peak RSS; separate provider waits.
6. Compare extension tree against pinned baseline; packaging and rollback rehearsal in disposable environments only.

## Handoff status

Static audit and document: complete. No implementation changed. No new execution or benchmark evidence produced. Full native CLI, mem, archive/writer, collector/host, ordinary bound MCP, privacy, sync, replay, provider exceptions and rollback/performance gates remain HOLD for acceptance; generic fallback gate has a concrete counterexample at baseline. Extension unchanged by this audit (documentation only), overall integration gate not yet assessed. Prior unpublished work and comprehensive runtime call tracing remain unresolved. No main or integration merge. Local report helper intentionally not called because the explicit new leader directive forbids it.
