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

## Rust read shell for a reviewed live service

A separate explicit startup route uses the existing authenticated isolated
reader socket instead of opening SQLite:

```sh
mem --isolated-socket /absolute/reviewed/socket --isolated-service-uid UID \
    --isolated-archive-id INSTANCE --chat-id CX-0123456789ABCDEF
```

Repeat `--chat-id` for up to 32 known archive IDs. The current service has
no read API to enumerate or search the entire archive, so the shell lists
only those approved IDs. Use arrows and Enter to read; Esc/q returns from
a transcript, then closes the list. Opening a chat again requests a fresh
owner-side projection. The Rust client checks socket/peer identity and
the archive instance, and rechecks the service's local-only status before
each selected read. These are separate read requests, not an atomic lease;
both are read-only. Neither raw archive access, Textual, capture, sync,
nor a fallback to a writable archive is involved. An unverified endpoint
is refused before any terminal input is consumed.

To use this reviewed scope as the default for bare `mem`, run the same
command with `--enroll-isolated-reader`. Enrollment verifies the service
without opening a transcript or changing the archive. Bare `mem` then
checks the saved socket, peer UID and archive instance before opening
only the chosen IDs. Unreachable or changed services fail closed; use
`mem --textual` to bypass this default or `mem --forget-isolated-reader`
to remove it. Other Mem commands keep their existing routing.

## Owner-enrolled native startup for an isolated backup

An owner can enroll a finished, local-only rollback-journal backup via
`mem --enroll-native-archive --db /absolute/path/archive.sqlite`. The archive
must be the only file in its owner-only read-only directory, have no active
provider binding, and fit the complete native browse bounds (at most 50
chats, 500 messages per chat, and 2,048 characters per message). Never make
a live archive read-only to meet this gate. The launcher does not change
archive permissions or content.

After enrollment, ordinary `mem --db` for the unchanged backup launches
Rust directly, without loading Textual or its event loop. The native shell
supports local archive/provider browsing, search, transcript paging and
help; remote actions are unavailable. A private receipt binds the exact
file identity and timestamps without storing the archive pathname.
Unenrolled or changed files, incompatible terminals, or unavailable native
helpers retain ordinary Textual startup before handling any keys. Use
`mem --textual --db …` to bypass, or `mem --forget-native-archive --db …`
to remove enrollment.

## Native archive search inside normal Mem

On a supported Linux terminal, `/chats` and `/archive [query]` can open the
Rust search dialog over the current provider-scoped result list. The Rust
popup groups unfiltered rows, matches using the same Unicode casefolding
and search fields, edits the query, and handles arrows, paging, mouse and
Enter/Escape. Bracketed paste is handled as text, not an Enter key. It sends
back only a validated row index, and the normal application opens the chat
and provider view. No separate archive IDs, transcript text or archive paths are sent to the
popup; existing searchable display metadata travels over a read-only
anonymous descriptor. Large scopes (more than 4,096 rows or 2 MiB), unsupported helpers/
terminals, mismatched Unicode table versions and busy UI conditions retain
the original Textual dialog. A
started native search never replays its input on failure.

## Native sync-monitor frame inside normal Mem

For a running local `/sync` job, Textual can request a complete Rust layout
plan for its monitor. Rust receives only sanitized phase and transfer
scalars, step states, and the display widths of private labels. It projects
step rows, job status and available controls. It keeps batch processing
and completion counts, confirmed payload bytes and measured average speed,
and NotebookLM indexing readiness as separate signals. The monitor never
uses proposed bytes as proof of upload; a zero timing sample can still
display confirmed bytes without a rate.

The active Python worker retains the archive, credentials, networking and
all effects of Cancel/Stop/Login. Textual owns both keyboard and mouse and
can hide the monitor without stopping a job. Rust frames are computed off
the UI thread and used only for a still-matching state. If a frame is not
ready or unsupported, the current complete Python frame remains visible.

## Native Help layout inside normal Mem

Ordinary `/help` sends the application’s command catalog and key legend
to the bundled Rust renderer, which lays out the complete grouped table
using terminal cell widths. The data is only public command descriptions;
no archive contents, settings or credentials are read. Textual keeps the
same dialog, scrolling, mouse handling and Esc/Enter/q behavior, without
suspending the terminal or handing over keystrokes. The current session
caches up to four rendered widths. Older or invalid native responses use
the existing renderer; `/help textual` selects it explicitly.

## Native provider-scope dialog inside normal Mem

