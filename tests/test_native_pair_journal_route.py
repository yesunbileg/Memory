"""Synthetic setup routing; no browser, provider or real archive."""
from pathlib import Path

import pytest

from ai_memory import native
from ai_memory.diagnostics import PublicInputError


@pytest.fixture
def registration(tmp_path, monkeypatch):
    extension = "a" * 32
    archive = "b" * 32
    db = tmp_path / "archive.sqlite"
    directory = tmp_path / "workspace" / "native" / extension
    profile = tmp_path / "profile"
    manifests = profile / "NativeMessagingHosts"
    directory.mkdir(parents=True, mode=0o700)
    manifests.mkdir(parents=True, mode=0o700)
    host = f"org.ai_memory.archive_{archive}"
    discovery = f"org.ai_memory.connect_{extension}"
    origin = f"chrome-extension://{extension}/"

    def write(path, body, mode):
        path.write_bytes(body)
        path.chmod(mode)

    def manifest(name, description, path):
        return native._json_artifact({
            "name": name, "description": description, "path": str(path),
            "type": "stdio", "allowed_origins": [origin],
        })

    descriptor = native._json_artifact(native._normal_pair(archive))
    write(directory / "extension-connection.json", descriptor, 0o600)
    write(manifests / (host + ".json"), manifest(host, "AI Memory local archive", directory / "host"), 0o600)
    write(manifests / (discovery + ".json"), manifest(discovery, "AI Memory local archive discovery", directory / "discovery"), 0o600)
    write(directory / "host", native._launcher(["/old/python", "-m", "ai_memory.native", str(db), archive, origin]), 0o700)
    write(directory / "discovery", native._launcher(["/old/python", "-m", "ai_memory.native", "--discover", str(db), archive, origin]), 0o700)
    monkeypatch.setattr(native, "workspace_for", lambda _: tmp_path / "workspace")
    monkeypatch.setattr(native, "_native_launcher_for", lambda *a, **k: ("/fake/helper", "c" * 64))
    monkeypatch.setattr(native, "_stored_repair_identity", lambda *a: (archive, descriptor))
    monkeypatch.setattr(native, "_ordinary_registration_artifacts", lambda *a: a[-1])
    return db, directory, profile, extension, archive


def forbidden(*args, **kwargs):
    pytest.fail("unexpected compatibility operation")


def test_pending_pair_normal_setup_recovers_before_missing_launcher_parser(registration, monkeypatch):
    db, directory, profile, extension, archive = registration
    (directory / native._PAIR_JOURNAL).mkdir(mode=0o700)
    (directory / "host").unlink()
    monkeypatch.setattr(native, "Store", forbidden)
    monkeypatch.setattr(native, "_repair_candidate", forbidden)
    monkeypatch.setattr(native, "_repair_launchers", forbidden)
    calls = []
    monkeypatch.setattr(native, "_ordinary_repair_pair", lambda *a: calls.append(a))
    result = native.register(db, extension, "brave", profile)
    assert result["auto_connect"] is True
    assert len(calls) == 1
    assert calls[0][2:] == (db, directory, extension, archive, profile)


def test_dual_stale_refusal_never_enters_legacy_repair(registration, monkeypatch):
    db, directory, profile, extension, _ = registration
    original = {name: (directory / name).read_bytes() for name in ("host", "discovery")}
    calls = []

    def refused(*args):
        calls.append(args)
        raise PublicInputError("unconfirmed")

    monkeypatch.setattr(native, "_ordinary_repair_pair", refused)
    monkeypatch.setattr(native, "_repair_launchers", forbidden)
    with pytest.raises(PublicInputError, match="unconfirmed"):
        native.register(db, extension, "brave", profile, repair=True)
    assert len(calls) == 1
    assert {name: (directory / name).read_bytes() for name in original} == original


def test_legacy_guard_refuses_even_a_dangling_journal_link(registration):
    _, directory, _, _, _ = registration
    (directory / native._PAIR_JOURNAL).symlink_to(Path("missing"))
    with pytest.raises(PublicInputError):
        with native._pair_setup_guard(directory):
            pytest.fail("guard admitted foreign journal path")
    assert (directory / native._PAIR_JOURNAL).is_symlink()
