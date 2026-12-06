# Rust migration — Integration wave results (2026-12-06)

Branch: `arena/fb04cc0e-memory`. This records the integration wave from
`docs/superpowers/plans/2026-12-05-memory-rust-first.md`: formatting, the full
Rust and Python suites, real SDK and PTY tests, the Rust MSRV, and the existing
browser regression tests, with actual pass/skip counts and the production
routes that are still Python.

## Toolchain used (reproducible)

- `rustc 1.99.0` / `cargo 1.99.0` / `rustfmt 1.10.0` assembled in
  `/home/user/rust-prefix` (npm `@toolchain-bin/*` builds; `rustup`/crates.io
  are unreachable from this sandbox).
- All 41 Cargo.lock crates vendored in `/home/user/cargo-vendor` with source
  replacement (`/home/user/.cargo/config.toml`); builds are `--locked --offline`.
- CPython **3.12.16 built from source** at `/home/user/python312` (required by
  the production `sys.version_info[:2] == (3, 12)` gates), with `.venv`
  rebuilt via `uv sync --frozen`. Static libsqlite3 3.49.1 amalgamation;
  OpenSSL 3.0.20 matches the system runtime libs.
- `source /home/user/ci_env.sh` puts both toolchains on PATH and sets every
  `AI_MEMORY_RUST_*_TEST_BIN` / `MEMORY_RUST_*_TEST_BINARY` /
  `MEMORY_RUST_INVENTORY_FFI_TEST_LIB` exactly as `.github/workflows/checks.yml`.
- Node v22.22.3 (wanted 24) runs the browser suite.

## Results

| Suite | Command | Result |
| --- | --- | --- |
| Rust formatting | `cargo fmt --check` | clean |
| Rust tests (debug) | `cargo test --locked --offline` | **332 passed, 0 failed** (+~28 environment-gated ignored) |
| Rust release + probes | `cargo build --release` + `cargo test --release` | passed |
| FFI crate | `cargo test` in `rust-core/inventory-ffi` | **9 passed** |
| Python suite | `.venv/bin/python -m pytest -q` (with CI env) | **1931 passed, 1 failed, 102 skipped** (2034 total; repeated full runs also produced 1930/2/102) |
| Real SDK / PTY tests | included in the Python suite (real Rust binaries via `AI_MEMORY_RUST_*_TEST_BIN`, real PTY TUI drives) | passed |
| Browser regressions | `node --test vendor/hstry/extension/test/*.js` | **209 passed, 0 failed** |
| Rust MSRV | declared `rust-version = "1.85"` (edition 2024) in both crates | **not runnable here** — only rustc 1.99 is available and rustup/toolchain downloads are blocked; CI must run the 1.85 toolchain job |

Python ruff (`ruff check` + `ruff format --check`) is clean.

### Phase 0 verification (catalog benchmark)

`python scripts/benchmark_rust_catalog.py --rust-binary
rust-core/target/release/memory-rust-catalog --chats 10000 --repetitions 25`
on a synthetic local archive (10,000 conversations / 100,000 messages,
85.3 MB snapshot; fresh subprocess per repetition, warm filesystem):

| Side | p50 | p95 |
| --- | --- | --- |
| Python (lean interpreter) | 24.30 ms | 25.61 ms |
| Rust (`memory-rust-catalog`) | **4.53 ms** | **5.14 ms** |

All six counters matched exactly (`schema_version=3`,
`conversations=10000`, `messages=100000`, `active_segments=0`,
`mapped_sources=0`, `pending_jobs=0`). Fixture generation 11.78 s; detached
snapshot (backup) cost 242.7 ms. Environment: CPython 3.12.16, sqlite
3.49.1, x86_64.

### Python failures are environment artifacts (evidence)

Across repeated full runs the only failures observed are the two below; both
reproduce kernel/filesystem behaviors of this sandbox rather than product
bugs, and no test or product code was changed. The ctime test is intermittent
(passed in the final full run, failed in others); the WAL test failed in every
full-suite context but is timing-sensitive by construction.

1. `test_rust_sync_advisory::test_snapshot_change_is_not_reported_as_stable_facts`
   (intermittent) — the snapshot stability check hashes mode bits and inode
   stamps; the test relies on `chmod` bumping `st_ctime_ns`, but this sandbox's
   filesystem never updates `st_ctime_ns`/`st_mtime_ns` on chmod
   (probe-verified repeatedly: `chmod` then `stat` shows identical stamps).
   The assertion therefore cannot reliably observe the mode-bit change it
   documents. Nondeterministic in isolation (passed/failed/passed across
   identical runs).

