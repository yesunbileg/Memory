import itertools
import random
import re

import pytest

from ai_memory import clean_prose, privacy
from ai_memory.segments import mask_for_upload

_PLAIN = "# Archive 12\nMongol тэмдэглэл Өрөө 45! Ordinary notes about files.\n" * 88
_ENTROPY = "aBc1DeF2gHi3JkL4mNo5PqR6sTu7Vw-"


def _legacy(monkeypatch, text):
    with monkeypatch.context() as old:
        old.setattr(privacy, "_clean_prose_scope", lambda _: None)
        return privacy.find_sensitive(text), privacy.redact_sensitive(text), mask_for_upload(text)


def test_verified_scope_skips_every_full_scanner_and_child(monkeypatch):
    def unexpected(*args):
        pytest.fail("verified clean prose reached a legacy scanner")

    assert clean_prose.entropy_only(_PLAIN) is False
    for name in (
        "_token_patterns",
        "_assignment_patterns",
        "_private_key_payload_spans",
        "_entropy_spans",
    ):
        monkeypatch.setattr(privacy, name, unexpected)
    assert mask_for_upload(_PLAIN) == _PLAIN
    assert not privacy.find_sensitive(_PLAIN)


def test_admitted_possible_entropy_still_uses_original_masking(monkeypatch):
    text = _PLAIN + "\n" + _ENTROPY + "\nEND."
    legacy = _legacy(monkeypatch, text)
    assert clean_prose.entropy_only(text) is True
    assert privacy.find_sensitive(text) == legacy[0] == ["credential_entropy"]
    assert privacy.redact_sensitive(text) == legacy[1]
    assert mask_for_upload(text) == legacy[2]
    assert _ENTROPY not in legacy[2]


@pytest.mark.parametrize(
    "suffix, label",
    [
        ("AKIAABCDEFGHIJKLMNOP", "api_key"),
        ("AIzaAbCdEfGh12", "api_key"),
        ("sk-AbCdEfGhIjKlMnOpQrSt", "api_key"),
        ("xoxb-AbCdEfGhIj", "api_key"),
        ("ya29.AbCdEfGh12", "api_key"),
        ("SG.AbCdEfGhIjKl.AbCdEfGhIjKlMnOp", "api_key"),
        ("hvs.AbCdEfGhIjKlMnOpQrSt", "api_key"),
        ("glpat-AbCdEfGh12", "api_key"),
        ("eyJabcdefghijkl.abcdefghijkl.abcdefghijkl", "jwt"),
        ("mysql -uuser -psynthetic-example", "database_password_flag"),
        ("mariadb -uuser -psynthetic-example", "database_password_flag"),
        ("create user sample password synthetic-example", "sql_password"),
        ("-----BEGIN PRIVATE KEY-----\nsecret lines", "private_key"),
        ("нууц үг нь 'зохиомол-нууц'", "credential_assignment"),
        ('client_secret="synthetic-example"', "credential_assignment"),
        ("SID=synthetic-cookie", "google_cookie"),
        ("https://example.invalid/?token=synthetic-token", "credential_query"),
    ],
)
def test_known_escape_hatches_reach_full_policy(monkeypatch, suffix, label):
    text = _PLAIN + "\n" + suffix
    assert clean_prose.entropy_only(text) is None
    legacy = _legacy(monkeypatch, text)
    assert label in legacy[0]
    assert (
        privacy.find_sensitive(text),
        privacy.redact_sensitive(text),
        mask_for_upload(text),
    ) == legacy


def test_unsupported_characters_or_changed_policy_never_activate(monkeypatch):
    for ch in "=:_@/&\\'\"{}<>🧪ſẞ\u0085" + chr(96):
        assert clean_prose.entropy_only(_PLAIN + ch) is None
    monkeypatch.setattr(privacy, "MASKING_POLICY", privacy.MASKING_POLICY + 1)
    assert privacy._clean_prose_scope(_PLAIN) is None
    monkeypatch.setattr(privacy, "MASKING_POLICY", clean_prose.MASKING_POLICY)
    monkeypatch.setattr(privacy, "_LONG_TOKEN", re.compile(r"[A-Z0-9]{16,}", re.I))
    assert privacy._clean_prose_scope(_PLAIN) is None


def test_seeded_exact_scope_matches_legacy_over_boundaries_and_unicode(monkeypatch):
    monkeypatch.setattr(clean_prose, "_MIN_CHARS", 0)
    rng = random.Random(591867)
    units = (
        "Обзор баримт 12",
        "Title paragraph",
        "АӨҮүё ٠١",
        "-----",
        "case AKIA",
        "AIzaAbCdEfGh01",
        "mysql -psecret",
        "yesterday",
        "надад нууц үг нь",
        "create user password synthetic",
        "ordinary",
        "SK-example",
        _ENTROPY,
        "ABCDEFGHIJK" * 4,
        "012345678901234567890123456789",
        "no Cyrillic mixed 98",
    )
    separators = ("", " ", "\r\n", " 🧪 ", ".", " - ", "*", "?", ":", "[]", "—", " \t")
    produced = [
        "".join(rng.choice(units) + rng.choice(separators) for _ in range(rng.randrange(1, 9)))
        for _ in range(700)
    ]
    produced.extend(
        left + boundary + right
        for left, boundary, right in itertools.product(
            ("safe prose", _ENTROPY, "ordinary field", "AKIA"),
            (" ", ".", "\n", "-"),
            ("numbers 12", "password sample", "ABCDEFG", "clean text"),
        )
    )
    for text in produced:
        legacy = _legacy(monkeypatch, text)
        now = (privacy.find_sensitive(text), privacy.redact_sensitive(text), mask_for_upload(text))
        assert now == legacy, text


def test_long_letter_only_and_digit_only_words_prove_clean_without_child(monkeypatch):
    def unexpected(*args):
        pytest.fail("verified long clean words reached original entropy detector")

    text = _PLAIN + "\n" + "monkholong" * 15 + "\n" + "0235" * 18 + "\n"
    assert clean_prose.entropy_only(text) is False
    monkeypatch.setattr(privacy, "_entropy_spans", unexpected)
    assert mask_for_upload(text) == text


def test_ordinary_archived_clean_provider_text_is_byte_and_digest_stable(tmp_path, monkeypatch):
    from test_store import conversation

    from ai_memory.segments import SegmentBuilder
    from ai_memory.store import Store

    payload = _PLAIN
    expected = _legacy(monkeypatch, payload)[2]
    calls = []
    guard = clean_prose.entropy_only

    def witness(raw):
        status = guard(raw)
        if status is not None:
            calls.append((raw, status))
        return status

    monkeypatch.setattr(clean_prose, "entropy_only", witness)
    entry = conversation()
    entry["messages"][0]["text"] = payload
    with Store(tmp_path / "synthetic-prose.db") as store:
        key = store.ingest(entry)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]["id"]
        calls.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(key)["messages"][0]["text"] == payload
    assert expected.encode() in outbound.encode()
    assert privacy.snapshot_sha256(expected) == privacy.snapshot_sha256(payload)
    assert calls and all(raw == payload and status is False for raw, status in calls)
