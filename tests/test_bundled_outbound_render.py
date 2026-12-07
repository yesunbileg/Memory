import json
import os
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import rust_outbound_render
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


@pytest.mark.parametrize("schema", [1, 2])
def test_masked_segment_ordinary_render_uses_rust(tmp_path, monkeypatch, schema):
    binary = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not binary:
        pytest.skip("requires the compiled native CLI")
    observed = []
    saved = subprocess.run
    prefix = "sk-" + "SyntheticLongTokenX" * 3
    base = conversation()["messages"][0]

    def invoke(args, **kwargs):
        assert args == [Path(binary), "--render-masked-outbound"]
        assert prefix.encode() not in kwargs["input"]
        output = saved(args, **kwargs)
        assert output.returncode == 0
        assert output.stderr == b""
        assert prefix.encode() not in output.stdout
        if json.loads(kwargs["input"])["version"] != 6:
            observed.append(output.stdout)
        return output

    monkeypatch.setattr(rust_outbound_render, "bundled_helper", lambda _: None)
    with Store(tmp_path / "render.sqlite") as store:
        for c in range(2):
            source = conversation(external_id=f"fixture-{c}", title=f"Монгол 🌿 {c}")
            source["messages"] = [
                {
                    **base,
                    "native_id": f"fixture-{c}-{i}",
                    "sequence": i + 1,
                    "text": f"Unicode Монгол 🌿 {c}.{i}\r\n api_key={prefix}",
                }
                for i in range(10)
            ]
            store.ingest(source)
        builder = SegmentBuilder(store)
        seg = builder.build()[0]["id"]
        expected = builder.render_outbound(seg, schema=schema)
        assert prefix not in expected
        monkeypatch.setattr(rust_outbound_render, "bundled_helper", lambda _: Path(binary))
        monkeypatch.setattr(subprocess, "run", invoke)
        assert builder.render_outbound(seg, schema=schema) == expected
        assert observed == [expected.encode()]


_UNICODE_PLAIN = (
    "Ердийн мэдээ:\u2003“Өнөөдөр өдөр сайхан байлаа.”\r\n"
    "Маргааш өглөө уулзаж, хамтдаа ажлаа тайван үргэлжлүүлье."
)
_RISKY_BODY = 'Нууц үг нь "synthetic-sensitive-value" шүү. ' + _UNICODE_PLAIN
_BODY_ADMISSION = "cae90a0f239d52d0f3e77bb7b8d54c894e364d5ca501356c7e9d11bc9464289e"


def _renderer_binary():
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires the compiled native CLI")
    return Path(supplied).resolve()


def test_normal_render_batches_unicode_negative_authority(tmp_path, monkeypatch):
    import json

    from ai_memory import segments

    binary = _renderer_binary()
    base = conversation()["messages"][0]
    bodies = [_UNICODE_PLAIN + f" Өдөр {i}." for i in range(19)] + [_RISKY_BODY]
    source = conversation(external_id="unicode-prose-batch")
    source["messages"] = [
        {**base, "native_id": f"prose-{i}", "sequence": i + 1, "text": text}
        for i, text in enumerate(bodies)
    ]
    seen_packets = []
    mask_calls = []
    old_mask = segments.mask_for_upload
    old_run = subprocess.run

    class Calls:
        TimeoutExpired = subprocess.TimeoutExpired

        @staticmethod
        def run(args, **kwargs):
            assert args == [binary, "--render-masked-outbound"]
            assert b"synthetic-sensitive-value" not in kwargs["input"]
            packet = json.loads(kwargs["input"])
            if packet["version"] != 6:
                seen_packets.append(packet)
            return old_run(args, **kwargs)

    def mask(text):
        mask_calls.append(text)
        return old_mask(text)

    monkeypatch.setattr(rust_outbound_render, "bundled_helper", lambda _: None)
    with Store(tmp_path / "unicode-prose.db") as store:
        archive_id = store.ingest(source)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]["id"]
        original = builder.render_outbound(segment)
        monkeypatch.setattr(rust_outbound_render, "bundled_helper", lambda _: binary)
        monkeypatch.setattr(rust_outbound_render, "subprocess", Calls)
        monkeypatch.setattr(segments, "mask_for_upload", mask)
        assert builder.render_outbound(segment).encode() == original.encode()
        assert [m["text"] for m in store.get_conversation(archive_id)["messages"]] == bodies

        assert len(seen_packets) == 1
        packet = seen_packets[0]
        assert packet["version"] == 2 and packet["proof_policy"] == _BODY_ADMISSION
        assert [m["body_admission"] for m in packet["messages"]] == (
            ["prove_plain"] * 19 + ["owner_masked"]
        )
        assert not set(bodies[:-1]).intersection(mask_calls)
        assert _RISKY_BODY in mask_calls
        assert "synthetic-sensitive-value" not in original

        # Old helpers reject a version they don't understand; Python masking
        # and rendering still work and cannot use the rejected plaintext.
        def old_helper(args, **kwargs):
            seen_packets.append(json.loads(kwargs["input"]))
            return subprocess.CompletedProcess(args, 1, b"", b"")

        monkeypatch.setattr(Calls, "run", old_helper)
        mask_calls.clear()
        assert builder.render_outbound(segment).encode() == original.encode()
        assert set(bodies).issubset(mask_calls)