2. `test_archive_writer_admission::test_cli_preserves_old_archive_and_only_wal_changes_force_reconciliation`
   — the assertion holds only while the build subprocess's SQLite close cannot
   checkpoint the WAL into the main database. SQLite checkpoints on close iff
   it can take the main-file EXCLUSIVE byte-range lock ("ordinary rollback-mode
   locking"; see `sqlite3WalClose` in any amalgamation). Isolated evidence:
   - The build's writes do land in the WAL during the run (main file unchanged,
     `-wal` grows to ~12 KB), so the product's write path is correct.
   - The mutation appears exactly at the subprocess's connection close, when
     SQLite checkpointed and deleted the WAL.
   - POSIX byte-range lock primitives behave correctly in isolation (shared
     blocks exclusive, conversions denied, unlock does not clear other
     processes' locks), and the parent connection's SHARED lock
     (`0x40000002..0x40000201`) is stable across 4 s of idle polling.
   - Yet in full two-process SQLite scenarios the close-time EXCLUSIVE
     acquisition succeeds inconsistently (identical runs differ: the parent's
     shared-range lock observed present in one run and gone mid-run in
     another; cursor lifetime/GC changes the outcome). This is a
     cross-process lock-scoping inconsistency of the sandbox kernel/fs, not a
     code defect.
   - The test passed 3/3 in earlier exploration only on a run where the
     parent's lock survived; it is inherently sensitive to checkpoint timing.

Recorded, not worked around: per the standing rule, tests are not modified to
obtain green runs. Both should be re-verified on the project's real CI
hardware.

### Skip census (102)

The 102 skips are integration gates that require artifacts this sandbox cannot
build or host, not lost coverage. Exact breakdown from `pytest -rs`:

- **Installed-wheel artifacts (68)** — `tests/test_installed_mem_wheel.py` (47),
  `tests/test_installed_native_command.py` (18),
  `tests/test_mem_launcher.py` (1), `tests/test_bundled_archive_commands.py` (1),
  `tests/test_rust_live_sync_clock.py` (1): require `AI_MEMORY_INSTALLED_MEM_BIN`
  / `AI_MEMORY_NATIVE_ONLY_MEM_BIN` / `AI_MEMORY_BASE_ONLY_MEM_BIN` pointing at
  `mem` binaries from an installed native Linux wheel build.
- **Bundled sync clock parity (34)** — `tests/test_bundled_residual_proof.py`
  (29), `tests/test_bundled_batch_mask_shapes.py`,
  `tests/test_bundled_bearer_guard.py`, `tests/test_bundled_provider_cookie_batch.py`,
  `tests/test_bundled_simple_password_guard.py`,
  `tests/test_outbound_mask_replay.py`: require the real bundled sync clock to
  be built and supplied.

## Production routes that are still Python

Per the Port map in `docs/rust-whole-app-migration.md`, verified against the
current tree:

- **CLI / runtime**: the installed Linux wheel launches a Rust-first
  `ai-memory` executable; commands outside the qualified set still exec the
  Python compatibility companion (`src/ai_memory` package, `mem.py` /
  `mem_backend.py` / `mem_flow.py` Textual TUI). Ordinary collect/setup and
  the full command/output contracts still need the companion.
- **Archive / privacy**: the authenticated Rust WAL writer covers the unbound
  scope (two-UID guest tests); canonical active/bound archives still route the
  owner path through Python (`store.py` + `archive_writer_admission.py`), with
  residual masking boundaries documented.
- **Sync / providers**: Rust owns queue/dispatch, pre-body registration,
  readiness linkage and cleanup; the remaining durable state machine and
  provider writes remain behind Python.
- **MCP**: isolated local service is native stdio; the normal SDK keeps the
  Python provider transport and mutable binding lifecycle (Rust workers for
  status/citation proof).
- **TUI**: Rust owns admitted transcript reads, picker and progress views; the
  ordinary editable session is still Textual/Python.
- **Browser / native bridge**: Rust Native Messaging handles reads and
  qualified writes; production writer ownership for existing active/bound
  archives is not yet cut over.

The Python side (104 modules) is now largely a route layer over Rust engines
(catalog, sync clock/queue/journal/recovery, detector, masking, import writer,
MCP workers, TUI progress — `rust-core/`, `memory-rust-catalog` 150 files,
~43.6 KLOC) reached through FFI (`memory_rust_inventory`) and the native
binaries wired in `checks.yml`.

## Remaining lift gates (unchanged)

The "Required for lift" column of the Port map remains authoritative:
eliminate the general CLI companion fallback; make the authenticated owner
ordinary for canonical archives with residual masking resolved in Rust; move
the remaining durable sync state machine behind the archive owner; verify the
native normal MCP for bound workflows; verify the ordinary native TUI for all
workflows; verify production browser-writer ownership. The final "Rust
Anything" lift requires zero general fallbacks plus all supported commands and
required host adapters passing their replay suites.
