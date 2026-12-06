#!/usr/bin/env bash
# Disposable GitHub-hosted runner / independent cloud only. No production wiring.
set -euo pipefail
umask 077
if [[ "$#" != 1 || "$1" != "--disposable-cloud" ]]; then
  echo 'HOLD: run only in a disposable cloud runner: bash lane02-rust-anything.sh --disposable-cloud' >&2
  exit 2
fi
if [[ "$(uname -s)" != Linux ]]; then
  echo 'HOLD: this scaffold requires Linux' >&2
  exit 2
fi
for cmd in git rustup python3 bwrap; do
  command -v "$cmd" >/dev/null || { echo "HOLD: missing $cmd" >&2; exit 2; }
done
work="$(mktemp -d /tmp/memory-lane02.XXXXXXXX)"
echo "Synthetic evidence directory: $work"
# Do not reuse a runner's HOME, git configuration, Cargo cache or credentials.
mkdir "$work/home" "$work/tmp" "$work/evidence"
exec env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
  CARGO_HOME="$work/cargo" RUSTUP_HOME="$work/rustup" CARGO_BUILD_JOBS=1 \
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0 \
  TZ=UTC LC_ALL=C.UTF-8 bash --noprofile --norc -s "$work" <<'CLOUD'
set -euo pipefail
umask 077
work="$1"
upstream=055a7742820991a751a5f41beac31d8e59716dac
baseline=bf23e61d4b2d472866daa73f2adb9610afd74250
e="$work/evidence"
cd "$work"
trap 'rc=$?; printf "exit=%s\n" "$rc" > "$e/exit.txt"; if (( rc != 0 )); then echo "HOLD: inspect $e" >&2; fi' EXIT
fetch_pin() {
  local url="$1" pin="$2" dir="$3"
  git init -q "$dir"
  git -C "$dir" -c credential.helper= fetch --depth=1 "$url" "$pin"
  git -C "$dir" checkout --detach FETCH_HEAD
  test "$(git -C "$dir" rev-parse HEAD)" = "$pin"
}
fetch_pin https://github.com/erkamyaman/rust-anything.git "$upstream" "$work/verifier"
fetch_pin https://github.com/yesunbileg/Memory.git "$baseline" "$work/reference"
printf 'verifier=%s\nmemory=%s\n' "$upstream" "$baseline" > "$e/pins.txt"
rustup toolchain install 1.97.0 --profile minimal
export RUSTUP_TOOLCHAIN=1.97.0
rustup run 1.97.0 rustc --version > "$e/rustc.txt"
rustup run 1.97.0 cargo --version > "$e/cargo.txt"
export CARGO_TARGET_DIR="$work/verifier-target"
rustup run 1.97.0 cargo build --locked --release \
  --manifest-path "$work/verifier/Cargo.toml" --bin rust-anything > "$e/build.log" 2>&1
ra="$CARGO_TARGET_DIR/release/rust-anything"
"$ra" --version | tee "$e/version.txt"
grep -Fx 'rust-anything 5.1.1' "$e/version.txt"
"$ra" doctor --json > "$e/doctor.json"
for sub in analyze diff gate bench obligations; do
  "$ra" "$sub" --help > "$e/help-$sub.txt"
done
for sub in record replay front-door wire lift drift; do
  "$ra" app "$sub" --help > "$e/help-app-$sub.txt"
done
# Analyze only: never start the Memory reference or any provider in this lane.
"$ra" analyze "$work/reference" --whole-app --lang python --json > "$e/memory-analyze.json"
"$ra" obligations "$work/reference" --lang python --json > "$e/memory-obligations.json"
git -C "$work/reference" diff --exit-code HEAD
test -z "$(git -C "$work/reference" status --porcelain --untracked-files=all)"
# Verifier smoke: tiny invented application, not a Memory port.
fixture="$work/fixture"
mkdir "$fixture"
cat > "$fixture/cli.py" <<'PY'
import sys
if sys.argv[1:] == ["echo"]:
    print("lane02-synthetic-ok")
elif sys.argv[1:] == ["refuse"]:
    print("lane02-synthetic-denied", file=sys.stderr)
    raise SystemExit(7)
else:
    raise SystemExit(2)
PY
cat > "$fixture/wrong.py" <<'PY'
print("deliberately wrong")
PY
cat > "$work/inputs.jsonl" <<'JSONL'
{"name":"success","args":["echo"]}
{"name":"refusal","args":["refuse"]}
JSONL
# No --no-sandbox retry. The fixture is intentionally provider-free.
"$ra" app record "$fixture" --name lane02-fixture --inputs "$work/inputs.jsonl" \
  --no-traps --sandbox --json -- python3 cli.py > "$e/record.json"
python3 - "$e/record.json" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
assert r["cases"] == 2, r
assert r["inputs"] == 2, r
assert not r.get("same_failure"), r
for key in ("noise", "noisy", "unstable", "timed_out", "duplicate_inputs", "stale", "kept"):
    assert not r.get(key), (key, r)
assert set(r["recorded"]) == {"success", "refusal"}, r
PY
# Independently check the actual oracle, not merely matched runner failures.
python3 - "$fixture" <<'PY'
import subprocess, sys
for args, expected in [
    (["echo"], (0, b"lane02-synthetic-ok\n", b"")),
    (["refuse"], (7, b"", b"lane02-synthetic-denied\n")),
]:
    p = subprocess.run([sys.executable, "cli.py", *args], cwd=sys.argv[1], capture_output=True)
    assert (p.returncode, p.stdout, p.stderr) == expected
PY
"$ra" app replay "$fixture" --build 'python3 cli.py' --json > "$e/replay-original.json"
# RED: a wrong candidate must yield real mismatch receipts.
set +e
"$ra" app replay "$fixture" --build 'python3 wrong.py' --json > "$e/replay-wrong.json" 2> "$e/replay-wrong.stderr"
red=$?
set -e
test "$red" -eq 1
python3 - "$e/replay-original.json" "$e/replay-wrong.json" <<'PY'
import json, sys
good, bad = [json.load(open(path)) for path in sys.argv[1:]]
assert good["total"] == good["passed"] == 2 and good["skipped"] == 0 and not good["failures"], good
assert bad["total"] == 2 and bad["passed"] == 0 and bad["skipped"] == 0 and len(bad["failures"]) == 2, bad
PY
# Front door is intentionally fallback-only here; no generated code goes to Memory.
export CARGO_TARGET_DIR="$work/fixture-target"
"$ra" app front-door "$fixture" --command echo --command refuse --json > "$e/front-door.json"
python3 - "$e/front-door.json" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))["replay"]
assert r["total"] == r["passed"] == 2 and r["skipped"] == 0 and not r["failures"], r
f = r["fallback"]
assert f is not None and f["cases"] == f["total"] == 2 and f["rate"] == 1.0, r
PY
printf '%s\n' 'Synthetic verifier scaffold checks complete; Memory release gates remain HOLD.' | tee "$e/scope.txt"
CLOUD
