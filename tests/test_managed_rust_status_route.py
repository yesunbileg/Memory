import json
import os
import subprocess
import sys

import pytest

from ai_memory import entrypoint


@pytest.mark.skipif(sys.platform != "linux" or os.geteuid() == 0, reason="Sealed Linux reader")
@pytest.mark.parametrize("mode", ["new", "old", "scope_unported", "selected_failure"])
def test_protected_status_uses_only_capability_proved_reader(tmp_path, monkeypatch, capsys, mode):
    db = tmp_path / "owned.sqlite"
    before = object()
    monkeypatch.setattr(entrypoint, "_protected", lambda path, uid: before)
    monkeypatch.setattr(entrypoint, "_sealed_native", lambda *args: 91)

    calls = []
    payload = b'{"conversations":0}\n'

    def run(args, **kwargs):
        calls.append(args[1:])
        assert kwargs["pass_fds"] == (91,)
        assert kwargs["executable"] == "/proc/self/fd/91"
        if args[1:] == ["--supports-status"]:
            if mode == "old":
                return subprocess.CompletedProcess(args, 2, b"", b"legacy")
            return subprocess.CompletedProcess(args, 0, b"memory-rust-status-v1\n", b"")
        assert args[1:] == ["--db", str(db), "status"]
        if mode == "scope_unported":
            return subprocess.CompletedProcess(
                args,
                1,
                b'{"error": {"code": "native_status_scope_unported", '
                b'"message": "This archive configuration is not yet supported by native status."}}\n',
                b"",
            )
        if mode == "selected_failure":
            return subprocess.CompletedProcess(args, 1, b"not a safe response", b"")
        return subprocess.CompletedProcess(args, 0, payload, b"")

    monkeypatch.setattr(subprocess, "run", run)
    result = entrypoint._native(["--db", str(db), "status"])
    output = capsys.readouterr()
    assert calls[0] == ["--supports-status"]
    assert not output.err
    if mode == "old":
        assert result is None and len(calls) == 1 and not output.out
    elif mode == "scope_unported":
        assert result is None and len(calls) == 2 and not output.out
    elif mode == "selected_failure":
        assert result == 1 and len(calls) == 2
        assert json.loads(output.out)["error"]["code"] == "native_status_unavailable"
        assert "not a safe response" not in output.out
    else:
        assert result == 0 and len(calls) == 2 and output.out.encode() == payload
