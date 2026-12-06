import os
import random
import struct
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import privacy, rust_env_profile
from ai_memory.segments import SegmentBuilder, mask_for_upload
from ai_memory.store import Store

_FENCE = chr(96) * 3
_SECRET = "ghp_AbCdEfGhIjKlMnOpQrSt"
_ROW = f"API_KEY = '{_SECRET}'\r\n\trefresh_token = synthetic-refresh-value\r\n"
_TEXT = f"{_FENCE}env\r\n" + _ROW * 4_200 + f"{_FENCE}\r\n"
_RECORD = struct.Struct("<II")


def _legacy(monkeypatch, text):
    with monkeypatch.context() as context:
        context.setattr(rust_env_profile, "mask_complete_profile", lambda *_: None)
        context.setattr(rust_env_profile, "is_verified_masked_profile", lambda *_: False)
        return mask_for_upload(text)


def _packet(text):
    rows = rust_env_profile._profile(text)
    assert rows is not None
    spans, _ = rows
    return b"EVM1" + b"".join(
        _RECORD.pack(start, end) + b"*" * (end - start) for start, end in spans
    )


@pytest.fixture
def helper(monkeypatch, tmp_path):
    executable = tmp_path / "memory-rust-sync-clock"
    executable.touch()
    monkeypatch.setattr(rust_env_profile, "bundled_helper", lambda _: executable)
    return executable


def test_admitted_field_does_not_run_any_legacy_recognizer_or_second_child(monkeypatch, helper):
    old = _legacy(monkeypatch, _TEXT)
    observed = []

    def invoke(args, **kwargs):
        assert args == [helper, "--mask-env-profile"]
        assert _SECRET not in repr(args) and _SECRET not in repr(kwargs["env"])
        text = kwargs["input"].decode("ascii")
        assert text == _TEXT
        observed.append(args)
        return subprocess.CompletedProcess(args, 0, _packet(text), b"")

    def should_not_scan(*args):
        pytest.fail("qualified complete dotenv profile reached legacy detector")

    monkeypatch.setattr(rust_env_profile.subprocess, "run", invoke)
    for name in ("_token_patterns", "_assignment_patterns", "_private_key_payload_spans"):
        monkeypatch.setattr(privacy, name, should_not_scan)
    result = mask_for_upload(_TEXT)
    assert len(observed) == 1 and result.encode() == old.encode()
    assert privacy.snapshot_sha256(result) == privacy.snapshot_sha256(old)
    assert not privacy.find_sensitive(result)
    assert len(observed) == 1


@pytest.mark.parametrize("bad", ["omission", "wrong-coordinate", "literal", "extra", "timeout"])
def test_forged_incomplete_or_failed_reply_cannot_suppress_original_policy(
    monkeypatch, helper, bad
):
    old = _legacy(monkeypatch, _TEXT)
    calls = []

    def invoke(args, **kwargs):
        calls.append(args)
        if bad == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        reply = _packet(kwargs["input"].decode())
        if bad == "omission":
            reply = b"EVM1"
        elif bad == "wrong-coordinate":
            reply = reply[:4] + b"\0" * 4 + reply[8:]
        elif bad == "literal":
            reply = reply[:-1] + b"x"
        else:
            reply += b"x"
        return subprocess.CompletedProcess(args, 0, reply, b"")

    monkeypatch.setattr(rust_env_profile.subprocess, "run", invoke)
    assert mask_for_upload(_TEXT) == old
    assert len(calls) == 1


def test_ambiguous_or_mixed_profile_never_launches_native(monkeypatch, helper):
    def should_not_run(*args, **kwargs):
        pytest.fail("unsupported dotenv profile launched the helper")

    monkeypatch.setattr(rust_env_profile.subprocess, "run", should_not_run)
    variants = (
        _TEXT + "ordinary trailing Markdown\n",
        _TEXT.replace(
            "refresh_token = synthetic-refresh-value", "export REFRESH_TOKEN=synthetic-value", 1
        ),
        _TEXT.replace(
            "refresh_token = synthetic-refresh-value", "REFRESH_TOKEN=your_token_here", 1
        ),
        _TEXT.replace("refresh_token = synthetic-refresh-value", "REFRESH_TOKEN=undefined", 1),
        _TEXT.replace("refresh_token = synthetic-refresh-value", 'REFRESH_TOKEN="нууц-үг"', 1),
        _TEXT.replace(
            "refresh_token = synthetic-refresh-value", "REFRESH_TOKEN=value # comment", 1
        ),
    )
    for text in variants:
        assert rust_env_profile.mask_complete_profile(text) is None
        assert _SECRET not in mask_for_upload(text)


