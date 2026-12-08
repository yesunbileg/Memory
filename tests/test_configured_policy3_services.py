"""Synthetic qualification of the private configured-MCP policy adapter."""

import hashlib
import io
import json
import os
import shutil
import signal
import subprocess
import venv
from pathlib import Path

import pytest

from ai_memory import rust_mcp_policy3_worker as worker


def request(operation, text, /, **changes):
    obj = {"version": 1, "policy": 3, "operation": operation, "text": text}
    obj.update(changes)
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode()


def result(operation, text):
    raw = request(operation, text)
    obj = json.loads(worker.evaluate(raw))
    assert obj.keys() == {"version", "policy", "operation", "sha256", "result"}
    assert obj["sha256"] == hashlib.sha256(raw).hexdigest()
    assert obj["policy"] == 3 and obj["operation"] == operation
    return obj["result"]


def apply(text, spans):
    chars = list(text)
    for left, right in spans:
        for index in range(left, right):
            if chars[index] not in "\r\n":
                chars[index] = "*"
    return "".join(chars)


@pytest.mark.parametrize("text,masked", [
    ("Ө😀abc\r\ndef", "Ө***c\r\n***"),
    ("a*b😀c\n", "****c\n"),
    ("no changes", "no changes"),
    ("", ""),
])
def test_unicode_projection(text, masked):
    assert apply(text, worker._spans(text, masked)) == masked


@pytest.mark.parametrize("text,masked", [("abc", "**"), ("abc", "abx"), ("a\nb", "a*b"), ("x", None)])
def test_nonrepresentable_redaction_refuses(text, masked):
    with pytest.raises(worker.Refused):
        worker._spans(text, masked)


@pytest.mark.parametrize("changes", [{"version": True}, {"policy": 4}, {"extra": 1}, {"text": None}, {"operation": "not_an_operation"}])
def test_bad_admission(changes):
    with pytest.raises(worker.Refused):
        worker.evaluate(request("spans", "synthetic", **changes))


def test_duplicate_fields_refuse():
    with pytest.raises(worker.Refused):
        worker.evaluate(b'{"version":1,"version":1,"policy":3,"operation":"spans","text":"synthetic"}')


@pytest.mark.parametrize("stamp,expected", [
    (None, None), ("", None), ("invalid", None),
    ("2026-01-01T12:34:00", None),
    ("2026-01-01T20:34:56Z", [1, 2, 4, 34]),
    ("2026-01-01T23:00:00+09:30", [1, 1, 21, 30]),
    ("2024-02-29T16:01:00Z", [3, 1, 0, 1]),
])
def test_clock(stamp, expected):
    assert result("compact_clock", stamp) == expected


def test_authoritative_calls_independent(monkeypatch):
    class Oracle:
        calls = []

        @classmethod
        def redact_sensitive(cls, text):
            cls.calls.append(("redact", text))
            return text.replace("SYNTHETIC", "*********")

        @classmethod
        def find_sensitive(cls, text):
            cls.calls.append(("find", text))
            return ["fixture"] if "SYNTHETIC" in text else []

    monkeypatch.setattr(worker, "_complete_oracle", lambda: Oracle)
    text = "Ө😀 SYNTHETIC\r\n"
    masked = apply(text, result("spans", text))
    assert not result("finds_secret", masked)
    assert result("finds_secret", text)
    assert Oracle.calls == [("redact", text), ("find", masked), ("find", text)]


@pytest.fixture(scope="module")
def synthetic_install(tmp_path_factory):
    # Real isolated interpreter invocation, with a fixture oracle only.
    # No packages are downloaded or installed from outside this test.
    root = tmp_path_factory.mktemp("policy-worker")
    venv.EnvBuilder(with_pip=False, symlinks=True).create(root / "venv")
    python = root / "venv/bin/python"
    lib = Path(subprocess.check_output([str(python), "-I", "-c", "import sysconfig; print(sysconfig.get_path('purelib'))"], text=True).strip())
    package = lib / "ai_memory"
    package.mkdir()
    (package / "__init__.py").write_text("")
    (package / "_native_helpers.py").write_text(
        'def bundled_helper(name):\n    raise RuntimeError("unexpected native helper")\n'
    )
    shutil.copyfile(worker.__file__, package / "rust_mcp_policy3_worker.py")
    (package / "privacy.py").write_text('''
import os
from ._native_helpers import bundled_helper
MASKING_POLICY = 3

def _residual_proof_grammar():
    return bytes.fromhex("cae90a0f239d52d0f3e77bb7b8d54c894e364d5ca501356c7e9d11bc9464289e")

def redact_sensitive(text):
    assert "POLICY_TEST_PRIVATE_ENV" not in os.environ
    assert bundled_helper("memory-rust-cli") is None
    if text == "fixture stall":
        import time
        time.sleep(60)
    if text == "fixture subprocess":
        import subprocess
        subprocess.run(["/bin/false"], check=False)
    if text == "fixture socket":
        import socket
        socket.socket()
    if text == "fixture diagnostic":
        print("synthetic private diagnostic")
        os.write(1, b"private stdout\\n")
        os.write(2, b"private stderr\\n")
    if text == "fixture refusal":
        raise RuntimeError("must not echo fixture refusal")
    if text == "fixture wrong shape":
        return "short"
    return text.replace("SYNTHETIC", "*********")

def find_sensitive(text):
    if text == "fixture refusal":
        raise RuntimeError("must not echo fixture refusal")
    return ["fixture"] if "SYNTHETIC" in text else []
''')
    return python