def _packet(body):
    return {
        "version": 2,
        "schema": 2,
        "segment_id": "SEG-001",
        "receipt": "a" * 64,
        "proof_policy": _BODY_ADMISSION,
        "metadata": [
            {
                "id": "CG-0000000000000001",
                "platform": "chatgpt",
                "title": "owner-masked",
                "created_at": None,
                "updated_at": None,
                "models": [],
            }
        ],
        "messages": [
            {
                "conversation_id": "CG-0000000000000001",
                "sequence": 0,
                "heading": "### User",
                "body": body,
                "body_admission": "prove_plain",
            }
        ],
    }


def _native_packet(binary, obj):
    import json

    return subprocess.run(
        [binary, "--render-masked-outbound"],
        input=json.dumps(obj, ensure_ascii=False).encode(),
        capture_output=True,
        timeout=3,
        check=False,
    )


@pytest.mark.parametrize(
    "body",
    [
        _RISKY_BODY,
        "Мэдээ: \u0301combining marks",
        "Мэдээ: \u2028new line",
        "Мэдээ: Ã not an audited alphabet member",
        "Мэдээ: \u001cnonstandard whitespace",
        'Мэдээ: "escaped\\quote"',
        "  raw-indentation",
        "\u2003native Unicode indentation",
        "cfg:api:token-ish",
        "Plain docs: https://example.invalid",
        "Phrase: AbC0DEF01234GhI5jK6789lMNOPq",
        "Phrase: ЖeyJAbCdEfGhIjKlM.Ab0123456789_.Kl9876543210-",
        "АПИ ТҮЛХҮҮР: “not cleared by this proof”",
        "Жирийн өгүүлбэр. " * 5000,
    ],
)
def test_native_proof_refuses_unsafe_or_unadmitted_text_without_output(body):
    result = _native_packet(_renderer_binary(), _packet(body))
    assert result.returncode != 0 and not result.stdout and not result.stderr


def test_v2_tag_and_proof_cannot_silently_be_omitted():
    from copy import deepcopy

    binary = _renderer_binary()
    packet = _packet(_UNICODE_PLAIN)
    valid = _native_packet(binary, packet)
    assert valid.returncode == 0 and _UNICODE_PLAIN.encode() in valid.stdout
    for fault in ("old_version", "wrong_policy", "unmarked_sibling", "null_sibling"):
        trial = deepcopy(packet)
        if fault == "old_version":
            trial["version"] = 1
        elif fault == "wrong_policy":
            trial["proof_policy"] = "0" * 64
        else:
            sibling = dict(trial["messages"][0], sequence=1, body=_RISKY_BODY)
            if fault == "null_sibling":
                sibling["body_admission"] = None
            else:
                sibling.pop("body_admission")
            trial["messages"].append(sibling)
        rejected = _native_packet(binary, trial)
        assert rejected.returncode != 0 and not rejected.stdout and not rejected.stderr


def test_unicode_plain_admission_matches_canonical_full_masking(monkeypatch):
    import random

    from ai_memory import privacy, rust_residual_proof
    from ai_memory.segments import mask_for_upload

    binary = _renderer_binary()
    rng = random.Random(537)
    alphabet = ("Ахиц", "сайн", "Өнөөдөр", "уулзалт", "green", "жишээ", "Ёс", "Үд", "34", "quiet")
    spaces = (" ", "\u00a0", "\u2002", "\u2003", "\u2009")
    bad = ("нууц үг нь", "API түлхүүр", "ЖeyJ", "\u0301", "\u2028", "\x1f", "mysql", "curl")
    valid = 0
    with monkeypatch.context() as canonical:
        canonical.setattr(rust_residual_proof, "clear_prose", lambda _: False)
        canonical.setattr(privacy, "_clean_prose_scope", lambda _: None)
        for i in range(240):
            space = rng.choice(spaces)
            words = space.join(rng.choices(alphabet, k=rng.randrange(8, 24)))
            tail = ("—", "…", "”", "’", ".", "!", "?")[i % 7]
            body = f"Сайхан өдөр:{space}“{words}{tail}\r\nТайван өдөр байлаа."
            if i % 4 == 0:
                body += rng.choice(bad)
            result = _native_packet(binary, _packet(body))
            if result.returncode != 0:
                assert not result.stdout and not result.stderr
                continue
            assert result.stderr == b""
            assert body.encode() in result.stdout
            assert privacy.find_sensitive(body) == []
            assert mask_for_upload(body).encode() == body.encode()
            valid += 1
    assert valid == 180
