# Memory Rust-first migration

**Status:** Design draft for review. Baseline: `b8fe496`. No active archive migration, dependency change, or production switch is implied by this document.

## Current evidence and recommendation

On synthetic archives of 100 conversations / 1,000 messages and 10,000 / 100,000, the initial Python baseline measured median raw SQLite counts at approximately 0.20 / 1.86 ms and 10-message reads at 0.24 / 0.24 ms. The warm **full** TUI snapshot grew from approximately 2 to 99 ms; new-process full snapshot median was approximately 137 / 241 ms. The standalone Python counts command on matched detached archives took about 26.25 / 28.93 ms median and 35.97 / 35.32 ms p95 over 25 repetitions. Profiling attributed about 85% of the large warm snapshot to `_chats`, including preview formatting and timestamps; raw SQL counts were not the bottleneck. Rust raw counts cannot be compared to the full Python snapshot. Separately, Textual mounted already-loaded rows in a median 0.57s for 250 rows and 1.94s for 1,000 at 140×42 (three runs, variable at 1,000); SQLite and network were not timed. Benchmark actual paging/rendering and like-for-like operations, not counts vs full UI.

A sidecar probe confirmed ordinary read-only open created `-wal` and `-shm` on a copied WAL-header archive without them. Opening a live WAL database in immutable mode saw one row while a normal reader saw two. Neither behavior is safe for a transparent reader switch.

### Matched catalog benchmark

The optional release Rust binary and the minimal Python count program read
the same detached snapshot and returned the same six values on every run.
25 alternating process starts per runtime, on the cloud Linux x86-64 test
host; snapshot creation is not included in the timed process calls.

| Synthetic archive | Python p50 / p95 (ms) | Rust p50 / p95 (ms) |
| --- | ---: | ---: |
| 100 chats, 1,000 messages | 21.455 / 30.287 | 1.895 / 2.394 |
| 10,000 chats, 100,000 messages | 23.340 / 36.866 | 4.152 / 9.295 |

Reproduce with `python scripts/benchmark_rust_catalog.py --rust-binary rust-core/target/release/memory-rust-catalog --chats 10000 --repetitions 25`.
This measures a standalone count invocation. Creating a fresh detached
backup, rendering the TUI, and syncing with Google are separate costs; do not
substitute this result for an end-to-end speedup or use it to justify backups
on every live UI refresh.

## Outcome

Make Memory's local archive fast and predictable while preserving exact chat text, source identities, backup safety, and working Google integrations. Rust is the end-state default for all feasible Memory components. Phase 0 is evidence only, not a forever Python default. Existing behavior, data durability and security gate each cutover; no daemon is added and NotebookLM remains the AI retrieval engine. Deterministic indexed local search is a separate capability.

Today SQLite owns source history and operational state, Python owns transactions and publication policy, and the vendored JS/TypeScript owns provider capture and collectors. `store.py`, `revisions.py`, and `archive_files.py` are the persistence oracle. `mem_backend.py` projects local state for the TUI. `gateway.py`, `publication.py`, and `sync.py` combine checked local data with NotebookLM and Google Docs. They are not equivalent to four SQLite counts.

## Approaches

| Approach | Benefit | Cost / decision |
| --- | --- | --- |
| Improve Python/SQLite in place | Lowest complexity; indexed SQL and eliminating unnecessary scans/process starts may solve latency | Useful interim benchmark/control, not the requested end state |
| Move local responsibilities to Rust incrementally | Move every feasible subsystem while keeping a short rollback and one migration authority | Recommended. Read-only first; pilot one writer only after stronger gates |
| Full Rust rewrite | One implementation language for the application's core | Reject the big-bang method, not Rust end-state coverage |

## Phase 0: optional implemented probe, not the production interface

The experimental rust-core crate builds memory-rust-catalog --snapshot PATH and prints schema_version, conversations, messages, active_segments, mapped_sources and pending_jobs as JSON. The optional `--list` mode returns a versioned, bounded, ID-ordered page of local metadata, with no titles, accounts or message text; it does not implement chronological TUI sorting, show, search, a live bridge, public status or publication readiness. Input must be a closed, private detached Python portable schema-3 backup; the SQLite rollback-format header alone does not prove inactivity. Reject WAL/shm/journal sidecars and incompatible input before immutable open. Do not connect to a live archive, touch credentials, migrate, write or switch existing entrypoints. A later typed local read bridge is a proposal. Prove live WAL visibility, one transaction per snapshot and a no-unintended-side-effects read policy before any live integration.