def invoke(python, raw):
    return subprocess.run([str(python), "-I", "-B", "-m", "ai_memory.rust_mcp_policy3_worker"],
                          input=raw + b"\n", capture_output=True, timeout=5, check=False,
                          env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"}, cwd="/")


def test_synthetic_worker_lifecycle(synthetic_install, monkeypatch):
    monkeypatch.setenv("POLICY_TEST_PRIVATE_ENV", "synthetic fixture only")
    text = "Ө😀 SYNTHETIC\r\n"
    raw = request("spans", text)
    reply = invoke(synthetic_install, raw)
    assert reply.returncode == 0 and not reply.stderr
    assert text.encode() not in reply.stdout and b"SYNTHETIC" not in reply.stdout
    obj = json.loads(reply.stdout)
    assert obj["sha256"] == hashlib.sha256(raw).hexdigest()
    masked = apply(text, obj["result"])
    for value, expected in [(text, True), (masked, False)]:
        reply = invoke(synthetic_install, request("finds_secret", value))
        assert reply.returncode == 0 and not reply.stderr
        assert json.loads(reply.stdout)["result"] is expected


@pytest.mark.parametrize("raw", [request("spans", "fixture subprocess"), request("spans", "fixture socket"), request("spans", "fixture refusal"), request("finds_secret", "fixture refusal"), request("spans", "fixture wrong shape"), request("spans", "synthetic", policy=4), b"not-json"])
def test_synthetic_worker_refusal_has_no_output(synthetic_install, raw):
    reply = invoke(synthetic_install, raw)
    assert reply.returncode != 0 and not reply.stdout and not reply.stderr


# These exercise actual pinned/integrated privacy and compact-heading code when
# run in the repository. The synthetic subprocess fixture above is not a
# substitute for them or for the compiled Rust consumer.
@pytest.mark.parametrize("text", [
    "Ө😀 ordinary message\r\n",
    "password = 'synthetic fixture value'\r\n",
    "api_key = 'synthetic-fixture-value'\n",
])
def test_canonical_policy_parity(text):
    from ai_memory import privacy
    assert apply(text, result("spans", text)) == privacy.redact_sensitive(text)
    assert result("finds_secret", text) is bool(privacy.find_sensitive(text))


@pytest.mark.parametrize("stamp", [None, "invalid", "2005-07-01T16:20:00Z", "2005-01-01T16:20:00Z", "2026-01-01T23:59:59.123+05:30"])
def test_canonical_heading_clock_parity(stamp):
    from ai_memory.segments import compact_message_heading
    heading = compact_message_heading({"role": "user", "kind": "text", "timestamp": stamp}, "chatgpt")
    clock = result("compact_clock", stamp)
    suffix = "" if clock is None else f" | {clock[0]:02}-{clock[1]:02} {clock[2]:02}:{clock[3]:02}"
    assert heading == "### User" + suffix


def test_bounds(monkeypatch):
    monkeypatch.setattr(worker, "MAX_FIELD", 4)
    with pytest.raises(worker.Refused):
        worker.evaluate(request("spans", "😀a"))
    monkeypatch.setattr(worker, "MAX_SPANS", 2)
    with pytest.raises(worker.Refused):
        worker._spans("abcdef", "*b*d*f")
    monkeypatch.setattr(worker, "MAX_TIMESTAMP", 4)
    with pytest.raises(worker.Refused):
        worker.evaluate(request("compact_clock", "2026-01-01"))


@pytest.mark.parametrize("policy,grammar", [(4, worker.GRAMMAR), (3, b"wrong"), (3.0, worker.GRAMMAR)])
def test_policy_drift_refuses(monkeypatch, policy, grammar):
    import ai_memory
    from types import SimpleNamespace
    monkeypatch.setattr(ai_memory, "privacy", SimpleNamespace(
        MASKING_POLICY=policy, _residual_proof_grammar=lambda: grammar,
    ), raising=False)
    with pytest.raises(worker.Refused):
        worker._complete_oracle()


def frame(reader, operation, text):
    raw = request(operation, text)
    reader.stdin.write(raw + b"\n")
    reader.stdin.flush()
    reply = reader.stdout.readline(worker.MAX_RESPONSE + 2)
    assert reply.endswith(b"\n") and len(reply) <= worker.MAX_RESPONSE + 1
    obj = json.loads(reply)
    assert obj["sha256"] == hashlib.sha256(raw).hexdigest()
    return obj["result"]


def test_resident_real_worker_mixed_callbacks_one_process(synthetic_install):
    # All operations go to the same child and same pipes, not a subprocess
    # per field. Close stdin for the normal successful session teardown.
    proc = subprocess.Popen(
        [str(synthetic_install), "-I", "-B", "-m", "ai_memory.rust_mcp_policy3_worker"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"}, cwd="/", start_new_session=True,
    )
    try:
        pid = proc.pid
        text = "Ө😀 SYNTHETIC\r\n"
        for _ in range(24):
            spans = frame(proc, "spans", text)
            assert apply(text, spans) == "Ө😀 *********\r\n"
            assert frame(proc, "finds_secret", text) is True
            assert frame(proc, "finds_secret", apply(text, spans)) is False
            assert frame(proc, "compact_clock", "2026-01-01T20:34:56Z") == [1, 2, 4, 34]
            assert proc.pid == pid and proc.poll() is None
        # Trusted diagnostics never share the reply descriptor.
        assert frame(proc, "spans", "fixture diagnostic") == []
        proc.stdin.close()
        assert proc.wait(timeout=5) == 0
        assert proc.stdout.read() == b"" and proc.stderr.read() == b""
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            stream.close()


def test_resident_refusal_poison_no_later_frames(synthetic_install):
    data = b"\n".join((request("compact_clock", None), request("spans", "fixture refusal"), request("compact_clock", "2026-01-01T00:00:00Z")))
    reply = invoke(synthetic_install, data)
    assert reply.returncode != 0 and not reply.stderr
    replies = reply.stdout.splitlines()
    assert len(replies) == 1 and json.loads(replies[0])["result"] is None
    assert b"fixture refusal" not in reply.stdout


def test_resident_partial_frame_no_verdict(synthetic_install):
    reply = subprocess.run(
        [str(synthetic_install), "-I", "-B", "-m", "ai_memory.rust_mcp_policy3_worker"],
        input=request("compact_clock", None), capture_output=True, timeout=5,
        env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"}, cwd="/",
    )
    assert reply.returncode != 0 and not reply.stdout and not reply.stderr


@pytest.mark.parametrize("limit", ["calls", "request", "response", "total"])
def test_resident_session_limits(monkeypatch, limit):
    raw = request("compact_clock", None) + b"\n"
    if limit == "calls":
        monkeypatch.setattr(worker, "MAX_CALLS", 1)
        expected = 1
    elif limit == "request":
        monkeypatch.setattr(worker, "MAX_REQUEST", len(raw) - 2)
        expected = 0
    elif limit == "response":
        monkeypatch.setattr(worker, "MAX_RESPONSE", 16)
        expected = 0
    else:
        monkeypatch.setattr(worker, "MAX_SESSION_BYTES", len(raw) + len(worker.evaluate(raw[:-1])) + 1)
        expected = 1
    output = io.BytesIO()
    with pytest.raises(worker.Refused):
        worker.serve(io.BytesIO(raw * 2), output)
    assert len(output.getvalue().splitlines()) == expected


def test_synthetic_worker_cancel_and_reap(synthetic_install):
    # Actual Python worker process termination, not a Rust timeout test.
    proc = subprocess.Popen(
        [str(synthetic_install), "-I", "-B", "-m", "ai_memory.rust_mcp_policy3_worker"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"}, cwd="/", start_new_session=True,
    )
    try:
        assert frame(proc, "compact_clock", None) is None
        proc.stdin.write(request("spans", "fixture stall") + b"\n")
        proc.stdin.flush()
        os.killpg(proc.pid, signal.SIGKILL)
        assert proc.wait(timeout=5) == -signal.SIGKILL
        assert proc.stdout.read() == b"" and proc.stderr.read() == b""
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            stream.close()