On a supported Linux TTY with the bundled Rust helper, ordinary
`/provider` opens the Rust provider-scope dialog. Rust renders checked
rows and chat counts and handles arrows, Page Up/Down, Tab to toggle and
advance, Enter to apply, and Escape to cancel. Mouse hover and row clicks
also work. The result is only a validated list of selected row indices;
the existing application changes UI scope after the Rust dialog closes.
An interrupted dialog never applies a partial result or replays input.
If an active job needs the terminal or native launch is unavailable, the
existing Textual dialog opens instead. `/provider textual` forces that
dialog. The dialog does not write the archive or call a provider.

## Native full-screen reader inside normal Mem

After selecting a local archive chat in an ordinary provider view, use
`/reader` for the full-screen plain-text reader. On a supported Linux TTY,
Textual yields the terminal while Rust handles wrapping, paging, arrows,
Home/End, and Esc/q; closing it returns to the same provider screen. The
existing backend reads the whole current local transcript first. A read-only
anonymous descriptor carries the title, role labels and text without passing
archive paths or credentials to the renderer. No writes or provider requests
are allowed from this view. Older binaries, oversized transcripts and
unsupported terminals use the existing Textual reader before any native key
handling; a started session never replays input into another reader.
Regular Markdown/citation views and sync/write/auth controls remain Textual.

## Normal Mem provider screen state

The ordinary Textual provider screen can use the bundled Rust reducer for
up to 512 chats in one provider view. Rust computes chronology, visible rows
for All / Waiting / Done, totals, and citation/previous/default selection.
The bounded worker sees exact timestamp bits, completion flags and row
indices only. It does not see archive paths, titles, IDs, chat text or
credentials. Unsupported or invalid responses preserve the complete existing
Python view. Textual continues painting the screen and handling navigation,
authentication, writes, and sync.

## Normal Mem transcript projection

When the bundled terminal helper is installed on supported Linux, ordinary
Mem can load a non-citation transcript through a Rust read-only WAL
transaction. The Python reader keeps its existing archive connection open
and supplies the archive's current conversation revision. Rust verifies the
revision before returning ordered messages and applies the same control-text
normalization as Python. Unqualified paths, stale revisions, older schemas,
and responses over 500 rows or 512 KiB go through the complete existing
reader, never a clipped or merged result. Textual remains the interface, and
the citation, auth, write, and provider paths are unchanged.

## Opt-in Rust browser for a protected WAL archive

`scripts/mem --rust-archive --db /absolute/path/archive.sqlite` runs the
bundled Rust terminal on supported Linux when stdin and stdout are terminals.
It opens only an explicitly protected local Memory v3 WAL archive with
retained, initialized WAL and SHM sidecars. The directory and its database
files must meet the protected reader's ownership, identity and no-write
requirements. Do not change permissions on your working archive to use
this mode. Use ordinary `mem` for a writable archive, or use the standalone
`memory-rust-terminal --snapshot` with a completed backup.

The mode supports the newest 50 chats, provider lists, title/provider/project
search, and paged transcripts. Archive reads use short transactions and do
not hold a WAL read open while waiting for a command. Refresh a list to see a
new committed revision; cached selections cannot open messages from a
different revision. It has no provider login, sync, automatic scheduler,
publication, citations, or archive mutations. Normal `mem` still runs Textual.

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

## Native MCP for a reviewed local-only endpoint

On the Linux native-command wheel, an owner can configure the MCP client's
environment with the absolute reviewed socket path, service Unix UID and
the exact lowercase 32-character archive instance ID:

```text
command: ai-memory
args: [mcp]
env:
  AI_MEMORY_MCP_ISOLATED_ENDPOINT: /absolute/reviewed/socket
  AI_MEMORY_MCP_ISOLATED_SERVICE_UID: <non-root service UID>
  AI_MEMORY_MCP_ISOLATED_ARCHIVE_ID: <reviewed archive instance ID>
```

This is a separate authorization from TUI and browser enrollment. A full
profile is required; do not combine it with `--db` or other MCP routing flags.
A complete reviewed MCP profile takes precedence over an inherited
`AI_MEMORY_DB`; this local database setting is never consulted on that route.
Other commands may keep using `AI_MEMORY_DB`. Without these variables, ordinary `ai-memory mcp` retains its existing
gateway. An incomplete, unavailable or mismatched reviewed profile does not
fall through to that gateway or open a default database. Native startup
authenticates the service before using stdio, then repeats the live scoped
check on each valid tool call. The only tools are local status and the two
ordinary retrieval refusals. The service never receives a question, login
or credential. Revocation and later binding or unsupported archive mode
return a local-scope refusal in the same session; they do not silently
continue to claim the archive is unconfigured. The reviewed route accepts
omitted or explicit-null tool arguments like the SDK. Unknown tool names
receive a fixed `unknown_tool` result with no echoed name and no service
call. Neither rule changes the live scope check for a valid known tool.

