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
| CLI / runtime | The regular Linux x86-64 artifact installs a Rust first executable. Qualified new initialization, ordinary owner-private WAL status/show/auto status, locked backup and closed-v3 restore with validated pending recovery snapshots, and read-only Docs recovery diagnostics work without the compatibility script. | Eliminate the general companion fallback; verify ordinary collect, setup and all retained command/output contracts from an installed build. |
| Archive / privacy | Portable provisioning and authenticated Rust WAL writer passed real two-UID guest tests for the supported unbound scope. Native bounded render and masking paths preserve original message and snapshot bytes in differential replay. | Make the authenticated owner ordinary for canonical active/bound archives, including alias, lifecycle, migration, rollback and crash semantics; complete residual masking in Rust or document a proved required boundary. |
| Sync / providers | Normal private WAL integration uses native queue/dispatch, pre-body registration, verified readiness linkage, final cleanup and selected Docs reconciliation writes. Fake-provider recovery checks duplicate effects and uncertain results. | Move remaining durable state machine and writes to Rust behind the archive owner; qualify the necessary provider interfaces and verify actual user-scoped behavior before cutover. |
| MCP | Reviewed isolated local service uses native stdio with authenticated per-call scope checks. The normal SDK uses reusable Rust workers for qualified local status and citation proof; it retains the provider transport and mutable binding lifecycle. | Verify a native normal MCP endpoint for bound provider workflows, cancellation, citations, and performance. A slower experimental relay stays off. |
| TUI | Installed mem uses Rust for admitted transcript reads, picker and progress views. A deliberately enrolled read-only or isolated reader can run the Rust shell without Textual. Textual still owns the normal editable session. | Verify the ordinary native UI for the complete set of profile, archive, sync, telemetry and cancellation workflows, not just protected/read-only screens. |
| Browser / native bridge | Reviewed enrollment can start Rust Native Messaging for reads and qualified stable-ID Dot, ChatGPT and Claude writes. The isolated writer has authenticated two-UID coverage; existing installations are not replaced. | Verify production writer ownership for existing active/bound archives and compatible default host enrollment. Keep ambiguous producer identities out of the direct write route. |

The packaged wheel probes the Rust clock and decision protocols before accepting that binary. A portable install
without the helper temporarily keeps the Python compatibility decision.
A malformed reply from an installed helper is a hold, not permission to
delete or retry through the compatibility path.

A module's tests passing is not the whole app passing. The final Rust Anything
lift requires zero general fallbacks plus all supported commands and required
host adapters passing their replay suites. No archive takeover is implied by
a read-only status port.

### Runtime boundary checks

A Linux x86-64 native-command wheel installs `ai-memory` as a Rust executable,
not as a Python console script. Qualified protected archive reads are handled
without starting Python. Commands still requiring compatibility exec the
package's sibling script; they do not search PATH. Building the portable wheel
does not change its Python entry point.

On a native wheel, ordinary local status, conversation reads, backup copies,
staged restore disconnection, bounded outbound formatting and membership
planning use the admitted Rust readers and mutators. SQLite admission, shape
limits, and fail-closed receipts are part of the path; an installed helper is
not sufficient evidence of whole-app parity.

The ordinary collection command also uses the packaged Rust writer for
qualified private Codex and OpenCode first imports or strict suffixes and
exact receipts. Explicit local imports in configured archives also qualify
when automatic publication is off and no provider/publication state exists.
Active provider-bound archives, ambiguous identity aliases, and unsupported
source layouts do not use that writer. The collector must verify source dependencies before and after staging a write; an unknown commit is
not permission to replay with the compatibility writer.

The normal CLI can report pending Docs recovery from a coherent owner-private
archive without contacting a provider. The separate masking migration preview
reads only a caller-specified private closed backup and never opens the live
archive. It does not move snapshots, grant upload permission, or prove remote
state. The policy-4 apply rehearsal remains isolated in test code.

An eligible first local lifecycle hook capture uses the Rust archive writer.
The supported lanes are canonical explicit Codex Stop transcripts and approved
closed, single-session OpenCode idle SQLite donors on the private default
archive. Legacy layouts and publishing-enabled archives are not assumed safe;
they follow existing handling before any native write is selected.

The enrolled browser writer requires an explicitly reviewed distinct-UID
service; there is no silent migration or fallback after an uncertain write.
A disposable dual-UID guest verifies origin denial, discovery, identity, an
idempotent capture and exact rows through an enrolled launcher. It is not an
in-place upgrade of a user's live archive. Textual and the Python provider
integration remain while their Rust replacements are incomplete or do not meet
the ordinary execution and performance gates.

The native executable initializes a new, qualified empty archive without the
compatibility script, publishing a private, complete SQLite schema without
overwriting another initializer. Existing databases and migrations still
follow their admitted compatibility path.

A reviewed service can be enrolled through the ordinary connection command:
```sh
ai-memory connect --reviewed-isolated-writer \
  --isolated-socket /absolute/socket \
  --isolated-service-uid SERVICE_UID --isolated-archive-id ARCHIVE_ID \
  --extension-id EXTENSION_ID --browser chromium
```
No service is installed by enrollment. It preserves other browser hosts.
An enrolled endpoint can be read without a direct SQLite file handle:
```sh
ai-memory --isolated-socket /absolute/socket \
  --isolated-service-uid SERVICE_UID --isolated-archive-id ARCHIVE_ID status
```
Replace the last argument with `show CHAT_ID` to read a complete conversation.
Endpoint authentication or response failure never tries a different archive.