def test_actual_native_and_independent_replay_on_random_profiles(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_ENV_PROFILE_TEST_BINARY")
    helper = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not helper.is_file():
        pytest.skip("build and supply real bundled clock to exercise complete env masking")
    monkeypatch.setattr(rust_env_profile, "bundled_helper", lambda _: helper)
    rendered = mask_for_upload(_TEXT)
    assert rendered == _legacy(monkeypatch, _TEXT)
    monkeypatch.setattr(rust_env_profile, "_MIN_CHARS", 0)
    monkeypatch.setattr(rust_env_profile, "_MIN_ROWS", 1)
    rng = random.Random(740913)
    for _ in range(120):
        newline = rng.choice(("\n", "\r\n"))
        rows = []
        for j in range(rng.randrange(1, 12)):
            name = rng.choice(
                ("PASSWORD", "passwd", "PassPhrase", "API_KEY", "auth_token", "CLIENT_SECRET")
            )
            quote = rng.choice(("", "'", '"'))
            value = rng.choice(
                (
                    _SECRET,
                    "synthetic-value-Alpha",
                    "*************",
                    "token09-fixture",
                    "a_very_long_non_provider_secret",
                    "synthetic-masked-********",
                )
            )
            rows.append(
                f"{name} \t= {quote}{value}{quote}" + (newline if j % 3 else "  " + newline)
            )
        text = "".join(rows)
        if rng.randrange(2):
            text = (
                f"{_FENCE}dotenv{newline}" + text + _FENCE + (newline if rng.randrange(2) else "")
            )
        assert rust_env_profile._profile(text) is not None
        result = subprocess.run(
            [helper, "--mask-env-profile"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert result.stdout == _packet(text) and not result.stderr
        assert mask_for_upload(text) == _legacy(monkeypatch, text)

    negatives = (
        "refresh_token=your_token_here",
        "PASSWORD=undefined",
        "AUTH_TOKEN='small'",
        "API_KEY='synthetic-value' # comment",
        "export API_KEY=synthetic-value",
        'CLIENT_SECRET="нууц-үг"',
        "password=$(get_password)",
        "Authorization: Bearer synthetic-token",
        "ordinary non-credential note 🧪",
    )
    for _ in range(80):
        newline = rng.choice(("\n", "\r\n"))
        text = (
            rng.choice(("", f"API_KEY='{_SECRET}'{newline}"))
            + rng.choice(negatives)
            + newline
            + rng.choice(("", f"AUTH_TOKEN=synthetic-value{newline}"))
        )
        assert rust_env_profile._profile(text) is None
        result = subprocess.run(
            [helper, "--mask-env-profile"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=False,
        )
        assert result.returncode != 0 and not result.stdout and not result.stderr
        assert mask_for_upload(text) == _legacy(monkeypatch, text)


def test_real_env_profile_reaches_normal_archived_outbound_segment(tmp_path, monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_ENV_PROFILE_TEST_BINARY")
    if not supplied:
        pytest.skip("build and supply real bundled clock for archived native outbound")
    helper = Path(supplied).resolve()
    monkeypatch.setattr(rust_env_profile, "bundled_helper", lambda _: helper)
    text = _ROW * 400  # admitted ordinary export, not a specially tagged fixture route
    expected = _legacy(monkeypatch, text)
    invoked = []
    actual = rust_env_profile.mask_complete_profile

    def witness(raw):
        result = actual(raw)
        if result is not None:
            invoked.append((raw, result))
        return result

    monkeypatch.setattr(rust_env_profile, "mask_complete_profile", witness)
    c = conversation()
    c["messages"][0]["text"] = text
    with Store(tmp_path / "synthetic.db") as store:
        key = store.ingest(c)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]["id"]
        invoked.clear()
        outbound = builder.render_outbound(segment)
        source = store.get_conversation(key)["messages"][0]["text"]
    assert invoked == [(text, expected)]
    assert source == text and expected in outbound and text not in outbound


def test_profile_disabled_when_current_policy_epoch_changes(monkeypatch):
    def should_not_run(*args):
        pytest.fail("old profile certificate cannot authorize a new policy epoch")

    old = _legacy(monkeypatch, _TEXT)
    monkeypatch.setattr(privacy, "MASKING_POLICY", privacy.MASKING_POLICY + 1)
    monkeypatch.setattr(rust_env_profile, "mask_complete_profile", should_not_run)
    monkeypatch.setattr(rust_env_profile, "is_verified_masked_profile", should_not_run)
    assert mask_for_upload(_TEXT) == old
