import itertools
import os
import random
import struct
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import (
    privacy,
    rust_env_profile,
    rust_json_profile,
    rust_mixed_profiles,
    rust_yaml_profile,
)
from ai_memory.segments import SegmentBuilder, mask_for_upload
from ai_memory.store import Store

_FENCE = chr(96) * 3
_KEY = "ghp_AbCdEfGhIjKlMnOpQrSt"
_MODULES = (rust_mixed_profiles, rust_env_profile, rust_json_profile, rust_yaml_profile)


def _block(language, body, nl="\n"):
    return f"{_FENCE}{language}{nl}{body}{nl}{_FENCE}{nl}"


_ENV = _block("env", f"API_KEY='{_KEY}'\r\n" * 170, "\r\n")
_YAML = _block("yml", "password: 'synthetic-yaml-value'\n" * 170)
_JSON = _block("json", "[" + ",".join(['{"secret":"synthetic-json-value"}'] * 170) + "]")
_TEXT = "\r\n" + _ENV + " \t\n" + _JSON + "\n" + _YAML


def _legacy(monkeypatch, text):
    with monkeypatch.context() as old:
        for module in _MODULES:
            old.setattr(module, "mask_complete_profile", lambda *_: None)
            old.setattr(module, "is_verified_masked_profile", lambda *_: False)
        return mask_for_upload(text)


def _packet(text):
    admitted = rust_mixed_profiles._profile(text)
    assert admitted is not None
    spans, _ = admitted
    return b"MVM1" + b"".join(
        struct.pack("<II", start, end) + b"*" * (end - start) for start, end in spans
    )


@pytest.fixture
def helper(monkeypatch, tmp_path):
    binary = tmp_path / "memory-rust-sync-clock"
    binary.touch()
    monkeypatch.setattr(rust_mixed_profiles, "bundled_helper", lambda _: binary)
    return binary


def test_mixed_small_sections_share_one_child_and_no_second_verification_scan(monkeypatch, helper):
    baseline = _legacy(monkeypatch, _TEXT)
    calls = []

    def invoke(args, **kwargs):
        assert args == [helper, "--mask-mixed-profiles"]
        assert kwargs["input"] == _TEXT.encode("ascii")
        for payload in (_KEY, "synthetic-json-value", "synthetic-yaml-value"):
            assert all(payload not in str(arg) for arg in args)
            assert all(payload not in value for value in kwargs["env"].values())
        calls.append(args)
        return subprocess.CompletedProcess(args, 0, _packet(_TEXT), b"")

    def should_not_enter(*args):
        pytest.fail("complete mixed profile re-entered a legacy detector")

    monkeypatch.setattr(rust_mixed_profiles.subprocess, "run", invoke)
    for name in ("_token_patterns", "_assignment_patterns", "_private_key_payload_spans"):
        monkeypatch.setattr(privacy, name, should_not_enter)
    masked = mask_for_upload(_TEXT)
    assert len(calls) == 1 and masked.encode() == baseline.encode()
    assert privacy.snapshot_sha256(masked) == privacy.snapshot_sha256(baseline)
    assert not privacy.find_sensitive(masked) and len(calls) == 1


