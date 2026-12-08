import json
import os
import random
import struct
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import privacy, rust_env_profile, rust_json_profile
from ai_memory.segments import SegmentBuilder, mask_for_upload
from ai_memory.store import Store

_FENCE = chr(96) * 3
_KEY = "ghp_AbCdEfGhIjKlMnOpQrSt"
_ITEM = f'{{"api_key":"{_KEY}","client_secret":"synthetic-and-value"}}'
_TEXT = f"{_FENCE}json\r\n[" + ",\r\n".join([_ITEM] * 750) + f"]\r\n{_FENCE}\r\n"


def _legacy(monkeypatch, text):
    with monkeypatch.context() as old:
        for module in (rust_env_profile, rust_json_profile):
            old.setattr(module, "mask_complete_profile", lambda *_: None)
            old.setattr(module, "is_verified_masked_profile", lambda *_: False)
        return mask_for_upload(text)


def _packet(text):
    admitted = rust_json_profile._profile(text)
    assert admitted is not None
    rows, _ = admitted
    return b"JVM1" + b"".join(
        struct.pack("<II", start, end) + b"*" * (end - start) for start, end in rows
    )


@pytest.fixture
def helper(monkeypatch, tmp_path):
    binary = tmp_path / "memory-rust-sync-clock"
    binary.touch()
    monkeypatch.setattr(rust_json_profile, "bundled_helper", lambda _: binary)
    return binary


def test_qualified_json_object_array_skips_all_legacy_detectors_and_preserves_format(
    monkeypatch, helper
):
    baseline = _legacy(monkeypatch, _TEXT)
    calls = []

    def run(args, **kwargs):
        assert args == [helper, "--mask-json-credentials"]
        assert _KEY not in repr(args) and _KEY not in repr(kwargs["env"])
        raw = kwargs["input"].decode()
        assert raw == _TEXT
        calls.append(args)
        return subprocess.CompletedProcess(args, 0, _packet(raw), b"")

    def unexpected(*args):
        pytest.fail("certified complete JSON profile reached a legacy scanner")

    monkeypatch.setattr(rust_json_profile.subprocess, "run", run)
    for name in ("_token_patterns", "_assignment_patterns", "_private_key_payload_spans"):
        monkeypatch.setattr(privacy, name, unexpected)
    masked = mask_for_upload(_TEXT)
    assert len(calls) == 1 and masked.encode() == baseline.encode()
    assert privacy.snapshot_sha256(masked) == privacy.snapshot_sha256(baseline)
    assert not privacy.find_sensitive(masked)
    assert len(calls) == 1


@pytest.mark.parametrize("bad", ["offset", "omission", "bytes", "timeout", "trailer"])
def test_any_incomplete_native_json_packet_reverts_to_exact_legacy(monkeypatch, helper, bad):
    baseline = _legacy(monkeypatch, _TEXT)
    calls = []

    def run(args, **kwargs):
        calls.append(args)
        packet = _packet(kwargs["input"].decode())
        if bad == "offset":
            packet = packet[:4] + bytes(4) + packet[8:]
        elif bad == "omission":
            packet = b"JVM1"
        elif bad == "bytes":
            packet = packet[:-1] + b"x"
        elif bad == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        else:
            packet += b"x"
        return subprocess.CompletedProcess(args, 0, packet, b"")

    monkeypatch.setattr(rust_json_profile.subprocess, "run", run)
    assert mask_for_upload(_TEXT) == baseline
    assert len(calls) == 1


def test_ambiguous_context_unsupported_types_and_policy_mismatch_keep_legacy(monkeypatch, helper):
    def should_not_run(*args, **kwargs):
        pytest.fail("unsupported or stale JSON should not invoke a child")

    monkeypatch.setattr(rust_json_profile.subprocess, "run", should_not_run)
    variants = (
        _TEXT.replace(_ITEM, '{"api_key":"synthetic-token","extra":"benign-property"}', 1),
        _TEXT.replace(_ITEM, '{"client_secret":"your_token_here"}', 1),
        _TEXT.replace(_ITEM, '{"client_secret":{"password":"synthetic-token"}}', 1),
        _TEXT.replace(_ITEM, '{"client_secret":"нууц-үг"}', 1),
        _TEXT.replace(_ITEM, '{"client_secret":"escaped\\u005fvalue"}', 1),
        _TEXT.replace(
            _ITEM, '{\n"client_secret":"synthetic-and-value", "api_key":"later-token"\n}', 1
        ),
        _TEXT + "non-export suffix\n",
    )
    for text in variants:
        assert rust_json_profile.mask_complete_profile(text) is None
        assert mask_for_upload(text) == _legacy(monkeypatch, text)
    monkeypatch.setattr(privacy, "MASKING_POLICY", privacy.MASKING_POLICY + 1)
    assert mask_for_upload(_TEXT) == _legacy(monkeypatch, _TEXT)


