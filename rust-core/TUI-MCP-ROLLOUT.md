# Rust UI/MCP migration gates

## Implemented here: presentation-only TUI projection

`tui_progress::render_progress` turns an already acquired worker/sidecar
telemetry object into the current Mongolian phase label and metric lines. It
does not read the sidecar, parse a request stream, talk to the archive, start
sync, or replace Textual. Batch service progress is not upload percentage;
measured rates represent acknowledged application payload only. Upload and
indexing remain distinct phases. Unknown or malformed metrics never create an
ETA, speed or percentage. A segment token must match the generated ASCII
`SEG-` plus 3–19 digit form; malformed or arbitrary text is not displayed.

The integration test exercises Python `mem.py` projection goldens from the
migration base (phase, compact labels, batch limits, readiness, no ACK, both
provider samples, skipped rates and fractional rounding), plus a separate
malformed/untrusted input case. The implementation does not introduce a second
runtime or new CLI command.

## Next TUI gates

1. Keep the Python adapter and launcher as defaults. Compare a second
   projection privately before any opt-in rollout. Test true Textual at
   140×42, 54×24 and 40×22; verify cancel, narrow dialogs, read-only NotebookLM,
   Docs sign-in hold, auto preference, counts, archive busy vs missing, and
   replacement/in-flight invalidation. Sources: `tests/test_tui_sync_progress.py`,
   `test_tui_archive_replacement.py`, `test_tui_google_audit.py`,
   `test_tui_status_meaning.py`, `test_audit_tui_regressions.py`,
   `test_mem_backend.py`, and `scripts/audit_tui.py`.
2. Separate a chronological reader from label rendering and the global
   inventory. A first page cannot stand in for complete account/provider
   counts, real search, selection by ID, or citation jumps. Keep all those
   working before replacing the Python projection; paginate or virtualize the
   widget list independently. A lower SQLite latency does not measure widget
   paint; benchmark both.
3. If migrating the worker transport, preserve one stdout JSON progress event
   per line, final JSON and exit classification, stdin-only sensitive inputs,
   nonzero partial/failure shape, line caps, cancellation grace plus child
   reaping, and lock-bound sidecar semantics. Keep external scheduler,
   native-messaging contracts, and publication policy unchanged. Test offline
   with a real child, not only a DTO, before connecting it to Textual.
4. Keep rollback a feature selection change while the work is read-only.
   Never mask corrupt/locked/protocol failures as success by silently switching
   backends, and never retry an unconfirmed external mutation through a
   second implementation.

## Implemented here: pure MCP input validation

`mcp_input::validate` accepts the three existing tool names and validates a
normalized JSON object before handing borrowed text to a hypothetical caller.
It preserves whitespace in admitted questions, counts Unicode code points
(not bytes), checks the separate framed topic limit, and returns fixed Python
error codes/messages without echoing values. It is not an MCP client or server
and does not read or generate protocol frames.

## MCP work still required

1. Freeze current `memory_status`, `memory_ask`, and
   `memory_ask_all_goals_requirements` names, JSON schemas, strict input shape,
   `isError` and structured content, lifecycle, and JSON-RPC framing. Keep
   stdout protocol-only and don’t echo invalid question content, tokens,
   storage paths or a provider exception to logs. Run the existing official
   SDK client against a real isolated stdio process
   (`tests/test_mcp_cli.py`; see also `test_gateway.py`).
2. Keep Python's NotebookLM adapter and privacy/receipt policy as the reference.
   MCP status may observe/reconcile remote inventory; it is not the CLI's
   offline `status`. Never implement an unfiltered ask fallback. Differential
   tests must cover frozen/rechecked source scope, missing or foreign
   citations with withheld answers, stale source-level references,
   authorization masking, and exact verified message IDs after archive
   revisions. Use synthetic providers only.
3. Put transport behind an opt-in offline parity gate first. Before switching
   defaults, test setup and fallback from an outside working directory on
   supported platforms and both package paths: the Python wheel installs
   `ai-memory`, whereas source checkout `scripts/mem` launches Textual with
   uv. Keep native registration, browser extension, live authentication,
   Google publisher, and automatic schedules on the existing paths until
   separately verified. No second writer or schema migration is needed here.