## Configured tools: bounded native inventory classification

The ordinary SDK request path can use the existing package-local Rust scalar
inventory planner for warm `memory_ask` and `memory_status` after a fresh
mixed inventory with three to eight entries (exactly one explicitly
unready, all others ready). It does not preload this adapter on the first
inventory, never waits for library loading,
never reads the provider twice, and never caches the inventory itself.
MCP continues to recheck the live notebook binding before accepting
observations. The authoritative publication transaction applies the same
changes, and its Docs, trigger, version and other evidence guards still
govern admission. Only ordinal readiness facts enter the scalar ABI.
All-ready, one- and two-entry, larger, unavailable and unqualified scopes
retain the existing inventory path. This does not replace full status
aggregation. At each retrieval size from
1 to 8, the installed SDK used 200 warm requests per arm across five
sessions, with identical returned data and stored readiness; each first
call kept the old path. From sizes 3–8, warm retrieval median improved
1.4–2.5 ms and p95 improved 1.6–3.8 ms. The two-entry result had an
inconclusive end-to-end tail and was not promoted. Other mixed patterns
remain canonical: a smaller eight-entry, half-unready parity sample did
not qualify on p95. For status, a separate installed SDK matrix checked
sizes 3–8 (200 warm requests per arm and five fresh first calls per size).
Readiness/count outputs and stored state matched; no first call used
the ABI. Warm status median improved 1.7–2.3 ms and p95 improved
0.26–4.47 ms. The same-session identity-change test confirmed that an
in-flight inventory from the old binding cannot change local observations.

## Configured provider: typed native stdio experiment (not enabled)

The experimental Rust front end owns public JSON-RPC IDs, framing,
initialization, list/ping, and request/cancel correlation. A gated anonymous
socket carries only internal tool call/cancel tokens and existing application
outputs. Python still owns provider authentication, masking, live account and
receipt verification, and tool execution. The front end does not receive
provider credentials or forward question text outside the existing application
boundary. Tested cancellation unwinds the simulated provider before the Rust
cancellation acknowledgement; a later response cannot reuse that public ID
through a stale private token. A binding change during a pending fake query
withholds the old result.

The installed SDK differential checks cold ping/list, notification silence,
repeated/unknown protocol initialization, and all 13 SDK-known but
unimplemented request methods. Rust emits `-32601` for a valid unsupported
request and `-32602` for invalid parameters, using the installed SDK's
validation only for these cold unsupported methods; the private peer returns
a Boolean, not a client ID or JSON-RPC error. Malformed SDK validation
diagnostics (including those emitted to the root logger by the SDK session)
suppress their raw contents on the ordinary route as well.

Timing-only profiling on synthetic provider traffic found application work,
not output copying, dominated the sampled warm tail. Keep Python's canonical
application/receipt work. The prototype now uses one SDK JSON serialization
and borrows the bounded, JSON-validated result in Rust instead of building a
deep copy. Measured reply parsing p95 dropped from 0.054 ms to 0.008 ms, but
the optimized typed route still had a higher paired warm ask p95
(18.56 ms versus 15.96 ms for the ordinary SDK).

This is not the default configured route. The experimental transport bounds
each public input and ordinary private frame to 4 MiB, unlike the direct
SDK. A versioned private v2 handshake is required before consuming any
stdin. It
dispatches at most 32 tool calls and accepts up to 64 total. The 33rd
through 64th normally wait in a FIFO instead of immediately failing.
Retained public IDs and staged frames share a separate 8 MiB budget.
Excess admissible work gets explicit overload `-32000`; a malformed tool
request still gets `-32602` even when its queue is full. Native ping/list
and an independently bounded control
queue can progress while tool work is staged, with a four-control burst cap
to avoid starving eligible tools. A staged cancellation returns the canonical cancellation error without contacting the provider;
cancellation of a dispatched request waits for the private application's
acknowledgement. Client disconnect closes the session and discards
undispatched work without replay.