def test_real_native_fenced_arrays_duplicate_keys_and_random_structures(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_JSON_PROFILE_TEST_BINARY")
    runner = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not runner.is_file():
        pytest.skip("build and supply real clock for JSON credential parity")
    monkeypatch.setattr(rust_json_profile, "bundled_helper", lambda _: runner)
    monkeypatch.setattr(rust_json_profile, "_MIN_CHARS", 0)
    monkeypatch.setattr(rust_json_profile, "_MIN_FIELDS", 1)
    rng = random.Random(44592)
    for _ in range(126):
        items = []
        nl = rng.choice(("\n", "\r\n", "\r"))
        for _ in range(rng.randrange(1, 6)):
            pairs = [
                (
                    rng.choice(("password", "API_KEY", "auth_token", "CLIENT_SECRET", "secret")),
                    rng.choice((_KEY, "synthetic-value-and-ops", "undefined", "*************")),
                )
                for _ in range(rng.randrange(1, 7))
            ]
            # Deliberately keep duplicated keys textually rather than asking a
            # JSON object loader that may collapse duplicates.
            connected = [f"{json.dumps(key)} : {json.dumps(value)}" for key, value in pairs]
            items.append(
                "{" + ", ".join(connected) + "}"
                if rng.randrange(2)
                else "{" + nl + ("," + nl).join(connected) + nl + "}"
            )
        text = items[0] if len(items) == 1 else "[" + ("," + nl).join(items) + "]"
        if rng.randrange(2):
            text = f"{_FENCE}json\r\n" + text + "\r\n" + _FENCE + "\r\n"
        assert rust_json_profile._profile(text) is not None
        result = subprocess.run(
            [runner, "--mask-json-credentials"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert result.stdout == _packet(text) and not result.stderr
        assert mask_for_upload(text).encode() == _legacy(monkeypatch, text).encode(), text

    malformed_profiles = (
        '{"api_key":"synthetic-value","unqualified":"synthetic-value"}',
        '{"api_key": "your_token_here"}',
        '{"secret": "abcd"}',
        '{"api_key":"synthetic-value",}',
        '{"api_key":{"auth_token":"synthetic-value"}}',
        '{"api_key": ["synthetic-value"]}',
        '{"api_key": "synthetic\\u002dvalue"}',
        '{"api_key": "синтетик-term"}',
        '{\n"secret": "some-and-value","api_key": "second-secret"\n}',
        '{"api_key":\n"synthetic-value"}',
    )
    for _ in range(84):
        item = rng.choice(malformed_profiles)
        text = rng.choice((item, "[" + _ITEM + "," + item + "]"))
        assert rust_json_profile._profile(text) is None
        result = subprocess.run(
            [runner, "--mask-json-credentials"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=False,
        )
        assert result.returncode != 0 and not result.stdout and not result.stderr
        assert mask_for_upload(text).encode() == _legacy(monkeypatch, text).encode()


def test_json_profile_reaches_real_archived_markdown_outbound_without_rewriting_source(
    tmp_path, monkeypatch
):
    supplied = os.environ.get("MEMORY_RUST_JSON_PROFILE_TEST_BINARY")
    if not supplied:
        pytest.skip("build and supply real clock for archive outbound qualification")
    helper = Path(supplied).resolve()
    monkeypatch.setattr(rust_json_profile, "bundled_helper", lambda _: helper)
    original = _TEXT
    expected = _legacy(monkeypatch, original)
    actual = rust_json_profile.mask_complete_profile
    routes = []

    def witness(text):
        result = actual(text)
        if result is not None:
            routes.append(result)
        return result

    monkeypatch.setattr(rust_json_profile, "mask_complete_profile", witness)
    c = conversation()
    c["messages"][0]["text"] = original
    with Store(tmp_path / "synthetic.json.db") as store:
        archive_key = store.ingest(c)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]["id"]
        routes.clear()
        outbound = builder.render_outbound(segment)
        restore = store.get_conversation(archive_key)["messages"][0]["text"]
    assert routes == [expected]
    assert restore == original and expected in outbound and original not in outbound
