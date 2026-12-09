"""Offline regressions for repair of an existing scoped Native Messaging registration."""

import json
from pathlib import Path

import pytest

from ai_memory import native
from ai_memory.diagnostics import PublicInputError

EXTENSION_ID = "a" * 32


def registration(tmp_path, name="archive", browser=None):
    browser = browser or tmp_path / "browser"
    db = tmp_path / f"{name}.sqlite"
    result = native.register(db, EXTENSION_ID, "brave", browser)
    descriptor = Path(result["connection_file"])
    return db, browser, descriptor, result


def test_pair_repair_without_native_journal_owner_preserves_registration(tmp_path, monkeypatch):
    monkeypatch.setattr(native, "_native_launcher_for", lambda *a, **k: None)
    monkeypatch.setattr(native.sys, "executable", str(tmp_path / "old venv" / "bin" / "python"))
    db, browser, descriptor, _ = registration(tmp_path)
    manifest_root = browser / "NativeMessagingHosts"
    manifests = {path: path.read_bytes() for path in manifest_root.glob("*.json")}
    previous_descriptor = descriptor.read_bytes()
    monkeypatch.setattr(native.sys, "executable", str(tmp_path / "new venv" / "bin" / "python"))
    with pytest.raises(PublicInputError, match="were not replaced"):
        native.register(db, EXTENSION_ID, "brave", browser)
    launchers = [descriptor.parent / name for name in ("host", "discovery")]
    original = [(path.read_bytes(), path.stat().st_mode, path.stat().st_ino) for path in launchers]
    with pytest.raises(PublicInputError, match="requires the bundled journal owner"):
        native.register(db, EXTENSION_ID, "brave", browser, repair=True)
    assert [(path.read_bytes(), path.stat().st_mode, path.stat().st_ino) for path in launchers] == original
    assert all(b"old venv" in path.read_bytes() for path in launchers)
    assert descriptor.read_bytes() == previous_descriptor
    assert {path: path.read_bytes() for path in manifest_root.glob("*.json")} == manifests


def test_repair_does_not_repoint_other_archives_discovery_alias(tmp_path, monkeypatch):
    _, browser, first, _ = registration(tmp_path, "first")
    db, _, second, result = registration(tmp_path, "second", browser)
    assert result["auto_connect"] is False
    alias = browser / "NativeMessagingHosts" / f"org.ai_memory.connect_{EXTENSION_ID}.json"
    old = (alias.read_bytes(), (first.parent / "discovery").read_bytes())
    monkeypatch.setattr(native.sys, "executable", str(tmp_path / "new-venv" / "bin" / "python"))
    assert not native.register(db, EXTENSION_ID, "brave", browser, repair=True)["auto_connect"]
    assert alias.read_bytes() == old[0]
    assert (first.parent / "discovery").read_bytes() == old[1]
    assert "new-venv" in (second.parent / "host").read_text()


@pytest.mark.parametrize("edit", ["launcher", "symlink", "origin"])
def test_repair_rejects_unverified_registration(tmp_path, monkeypatch, edit):
    db, browser, descriptor, _ = registration(tmp_path)
    host = descriptor.parent / "host"
    untouched_discovery = (descriptor.parent / "discovery").read_bytes()
    if edit == "launcher":
        host.write_text("#!/bin/sh\n# unrelated launcher\n")
    elif edit == "symlink":
        old = host.with_name("other")
        host.rename(old)
        host.symlink_to(old)
    else:
        manifest = (
            browser
            / "NativeMessagingHosts"
            / (json.loads(descriptor.read_bytes())["native_host"] + ".json")
        )
        data = json.loads(manifest.read_bytes())
        data["allowed_origins"] = ["chrome-extension://" + "b" * 32 + "/"]
        manifest.write_text(json.dumps(data, indent=2) + "\n")
    before = host.read_bytes()
    monkeypatch.setattr(native.sys, "executable", str(tmp_path / "new-venv" / "bin" / "python"))
    with pytest.raises(PublicInputError):
        native.register(db, EXTENSION_ID, "brave", browser, repair=True)
    assert host.read_bytes() == before
    assert (descriptor.parent / "discovery").read_bytes() == untouched_discovery


def test_repair_never_creates_missing_archive(tmp_path):
    missing = tmp_path / "missing.sqlite"
    with pytest.raises(PublicInputError, match="archive identity"):
        native.register(missing, EXTENSION_ID, "brave", tmp_path / "browser", repair=True)
    assert not missing.exists()


def test_legacy_launcher_transaction_rollback_preserves_external_edit(
    tmp_path, monkeypatch
):
    db, browser, descriptor, _ = registration(tmp_path)
    host = descriptor.parent / "host"
    discover = descriptor.parent / "discovery"
    before = host.read_bytes()
    external = b"synthetic later edit; repair must not overwrite\n"
    manifests = {
        item: item.read_bytes() for item in (browser / "NativeMessagingHosts").glob("*.json")
    }
    descriptor_bytes = descriptor.read_bytes()
    replace = native._replace_launcher

    def injected(path, previous, replacement):
        if path == discover and b"replacement-env" in replacement:
            discover.write_bytes(external)
            raise OSError("synthetic second replacement failure")
        replace(path, previous, replacement)

    monkeypatch.setattr(native, "_replace_launcher", injected)
    old_python = native.sys.executable
    monkeypatch.setattr(
        native.sys, "executable", str(tmp_path / "replacement-env" / "bin" / "python")
    )
    # The pair setup route is now owned exclusively by the Rust journal. Keep
    # the Python transaction rollback oracle at its legacy helper boundary.
    candidates = [
        (path, path.read_bytes(), path.read_bytes().replace(
            str(old_python).encode(), native.sys.executable.encode(), 1
        ))
        for path in (host, discover)
    ]
    assert all(previous != replacement for _, previous, replacement in candidates)
    with pytest.raises(OSError, match="synthetic second replacement failure"):
        native._repair_launchers(candidates)
    assert host.read_bytes() == before
    assert discover.read_bytes() == external
    assert descriptor.read_bytes() == descriptor_bytes
    assert {item: item.read_bytes() for item in manifests} == manifests