A public overlength line yields a generic protocol notice and is discarded
up to the next newline (at most a further 16 MiB). Healthy pending calls
and later frames keep their identities; if no delimiter is found within
that budget, the stream closes. Tool result JSON above the ordinary
private frame limit is streamed for that same request in 64 KiB chunks,
up to 16 MiB per result and 24 MiB retained payloads per side. This allows
ready sibling outputs between chunks. Rust validates the whole result
before emitting a single public JSON-RPC line. Cancellation before
emission drops that request's pending chunks. A result beyond either
budget gets a content-free `mcp_result_too_large` for its own request ID.
The private v2 streaming prototype now obtains the SDK result directly as
Pydantic JSON bytes rather than converting a full intermediate Unicode
string. Its fast path gathers the chunk header and a borrowed payload
slice into one nonblocking socket write. Backpressure copies only the
unfinished portion of the current 64 KiB chunk so later cancellation can
release the rest. Rust receives into the bounded result allocation and
rejects multi-line or malformed completed objects before any result bytes
reach stdout. It does not split an already-started public JSON-RPC line
or interleave another response into it. In the synthetic installed SDK
fixture with a 10.67 MB result, the byte/socket phase probe measured 26 ms
median private stream duration. The prior v2 Rust receiver spent about 9 ms
finishing validation. Public stdout
draining took hundreds of milliseconds: the SDK builds a complete
newline-terminated message and the next public emission cannot interrupt it.
A ready sibling can overtake the response during private collection, not
after public output starts. No client pipe settings are changed.
In a small rotating installed-wheel comparison (3 cold sessions, 15 warm
samples per route), large-response median/p95 in milliseconds was
1072/1856 direct, 1160/2065 prior v2, and 901/1172 revised v2. A simultaneous
small sibling was 1052/1840, 143/244, and 117/196, respectively. Ordinary
warm ask p95 was 24.7 direct versus 27.3 revised. These synthetic timings
do not qualify the bounded typed route as the configured default.
An absent or incompatible helper can fall back only before Rust reads input, while the private startup barrier is
closed. Switching after any byte or provider effect would risk losing
request IDs, duplicating a query, or breaking cancellation.

The installed SDK finished a held burst of 65 direct calls versus 64
admitted typed calls, with no duplicates or drops within either admitted
set. At the typed boundary the 65th call is explicitly refused; it does not
reach the application. Alternating 10 cold sessions and 120 warm calls
per route on a separate fake-provider workload found warm ask median/p95
13.36/20.54 ms direct and 12.02/19.04 ms typed, with a higher first-ask
median in typed mode (313.09 to 322.19 ms). Prior measurements showed warm
tails can regress. Keep direct Python SDK for ordinary configured or
unenrolled invocations. A newer installed fake-provider run (10 cold
sessions and 120 warm calls per route, tracing off) measured warm ask p95
18.56 ms direct versus 14.19 ms typed, but cold initialization p95 729.64
versus 851.81 ms. A separate 24-session cold phase trace measured the added
spawn and authenticated handshake alone at 2.12/4.29 ms median/p95;
common Python import and startup dominated. A same-session official SDK
fixture validates unbound refusal, a later committed fixture binding and exact
owned-source citation, then safe refusal after synthetic external unbinding.
It does not prove that a mutable archive can be treated as local-only at
startup. The ordinary unenrolled SDK remains the default.

Public integer request IDs now retain their signed decimal form without
machine-integer conversion. A direct installed SDK comparator accepted
IDs above `u64::MAX` and beyond `i64::MIN`, normalized numeric `-0` to `0`,
and established a 4,300-digit bound for this SDK. The typed route matches
these examples, ignores invalid request-ID forms and nonmatching cancel
targets as the SDK does, and correlates cancellation to the exact numeric
or string key without exposing it to the provider adapter. This closes
the tested ID mismatch, not general transport parity; its frame/queue
limits and observed latency tails still prevent default cutover.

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

## Rust command palette for normal Mem

Ctrl+P opens the native search and selection UI on supported Linux
terminals when no dialog or task is active. It searches the same command
registry as the portable menu and only returns a selected row index to
Mem. Mem still dispatches the selected existing command and owns every
account, sync and write action. Unsupported sessions keep the Textual
menu; a failed native interaction is not replayed.

## Ordinary Help owns its terminal loop in Rust

On supported Linux terminals, `/help` uses Rust to paint the full command
and shortcut registry, adjust layout on resize, scroll with keys or the
mouse wheel, and return on Escape, Enter, q or a click on the close label.
No archive or provider data enters this screen. During active jobs or
on unsupported terminals the original modal remains available;
`/help textual` also opens it explicitly.