@pytest.mark.parametrize("bad", ["missing-block", "coordinate", "literal", "timeout", "trailing"])
def test_unverified_replacement_falls_back_atomically(monkeypatch, helper, bad):
    baseline = _legacy(monkeypatch, _TEXT)
    calls = []

    def invoke(args, **kwargs):
        calls.append(args)
        packet = _packet(kwargs["input"].decode())
        if bad == "missing-block":
            packet = packet[: len(packet) // 2]
        elif bad == "coordinate":
            packet = packet[:4] + b"\xff" * 4 + packet[8:]
        elif bad == "literal":
            packet = packet[:-1] + b"x"
        elif bad == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        else:
            packet += b"x"
        return subprocess.CompletedProcess(args, 0, packet, b"")

    monkeypatch.setattr(rust_mixed_profiles.subprocess, "run", invoke)
    assert mask_for_upload(_TEXT) == baseline and len(calls) == 1


def test_unknown_context_and_policy_epoch_do_not_qualify(monkeypatch, helper):
    def should_not_enter(*args, **kwargs):
        pytest.fail("unsupported mixed profile invoked native helper")

    monkeypatch.setattr(rust_mixed_profiles.subprocess, "run", should_not_enter)
    variants = (
        _TEXT + "outside arbitrary archive prose\n",
        _ENV + "secret: 'synthetic-outside'\n" + _JSON + _YAML,
        _TEXT.replace("synthetic-yaml-value", "your_password_here", 1),
        _TEXT.replace("synthetic-json-value", "zqpK", 1),
        _TEXT.replace("synthetic-yaml-value", "field\n  YAML special context", 1),
        _TEXT.replace(f"{_FENCE}yml", f"{_FENCE}unknown", 1),
        _ENV * 4,
        _TEXT.rstrip()[: -len(_FENCE)],
    )
    for text in variants:
        assert rust_mixed_profiles.mask_complete_profile(text) is None
        assert mask_for_upload(text) == _legacy(monkeypatch, text)
    monkeypatch.setattr(privacy, "MASKING_POLICY", privacy.MASKING_POLICY + 1)
    assert mask_for_upload(_TEXT) == _legacy(monkeypatch, _TEXT)


def test_real_clock_permutations_small_sections_and_archive_outbound(monkeypatch, tmp_path):
    supplied = os.environ.get("MEMORY_RUST_MIXED_PROFILES_TEST_BINARY")
    helper = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not helper.is_file():
        pytest.skip("build and supply clock for mixed credential export parity")
    monkeypatch.setattr(rust_mixed_profiles, "bundled_helper", lambda _: helper)
    rng = random.Random(381074)
    with monkeypatch.context() as short:
        short.setattr(rust_mixed_profiles, "_MIN_CHARS", 0)
        short.setattr(rust_mixed_profiles, "_MIN_FIELDS", 1)
        for order in itertools.permutations(("env", "json", "yaml")):
            for _ in range(8):
                nl = rng.choice(("\n", "\r\n"))
                variants = (
                    f"api_key='{_KEY}'",
                    f'{{"api_key":"{_KEY}"}}',
                    f"api_key: '{_KEY}'",
                )
                body = {
                    kind: value
                    for kind, value in zip(("env", "json", "yaml"), variants, strict=True)
                }
                data = nl.join(_block(kind, body[kind], nl) for kind in order[: rng.choice((2, 3))])
                result = subprocess.run(
                    [helper, "--mask-mixed-profiles"],
                    input=data.encode(),
                    capture_output=True,
                    timeout=2,
                    check=True,
                )
                assert result.stdout == _packet(data) and not result.stderr
                assert mask_for_upload(data) == _legacy(monkeypatch, data)

        bad_section = (
            _block("shell", "API_KEY='synthetic-value'"),
            _block("yaml", "secret:\n  default: 'synthetic-nested-value'"),
            _block("json", '{"api_key":"small"}'),
            _block("dotenv", "API_KEY='your_secret_here'"),
            f"{_FENCE}yaml\nsecret: 'synthetic-unclosed'\n",
            "ordinary prose outside a complete typed section\n",
        )
        for _ in range(84):
            valid_env = _block("env", f"API_KEY='{_KEY}'", rng.choice(("\n", "\r\n")))
            valid_json = _block("json", '{"secret":"synthetic-value"}')
            data = valid_env + rng.choice(bad_section) + valid_json
            assert rust_mixed_profiles._profile(data) is None
            result = subprocess.run(
                [helper, "--mask-mixed-profiles"],
                input=data.encode(),
                capture_output=True,
                timeout=2,
                check=False,
            )
            assert result.returncode != 0 and not result.stdout and not result.stderr
            assert mask_for_upload(data) == _legacy(monkeypatch, data)
    baseline = _legacy(monkeypatch, _TEXT)
    actual = rust_mixed_profiles.mask_complete_profile
    seen = []

    def witness(text):
        output = actual(text)
        if output is not None:
            seen.append(output)
        return output

    monkeypatch.setattr(rust_mixed_profiles, "mask_complete_profile", witness)
    c = conversation()
    c["messages"][0]["text"] = _TEXT
    with Store(tmp_path / "synthetic-mixed.db") as store:
        key = store.ingest(c)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]["id"]
        seen.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(key)["messages"][0]["text"] == _TEXT
    assert seen == [baseline] and baseline in outbound and _TEXT not in outbound
