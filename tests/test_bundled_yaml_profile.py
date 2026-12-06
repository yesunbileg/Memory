import os
import random
import struct
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import privacy, rust_env_profile, rust_json_profile, rust_yaml_profile
from ai_memory.segments import SegmentBuilder, mask_for_upload
from ai_memory.store import Store

_FENCE = chr(96) * 3
_SECRET = "ghp_AbCdEfGhIjKlMnOpQrSt"
_ROW = f"'api_key': '{_SECRET}'\r\nclient_secret: \"synthetic-secret-value\"\r\n"
_TEXT = f"{_FENCE}yaml\r\n---\r\n" + _ROW * 700 + f"...\r\n{_FENCE}\r\n"


def _legacy(monkeypatch, text):
    with monkeypatch.context() as old:
        for module in (rust_env_profile, rust_json_profile, rust_yaml_profile):
            old.setattr(module, "mask_complete_profile", lambda *_: None)
            old.setattr(module, "is_verified_masked_profile", lambda *_: False)
        return mask_for_upload(text)


def _packet(text):
    admitted = rust_yaml_profile._profile(text)
    assert admitted is not None
    rows, _ = admitted
    return b"YVM1" + b"".join(
        struct.pack("<II", start, end) + b"*" * (end - start) for start, end in rows
    )


@pytest.fixture
def helper(monkeypatch, tmp_path):
    binary = tmp_path / "memory-rust-sync-clock"
    binary.touch()
    monkeypatch.setattr(rust_yaml_profile, "bundled_helper", lambda _: binary)
    return binary


def test_admitted_profile_has_no_legacy_scan_and_one_child(monkeypatch, helper):
    baseline = _legacy(monkeypatch, _TEXT)
    calls = []

    def run(args, **kwargs):
        assert args == [helper, "--mask-yaml-profile"]
        for secret in (_SECRET, "synthetic-secret-value"):
            assert all(secret not in str(arg) for arg in args)
            assert all(secret not in value for value in kwargs["env"].values())
        raw = kwargs["input"].decode()
        assert raw == _TEXT
        calls.append(args)
        return subprocess.CompletedProcess(args, 0, _packet(raw), b"")

    def unexpected(*args):
        pytest.fail("complete verified YAML profile reached legacy detectors")

    monkeypatch.setattr(rust_yaml_profile.subprocess, "run", run)
    for name in ("_token_patterns", "_assignment_patterns", "_private_key_payload_spans"):
        monkeypatch.setattr(privacy, name, unexpected)
    result = mask_for_upload(_TEXT)
    assert result.encode() == baseline.encode()
    assert privacy.snapshot_sha256(result) == privacy.snapshot_sha256(baseline)
    assert not privacy.find_sensitive(result) and len(calls) == 1
    assert not privacy.has_unmasked_yaml_default(result)


@pytest.mark.parametrize("bad", ["offset", "truncated", "not-stars", "timeout", "trailing"])
def test_inexact_reply_cannot_suppress_legacy_mask(monkeypatch, helper, bad):
    baseline = _legacy(monkeypatch, _TEXT)
    calls = []

    def run(args, **kwargs):
        calls.append(args)
        packet = _packet(kwargs["input"].decode())
        if bad == "offset":
            packet = packet[:4] + b"\0" * 4 + packet[8:]
        elif bad == "truncated":
            packet = b"YVM1"
        elif bad == "not-stars":
            packet = packet[:-1] + b"x"
        elif bad == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        else:
            packet += b"x"
        return subprocess.CompletedProcess(args, 0, packet, b"")

    monkeypatch.setattr(rust_yaml_profile.subprocess, "run", run)
    assert mask_for_upload(_TEXT) == baseline and len(calls) == 1