## Rust end-state ownership and exceptions

| Surface | Rust end state and present boundary |
| --- | --- |
| Local SQLite | Rust queries, writes, revisions, migrations, locking and backup/restore; Python remains sole current writer/migrator until explicit single-owner handoff and verified recovery. Never dual-write |
| Import and search | Rust packet validation, normalization, ordering, dedup, checkpoints and deterministic indexed search. Migrate each vendored JS/TS parser after format/fixture parity; keep it only where a feasible equivalent is absent |
| Policy | Rust rendering, segmentation, masking, publication eligibility, source ownership and verified citation policy; preserve exact text and fail closed |
| Public CLI and MCP | Rust command runner and real MCP stdio with identical flags, envelopes, exit codes and verified citations; maintain compatibility launchers during cutover |
| Native host / CLI bridge | Rust native binary framing, archive pairing, receipts and hook bridge after store/ingest parity. Chromium JavaScript extension remains separate by browser execution requirements |
| Sync orchestration | Rust locking, durable jobs, readiness, retries, cleanup and automatic wake policy; preserve Google service semantics. Keep thin Python provider/auth transport only where a supported Rust equivalent is missing. No duplicate schedulers or cleanup plans |
| Browser/DOM | Chromium extension and JS/TS Playwright/DOM code remain in their native runtime where browser-side behavior requires it; Rust can own local IPC and orchestration |
| TUI | Rust target when feasible. Optimize paging now; prototype native console/TUI after local/CLI interfaces stabilize, then compare keyboard, accessibility, setup, cancellation and first paint. Textual is a transitional compatibility default, not a permanent decision |

Allow another language only for functionality without a viable Rust equivalent, or when the same workload reliably tests worse in Rust. Record each exception with reason, tested versions, ownership interface and a re-evaluation trigger (e.g. Rust SDK enables supported browser auth, a parser fixture passes, or a new Rust release changes benchmark results). Equivalent performance is not a reason to keep Python. Keep credentials and browser profiles outside artifacts/logs; pin dependencies and verify target OS/libc/architecture packaging before distribution. Python is not grandfathered.

## Acceptance and rollback

1. **Parity.** On identical synthetic fixtures, compare nested JSON values against the Python oracle, including stable order, IDs, snapshot conflicts, missing fields, errors and status counts. Include archives with a read snapshot concurrent with commits, existing WAL sidecars, database busy, old/new schemas, malformed archive, and invalid conversation ID. No silent downgrade. Compare pre/post SQLite changes and workspace creation; test that opening a missing path creates nothing. Existing Python, extension and real stdio MCP contract suites still pass offline.
2. **Performance.** Measure baseline Python, optimized Python/SQL if applicable, Rust in-process query cost and actual new-process Rust/Python calls. Fix synthetic corpus and journal state; capture small and 100k-message-scale cases, p50/p95 wall time, cold/warm separately, process startup, and peak RSS. Keep raw metrics plus commit, versions/machine and sample counts. Only claim materially faster UX if the equivalent large operation is at least 30% and 50 ms faster at p95; count-only speed gives no UI/sync claim. Cutover requires like-for-like reliability and no sustained >10% small-path p95 regression. Equal performance does not block feasible Rust adoption. Investigate measured regressions and record temporary exceptions explicitly.
3. **Rollback.** Off by default; disable the switch or remove the binary and return immediately to the existing Python path with the same archive, no database rewrite and no background process. Exercise the fallback on a fresh install and unchanged archives. Never open a newer unknown schema via a fallback that might write to it.
4. **Future write gate.** Before migrating writes, prove duplicate ingest, tied-edit alternate retention plus safe new turns, packet atomicity and crash/restart, message ordering and monotonic revisions, immutable outbound hashes, absence of premature receipts, lock/concurrency semantics, unchanged original restore input, and disconnected restore with no inherited remote ownership. Intentionally interrupt each apply/commit edge and byte/semantic-check backup recovery. Verify switch-back on a representative portable copy before any default or real workflow goes over.

## Rollout decision

Move one component at a time toward Rust. Pause only the affected cutover when a compatibility, recovery, functionality or performance gate fails. Phase 0 remains detached and opt-in; no production default changes without independent evidence. Delete superseded runtimes only after compatibility and rollback are demonstrated.
