import json
import os
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import rust_raw_outbound
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


@pytest.mark.parametrize("schema", [1, 2])
def test_raw_segment_ordinary_render_uses_rust(tmp_path, monkeypatch, schema):
    binary = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not binary:
        pytest.skip("requires the compiled native CLI")
    observed = []
    saved = rust_raw_outbound._run_local_rust
    prefix = "sk-" + "SyntheticLongTokenX" * 3
    base = conversation()["messages"][0]

    bodies = []

    def invoke(args, **kwargs):
        assert args == [binary, "--render-raw-outbound"]
        packet = json.loads(kwargs["request"])
        assert packet["version"] == 4 and packet["schema"] == schema
        assert [m["body"] for m in packet["messages"]] == bodies
        output = saved(args, **kwargs)
        observed.append(output)
        return output

    monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: None)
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
            bodies.extend(m["text"] for m in source["messages"])
            store.ingest(source)
        builder = SegmentBuilder(store)
        seg = builder.build()[0]["id"]
        expected = builder.render_outbound(seg, schema=schema)
        assert all(body in expected for body in bodies)
        assert "masking_policy: 4" in expected
        monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: Path(binary))
        monkeypatch.setattr(rust_raw_outbound, "_run_local_rust", invoke)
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


def test_normal_raw_render_batches_unicode_without_scans(tmp_path, monkeypatch):
    from ai_memory import privacy, segments

    binary = _renderer_binary()
    base = conversation()["messages"][0]
    bodies = [_UNICODE_PLAIN + f" Өдөр {i}." for i in range(19)] + [_RISKY_BODY]
    source = conversation(external_id="unicode-prose-batch")
    source["messages"] = [
        {**base, "native_id": f"prose-{i}", "sequence": i + 1, "text": text}
        for i, text in enumerate(bodies)
    ]
    seen_packets = []
    old_run = rust_raw_outbound._run_local_rust

    def run(args, **kwargs):
        assert args == [str(binary), "--render-raw-outbound"]
        seen_packets.append(json.loads(kwargs["request"]))
        return old_run(args, **kwargs)

    def forbidden(*args, **kwargs):
        pytest.fail("outbound invoked masking or sensitive-data scanning")

    monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: None)
    with Store(tmp_path / "unicode-prose.db") as store:
        archive_id = store.ingest(source)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]["id"]
        for module, name in ((segments, "mask_for_upload"), (segments, "redact_sensitive"),
                             (segments, "find_sensitive"), (privacy, "redact_sensitive"),
                             (privacy, "find_sensitive")):
            monkeypatch.setattr(module, name, forbidden)
        original = builder.render_outbound(segment)
        assert all(body in original for body in bodies)
        monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: binary)
        monkeypatch.setattr(rust_raw_outbound, "_run_local_rust", run)
        assert builder.render_outbound(segment).encode() == original.encode()
        assert [m["text"] for m in store.get_conversation(archive_id)["messages"]] == bodies
        assert len(seen_packets) == 1
        packet = seen_packets[0]
        assert packet["version"] == 4 and "proof_policy" not in packet
        assert [m["body"] for m in packet["messages"]] == bodies
        assert all("body_admission" not in m for m in packet["messages"])

        # A selected incompatible helper must not silently retry or fall back.
        def old_helper(args, **kwargs):
            seen_packets.append(json.loads(kwargs["request"]))
            return b""

        monkeypatch.setattr(rust_raw_outbound, "_run_local_rust", old_helper)
        with pytest.raises(rust_raw_outbound.RawOutboundRenderError):
            builder.render_outbound(segment)
        assert len(seen_packets) == 2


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
