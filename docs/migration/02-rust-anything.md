# Lane 02 — Rust Anything reproducibility and lift scaffold

Status: **HOLD (execution unverified)**. This lane is a verifier/tooling audit,
not a port, launcher, runtime admission change or claim that Memory is native.

## Pins and verified source

- Memory: [bf23e61d4b2d472866daa73f2adb9610afd74250](https://github.com/yesunbileg/Memory/commit/bf23e61d4b2d472866daa73f2adb9610afd74250).
- Rust Anything: [055a7742820991a751a5f41beac31d8e59716dac](https://github.com/erkamyaman/rust-anything/commit/055a7742820991a751a5f41beac31d8e59716dac).
  The pinned [manifest](https://github.com/erkamyaman/rust-anything/blob/055a7742820991a751a5f41beac31d8e59716dac/Cargo.toml)
  declares version 5.1.1, edition 2024 and rust-version 1.97.
- [Pinned CLI definitions and JSON dispatch](https://github.com/erkamyaman/rust-anything/blob/055a7742820991a751a5f41beac31d8e59716dac/src/main.rs),
  [record/replay schemas](https://github.com/erkamyaman/rust-anything/blob/055a7742820991a751a5f41beac31d8e59716dac/src/app.rs),
  [whole-app skill](https://github.com/erkamyaman/rust-anything/blob/055a7742820991a751a5f41beac31d8e59716dac/skills/rust-anything/whole-app.md)
  and [unit skill](https://github.com/erkamyaman/rust-anything/blob/055a7742820991a751a5f41beac31d8e59716dac/skills/rust-anything/SKILL.md)
  were read via GitHub. Syntax and reported JSON fields are statically verified,
  not executable help receipts. Rust Anything is a recorder/verifier and
  scaffolder, not an automatic source translator.
- Existing [Memory migration evidence](../rust-whole-app-migration.md) reports
  prior analysis on **63fa1a72855ad642a73ff4fa34e6909149ee6bb1** (75 Python
  files, 26 entry points, eight units) and four CLI replay cases. These are
  historical reported results, not freshly verified measurements on this pin.
  Reuse the existing qualified native readers/writer/CLI and reference cases;
  do not generate a replacement production front door or discard those ports.
  Preserve the documented distinction between logical SQLite equivalence
  and Python's pager-header mutation of a disposable snapshot.

## Reproducible cloud-only run

From a GitHub-hosted disposable Linux runner with git, rustup, Python 3 and
bubblewrap, run the following from this branch:

```sh
bash scripts/migration/lane02-rust-anything.sh --disposable-cloud
```

The script creates a private temporary directory, fetches both exact commits,
uses a new HOME, Cargo/Rustup directories and stripped environment, builds the
verifier with the upstream lockfile and toolchain 1.97.0, saves help and doctor
output, and runs static whole-app analysis and obligation inventory on the
Memory pin. It does not execute Memory. It then exercises the verifier on a
two-case invented CLI, including a deliberately wrong candidate, and generates
a disposable fallback-only front door. No generated Rust Anything directory
is committed. The upstream Linux sandbox needs functioning bubblewrap/user
namespaces; failure remains HOLD, not an unsandboxed retry. The fixture has
no provider code or sensitive data, even during its independent oracle check.
Network access is needed for Git and toolchain/dependency builds. The explicit
flag is a reminder, not proof of machine isolation; **never run this script on
the user's machine or a self-hosted runner attached to it**.

Keep the printed evidence directory, exact pins/toolchain/build log, raw JSON
and exit.txt. A zero exit qualifies only this synthetic verifier scaffold.
The red candidate must produce two real mismatches (exit 1); the original
and fallback-only front door must match 2/2 with zero skipped cases. The
front door's 100% fallback is deliberate and is not release progress.
If a script step fails, report the exact step/stderr, no positive runtime
claims. Generated dependency resolution for the disposable front door is not
a checked-in locked graph; capture its generated lockfile if the run succeeds.
Do not publish caches or unreviewed artifacts.

## Downstream command scaffold (not executed by this lane)

Run only on an approved disposable copy; use the pinned built verifier
(`ra` below), not latest/npm setup. The lane 03 reference/fixture contract
must first name the exact original command, required cases and expected
success/refusal results. Do not use README examples/traps blindly against
Memory: they include login, publication, and browser/hook setup. Keep the
existing native runtime and manifests; the generated rust/app is a test
harness only, never the installed launcher.

Per approved unit, with a separately pinned reference and owner-reviewed
end-state/inputs:

```sh
"$ra" bridge "$repo" "$unit" --end-state scaffold
"$ra" record "$crate" --inputs "$inputs" --messages --sandbox
# Owner implements src/port.rs; then:
"$ra" build "$crate"
"$ra" diff "$crate" --json --redact > diff.json
"$ra" gate "$crate" --json > gate.json
"$ra" bench "$crate" --json > bench.json
```

The unit runner is for supported pure units only. Memory archive, stateful
provider, installed CLI/MCP/TUI and host contracts need native integration
tests beyond generated function inputs. Reject drops, missing expected cases,
unapproved tolerances/known differences, stubs or waivers. The upstream
bridge benchmark includes crossing overhead, not whole-app installed runtime
performance. Measure equivalent installed commands with 1k/100k/1M synthetic
archives where relevant, repeated cold/warm workloads, p50/p95, CPU and peak
RSS, and isolate provider waits; preserve raw samples and exact output checks.

For a **leader-approved, explicitly allowlisted synthetic CLI harness only**:

```sh
"$ra" app record "$repo" --inputs "$inputs" --no-traps --sandbox --json -- \
  "$reference_command" > record.json
"$ra" app replay "$repo" --build "$candidate_command" --json --redact > replay.json
"$ra" obligations "$repo" --evidence --json > obligations-evidence.json
"$ra" obligations "$repo" --check --json > obligations-check.json
```

The placeholders are not installed commands; if a runner needs argv, pass
them individually after the separator. `--no-traps` disables semantic traps,
not README examples: a minimal synthetic harness with no dangerous examples
is required. Linux bubblewrap sandbox cannot be combined with the upstream
HTTP/SMTP effect sinks; provider tests instead use explicitly injected fake
transports in an isolated no-egress guest or approved runner. Never record
actual Google auth, provider requests, user archives or browser profiles.
Use fresh fixtures per case and explicit logical SQLite snapshots, receipts,
side effects, error classes, output hashes and expected exits; compare
filesystem changes separately from intended pager/header differences.

Record JSON can exit zero even with `same_failure`, unstable/noisy/timed-out
cases. Check those fields, exact expected names/counts, stale/duplicate
inputs, and independently verify real oracle outputs. Replay JSON must have
positive expected total, passed == total, skipped == 0, no failures; neither
a missing fallback field nor a skipped case proves native ownership. Reject
unreviewed wildcards and do not waive an uncovered behavior to obtain green.

Final lift is **lane 20 / leader only**, in a disposable scaffold and after
all 12 project gates are evidenced. Commands, in order:

```sh
"$ra" app front-door "$repo"
# For each independently qualified unit, leader-approved scaffold wiring:
"$ra" app wire "$repo" "$unit" --command "$command"
"$ra" app replay "$repo" --json
"$ra" obligations "$repo" --check --json
"$ra" app lift "$repo" --json
"$ra" app drift "$repo" --json
```

Do not use --skip-gate or --no-check to qualify a port. Require all
obligations covered or explicitly resolved by the leader, zero observed
general fallbacks, required adapter exceptions separately evidenced,
installed-runtime ownership, full replay and rollback. Generated scaffold
lift alone cannot prove these. Preserve the browser extension unchanged.

## Observed execution limitations

Independent ChatGPT cloud shell: git at /usr/bin/git; command -v cargo
returned no path. A network probe `git ls-remote
https://github.com/erkamyaman/rust-anything.git HEAD` exited 128 with
`Could not resolve host: github.com`. The GitHub connector did return the
pinned source and Memory baseline. No verifier build, analyzer rerun,
fixture replay, diff/gate/bench, lift, timing or installed test was executed.
No shared CI file was changed. Ask the leader to run the isolated script
in an approved GitHub-hosted runner, then attach the raw receipts and exact
run SHA. Current release and tool execution remain HOLD.

No local helper, user machine, actual archive, profile, login or provider
write was used. Coordination: [issue #3](https://github.com/yesunbileg/Memory/issues/3).
