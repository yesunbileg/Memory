"""Qualification for the local, byte-bound outbound policy verdict only."""

import hashlib
import io
import json
import os
import subprocess
import sys

import pytest

from ai_memory import rust_mcp_policy3_worker as worker


def frame(text, **changes):
    return json.dumps(
        {"version": 1, "policy": 3, "operation": "verify_outbound", "text": text, **changes},
        separators=(",", ":"),
    ).encode("ascii")


def receipt(text, raw=None):
    raw = frame(text) if raw is None else raw
    payload = text.encode("utf-8")
    return {
        "version": 1,
        "policy": 3,
        "operation": "verify_outbound",
        "sha256": hashlib.sha256(raw).hexdigest(),
        "result": {
            "snapshot_sha256": hashlib.sha256(payload).hexdigest(),
            "byte_length": len(payload),
        },
    }


def test_receipt_binds_exact_utf8_and_wire_not_rendered_or_normalized_text():
    text = "Монгол 🧭\r\nA safe paragraph.\n"
    encoded = frame(text)
    alternate = encoded.replace(b'"version":1', b'"version": 1')
    assert json.loads(worker.evaluate(encoded)) == receipt(text)
    assert json.loads(worker.evaluate(alternate)) == receipt(text, alternate)
    other = text.replace("\r\n", "\n")
    assert receipt(text)["result"] != receipt(other)["result"]


@pytest.mark.parametrize(
    "text",
    [
        "Authorization: Bearer SyntheticWorkerNoDisclosure987654321",
        'query:\n  password:\n    default: "SyntheticYamlDefault987654321"\n',
        "",
        "bad surrogate \ud800",
        "word " * (worker.MAX_FIELD // 5 + 1),
    ],
)
def test_refused_documents_receive_no_frame(text):
    denied = io.BytesIO()
    with pytest.raises(worker.Refused):
        worker.serve(io.BytesIO(frame(text) + b"\n" + frame("a good document") + b"\n"), denied)
    assert denied.getvalue() == b""


def test_word_ceiling_uses_python_unicode_whitespace(monkeypatch):
    class Oracle:
        @staticmethod
        def reject_unmasked_yaml_default(text):
            return None

        @staticmethod
        def redact_sensitive(text):
            return text

        @staticmethod
        def find_sensitive(_text):
            return []

    monkeypatch.setattr(worker, "_complete_oracle", lambda: Oracle)
    text = ("x\u001c" * 200_000) + ("x\u00a0" * 300_000)
    assert len(text.split()) == 500_000
    assert json.loads(worker.evaluate(frame(text))) == receipt(text)
    with pytest.raises(worker.Refused):
        worker.evaluate(frame(text + "one more"))


@pytest.mark.parametrize(
    "failed", ["yaml_throw", "redact_throw", "find_throw", "redact_changed", "finding", "shape"]
)
def test_every_guard_failure_poisoned_and_silent(monkeypatch, failed):
    calls = []

    class Oracle:
        @staticmethod
        def reject_unmasked_yaml_default(_text):
            calls.append("yaml")
            if failed == "yaml_throw":
                raise RuntimeError("not for output")

        @staticmethod
        def redact_sensitive(text):
            calls.append("redact")
            if failed == "redact_throw":
                raise RuntimeError("not for output")
            return "***" if failed == "redact_changed" else text

        @staticmethod
        def find_sensitive(_text):
            calls.append("find")
            if failed == "find_throw":
                raise RuntimeError("not for output")
            if failed == "finding":
                return ["sensitive"]
            return None if failed == "shape" else []

    monkeypatch.setattr(worker, "_complete_oracle", lambda: Oracle)
    output = io.BytesIO()
    with pytest.raises(worker.Refused):
        worker.serve(io.BytesIO(frame("candidate") + b"\n"), output)
    assert output.getvalue() == b""
    assert (
        calls
        == {
            "yaml_throw": ["yaml"],
            "redact_throw": ["yaml", "redact"],
            "redact_changed": ["yaml", "redact"],
            "find_throw": ["yaml", "redact", "find"],
            "finding": ["yaml", "redact", "find"],
            "shape": ["yaml", "redact", "find"],
        }[failed]
    )


@pytest.mark.parametrize("allowed", [False, True])
def test_installed_isolated_worker_has_only_exact_receipt(monkeypatch, tmp_path, allowed):
    if os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1":
        pytest.skip("requires the installed private policy worker")
    rogue = tmp_path / "ai_memory"
    rogue.mkdir()
    (rogue / "__init__.py").write_text('raise RuntimeError("must not import ambient package")')
    monkeypatch.setenv("PYTHONPATH", str(tmp_path))
    text = (
        "Монголский 🧭 text" if allowed else "Authorization: Bearer SyntheticToken123456789012345"
    )
    raw = frame(text)
    response = subprocess.run(
        [sys.executable, "-I", "-B", "-m", "ai_memory.rust_mcp_policy3_worker"],
        input=raw + b"\n",
        capture_output=True,
        cwd=tmp_path,
        timeout=5,
    )
    assert response.stderr == b""
    if allowed:
        assert response.returncode == 0
        assert json.loads(response.stdout) == receipt(text)
    else:
        assert response.returncode != 0
        assert response.stdout == b""