def test_mixed_nested_and_changed_policy_are_never_admitted(monkeypatch, helper):
    def should_not_run(*_, **kwargs):
        pytest.fail("unsupported or stale YAML should not invoke native profile")

    monkeypatch.setattr(rust_yaml_profile.subprocess, "run", should_not_run)
    variants = (
        _TEXT + "ordinary trailing Markdown\n",
        _TEXT.replace(_ROW, "client_secret: unquoted-value\n", 1),
        _TEXT.replace(_ROW, "client_secret: 'synthetic-value' # comment\n", 1),
        _TEXT.replace(_ROW, "client_secret: >\n  synthetic-value\n", 1),
        _TEXT.replace(_ROW, "client_secret:\n  default: 'synthetic-value'\n", 1),
        _TEXT.replace(_ROW, 'client_secret: "нууц-үг"\n', 1),
        _TEXT.replace(_ROW, "client_secret: 'your_secret_here'\n", 1),
    )
    for text in variants:
        assert rust_yaml_profile.mask_complete_profile(text) is None
        assert mask_for_upload(text) == _legacy(monkeypatch, text)
    nested = "client_secret:\n  default: 'synthetic.yaml.credential'"
    assert rust_yaml_profile.mask_complete_profile(nested) is None
    monkeypatch.setattr(privacy, "MASKING_POLICY", privacy.MASKING_POLICY + 1)
    assert mask_for_upload(_TEXT) == _legacy(monkeypatch, _TEXT)


def test_actual_native_and_legacy_match_seeded_positive_and_negative_yaml(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_YAML_PROFILE_TEST_BINARY")
    runner = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not runner.is_file():
        pytest.skip("build and supply real sync clock to exercise strict YAML profile")
    monkeypatch.setattr(rust_yaml_profile, "bundled_helper", lambda _: runner)
    monkeypatch.setattr(rust_yaml_profile, "_MIN_CHARS", 0)
    monkeypatch.setattr(rust_yaml_profile, "_MIN_FIELDS", 1)
    rng = random.Random(52790)
    for _ in range(120):
        nl = rng.choice(("\n", "\r\n"))
        lines = []
        for _ in range(rng.randrange(1, 9)):
            q = rng.choice(("", "'", '"'))
            key = rng.choice(
                ("Api_Key", "passphrase", "secret_key", "client_secret", "REFRESH_TOKEN")
            )
            quote = rng.choice(("'", '"'))
            value = rng.choice((_SECRET, "undefined", "synthetic-value", "*************"))
            lines.append(f"{q}{key}{q} \t: {quote}{value}{quote} ")
            if rng.randrange(3) == 0:
                lines.extend(("", "---"))
        text = nl.join(lines) + nl
        if rng.randrange(2):
            header = rng.choice(("yaml", "yml"))
            text = f"{_FENCE}{header}{nl}{text}{_FENCE}{nl}"
        response = subprocess.run(
            [runner, "--mask-yaml-profile"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert response.stdout == _packet(text) and not response.stderr
        assert mask_for_upload(text).encode() == _legacy(monkeypatch, text).encode(), text

    negatives = (
        "unknown_key: 'synthetic-value'",
        "client_secret: synthetic-bare",
        "client_secret: 'short'",
        "client_secret: 'your_password_here'",
        "client_secret: 'synthetic-value' # comment",
        "client_secret: 'escaped''quote'",
        "client_secret: 'синтетик'",
        "password:\n  default: 'nested credential'",
        "  client_secret: 'non-root-key'",
    )
    for _ in range(84):
        text = rng.choice(("", _ROW)) + rng.choice(negatives) + "\n" + rng.choice(("", _ROW))
        assert rust_yaml_profile._profile(text) is None
        response = subprocess.run(
            [runner, "--mask-yaml-profile"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=False,
        )
        assert response.returncode != 0 and not response.stdout and not response.stderr
        assert mask_for_upload(text) == _legacy(monkeypatch, text)


def test_real_yml_field_in_archived_outbound_preserves_source(tmp_path, monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_YAML_PROFILE_TEST_BINARY")
    if not supplied:
        pytest.skip("build and supply real clock to verify archived YAML outbound")
    helper = Path(supplied).resolve()
    monkeypatch.setattr(rust_yaml_profile, "bundled_helper", lambda _: helper)
    baseline = _legacy(monkeypatch, _TEXT)
    native = rust_yaml_profile.mask_complete_profile
    routed = []

    def witness(raw):
        result = native(raw)
        if result is not None:
            routed.append(result)
        return result

    monkeypatch.setattr(rust_yaml_profile, "mask_complete_profile", witness)
    c = conversation()
    c["messages"][0]["text"] = _TEXT
    with Store(tmp_path / "synthetic-yaml.db") as store:
        key = store.ingest(c)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]["id"]
        routed.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(key)["messages"][0]["text"] == _TEXT
    assert routed == [baseline] and baseline in outbound and _TEXT not in outbound
