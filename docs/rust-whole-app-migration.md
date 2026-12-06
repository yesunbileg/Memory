# Memory: whole-application Rust migration

Goal: the installed application starts in Rust and implements the supported
commands, archive, sync control, MCP and TUI without Python as a general
fallback. Keep a thin non-Rust adapter only where a required runtime or host
API cannot execute Rust directly. A slower native experiment is a measurement,
not by itself evidence that a non-Rust implementation must remain.

## Baseline and equivalence

- Memory reference: `63fa1a72855ad642a73ff4fa34e6909149ee6bb1`.
- [Rust Anything 5.1.1](https://github.com/erkamyaman/rust-anything/tree/055a7742820991a751a5f41beac31d8e59716dac)
  is a development verifier, not installed by Memory. Pinned
  `analyze . --whole-app --lang python --json` identified 75 Python source
  files, 26 entry points and eight analysis units. Its inferred app shape
  omitted host/runtime constraints; the boundary inventory below is the
  release checklist, not the analyzer's readiness score.
- Record the original, replay Rust and check exit codes, stdout/stderr,
  archive receipts, side effects and documented refusals. Use synthetic
  fixtures, local stand-ins and disposable archives. Don't record a signed-in
  session or put real conversations in a replay corpus.
- Keep public CLI flags, archive identity, order, masked output and MCP tool
  contracts. Benchmarks separate provider waits and local work. Never
  expose unredacted data or retry an ambiguous cloud write to pass replay.
- The first CLI replay used `app record` and `app replay` on empty,
  Dot-only, mixed-history and missing archives. Native output, errors and exit
  matched all four. Python's writable open changes pager header bytes on an
  untouched closed snapshot; the Rust reader intentionally leaves that file
  unchanged. The controlled oracle runs Python on disposable copies and
  verifies unchanged logical rows before comparing responses. The raw
  side-effect mismatch is not hidden or claimed as byte parity.
- Treat a capture where the runner didn't start as a failure, even if both
  attempts produce the same error. The verifier's `same_failure` must be
  empty, the expected cases must run, and replays must have no misses.

## Port map

| Boundary | Evidence today | Required for lift |
| --- | --- | --- |
| CLI / runtime | Pinned Rust `show` and local `status` for qualified archives, including NotebookLM-bound archives with no mappings or Docs. The old runtime declines the new capability without opening the archive. | Native ordinary CLI entry and parity on remaining commands and installations; enumerate and eliminate every fallback. |
| Archive / privacy | Detached writer, mask migration and typed state witness on synthetic copies. | One authenticated writer for all routes; deny legacy access, prove crash recovery, durable acknowledgements and rollback before switching any live writer. |
| Sync / providers | Local Rust clock and the bundled native predecessor cleanup decision: verified with 105 fake-provider effect cases. Python still executes the live sync state machine and transport effects. | Rust owns queue, readiness, retries, recovery and retirement; compare fake provider effects before any separately authorized real-provider qualification. Preserve unknown outcomes without replay. |
| MCP | Rust snapshot tools and offline stdio protocol replay. | Ordinary live endpoint and NotebookLM adapter parity, including citations, ready sources, privacy and bounded errors. |
| TUI | Rust terminal prototype and selected native progress. | Native normal launcher with archive/profile controls, sync commands, cancellations and progress in narrow and wide PTYs. |
| Browser / native bridge | Existing browser extension and local installer stay in use. | Move feasible logic and native host to Rust. Leave only the required [thin Chromium bridge](rust-browser-boundary.md), not archive policy, in JS. |

The packaged wheel probes both the original Rust clock protocol and the
cleanup plan protocol before accepting that binary. A portable install
without the helper temporarily keeps the Python compatibility decision.
A malformed reply from an installed helper is a hold, not permission to
delete or retry through the compatibility path.

A module's tests passing is not the whole app passing. The final Rust Anything
lift requires zero general fallbacks plus all supported commands and required
host adapters passing their replay suites. No archive takeover is implied by
a read-only status port.