## Ordinary local-only Flow map

When Mem has loaded a stable local archive with no provider binding or
active operation, `/flow` runs as a Rust screen. The screen receives
only total, syncable, and published chat counts. Rust owns layout, scroll,
focus, resizing, selection, and cancellation. An explicitly chosen action
returns only its fixed index to the original Mem dispatcher, and only if
the archive stamp is still unchanged. Provider-configured sessions,
unsupported terminals, and `/flow textual` keep the original flow canvas.

The same admission now applies to the normal `/connect` and `/status`
dialog before a provider is configured. Rust shows the cached local status,
including the existing local archive path already shown by Mem. Its two
actions return to the original create/attach forms; it does not probe,
authenticate, submit a form, or execute an operation. Queued keys from the
native dialog are dropped before a form is displayed. Use
`/connect textual` to bypass, and configured sessions keep Textual.

## Foreground manual Sync controls

For an admitted Linux terminal, ordinary `/sync` now opens a Rust
foreground monitor while Mem retains the asynchronous job. The monitor
receives only phase, aggregate batch counters, acknowledged bytes,
measured transfer time, and status flags over an inherited anonymous pipe.
It owns Tab/Enter, Ctrl+X, mouse stop/hide, scroll, and Escape/q. A native
stop request is applied only to the same running local job/worker and
archive generation/inode. Escape hides without stopping. Paste does not
trigger controls, and queued keys are cleared before resuming Mem.
Finished, failed, and cancelled job results return to the existing modal
so original details and authentication actions remain available. Retry
still requires a new explicit `/sync`. Automatic, external, and unsupported
sessions retain their existing behavior; `/sync textual` uses the original
controls.


The installed owner-enrolled main archive also handles `/dashboard`
(local committed counts), `/flow` (offline workflow), and `/connect` /
`/status` (offline connection status) in the same Rust command loop.
Enter or Back from these views resumes native browsing; `/archive`
and provider tabs retain their native routes. No publication status is
inferred and no provider or capture command is run. These views need
neither Textual nor a live or writable archive lease.

## Linux installed Mem ELF

A wheel built with `AI_MEMORY_BUILD_NATIVE_MEM=1` installs the Rust
terminal as `mem`; `mem-python` is its fixed sibling for unported routes.
On the exact enrolled `mem --db PATH` startup, Rust discovers the private
SHA-256-named receipt, validates its ownership and mode, checks the pinned
archive scope and rechecks the receipt before running the native browser
in the original process. The already-enrolled bare service reader likewise
reads its private receipt and authenticates the socket in Rust. These routes
do not start Python or import Textual. Missing snapshot enrollment, setup,
help, and writable/configured sessions retain the existing compatibility
entry point; that entry point does not retry the native admission decision.

## Explicit private writable-archive browser

`mem --local-browse --db /absolute/archive.sqlite` keeps input, search,
provider filters, and transcript rendering in the Rust main process. It
admits only the existing private, same-UID, provider-unbound WAL archive
with a valid instance, and uses the existing short committed-read owner
path. It does not keep a SQLite read transaction open while waiting for
input. This does not replace normal writable `mem --db` startup or start
network operations.

The sole compatibility screen is explicit `/help textual`. It runs the
existing portable Help in a restricted app with no backend, no archive
path, and no provider controls. The native process flushes queued input
around the handoff and rechecks the inode and archive instance before
resuming. Unsupported commands never transfer input to the compatibility
process. Use ordinary Mem separately for operations outside this scope.

## Reading citations

Ctrl+O and `/sources` use Rust to render, search, and select the cached
citation list on supported terminals. The chooser sees only the visible
labels and footers and returns a row index. Mem checks that the original
archive and citation list are unchanged, then passes the existing message
link to its normal verifier; the exact cited message is still highlighted.
A selected cached excerpt can also scroll in Rust without a network call.
It gets only the chosen excerpt and its stale marker. Unsupported or active
sessions keep the original route, and `/sources textual` bypasses both
native screens.

Configured `/connect` and `/status` now also use a Rust foreground
screen on admitted terminals. The existing Mem owner supplies only the
status lines it would display anyway, and its background work keeps
running. A selection names one fixed existing action (Login, Docs,
Check, or Flow) and its painted revision. Mem checks the current owner,
archive stamp, and visible details before dispatch, and drops queued
keys before opening any form. Already-active jobs/asks, unsupported
sessions, and `/connect textual` retain the original Textual dialog.
