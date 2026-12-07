"""Exercise the production handoff reader with real Linux memfd seals."""

import importlib
import json
import os
import sqlite3
import sys
from contextlib import closing, contextmanager

import pytest

from ai_memory import tui_handoff

_SEAL_CONSTANTS = ("F_GET_SEALS", "F_SEAL_SEAL", "F_SEAL_SHRINK", "F_SEAL_GROW", "F_SEAL_WRITE")


@pytest.fixture
def packet(tmp_path):
    archive = tmp_path / "archive.sqlite"
    instance = "a" * 32
    with closing(sqlite3.connect(archive)) as db:
        db.execute("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        db.execute("INSERT INTO settings VALUES ('archive_instance_id', ?)", (json.dumps(instance),))
        db.commit()
    archive.chmod(0o600)
    info = archive.stat()
    return {
        "version": 1, "path": str(archive), "dev": info.st_dev, "ino": info.st_ino,
        "instance": instance, "binding": None, "input": "/status",
    }


@contextmanager
def _memfd(packet, seals, name="memory-tui-handoff"):
    if sys.platform != "linux" or not hasattr(os, "memfd_create"):
        pytest.skip("Requires Linux memfd")
    fcntl = importlib.import_module("fcntl")
    fd = os.memfd_create(name, os.MFD_ALLOW_SEALING)
    try:
        os.write(fd, json.dumps(packet).encode())
        if seals:
            fcntl.fcntl(fd, 1033, seals)
        assert fcntl.fcntl(fd, 1034) == seals
        yield fd
    finally:
        os.close(fd)


@pytest.mark.parametrize(("seals", "name", "accepted"), [
    (15, "memory-tui-handoff", True),
    (0, "memory-tui-handoff", False),
    (7, "memory-tui-handoff", False),
    (15, "wrong-name", False),
])
def test_linux_handoff_without_python_seal_constants(monkeypatch, packet, seals, name, accepted):
    with _memfd(packet, seals, name) as fd:
        fcntl = importlib.import_module("fcntl")
        for attr in _SEAL_CONSTANTS:
            monkeypatch.delattr(fcntl, attr, raising=False)
        if accepted:
            assert tui_handoff.read_handoff(str(os.dup(fd)), packet["path"]) == packet
        else:
            with pytest.raises(ValueError, match="Invalid installed TUI handoff"):
                tui_handoff.read_handoff(str(os.dup(fd)), packet["path"])


def test_handoff_refuses_non_linux_before_opening_fd(monkeypatch):
    with monkeypatch.context() as context:
        context.setattr(sys, "platform", "darwin")
        with pytest.raises(ValueError, match="Invalid installed TUI handoff"):
            tui_handoff.read_handoff(str(2**31 - 1), "/not-opened")
