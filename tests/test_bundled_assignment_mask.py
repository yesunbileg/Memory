import itertools
import os
import random
import struct
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import privacy, rust_assignment_mask, rust_provider_guard, segments
from ai_memory.segments import SegmentBuilder, mask_for_upload
from ai_memory.store import Store

pytestmark = pytest.mark.usefixtures("isolate_mask_helpers")


_PREFIX = "ordinary Markdown paragraph before local credential fixture.\n" * 18_000
_KEY = "ghp_AbCdEfGhIjKlMnOpQrSt"
_BEARER = "Aa-Z9_synthetic~+/=..."
_SIMPLE = "password = 'synthetic-example'\r\n"
_STANDALONE = _PREFIX[:330_000].rsplit("\n", 1)[0] + f"\n{_SIMPLE}Authorization: Bearer {_BEARER}\n"
_MIX = _PREFIX + f"password='{_KEY}'\r\n\tProxy-Authorization: Bearer {_BEARER}\r\n"


def _legacy(monkeypatch, text):
    with monkeypatch.context() as old:
        old.setattr(rust_assignment_mask, "plan", lambda *_: None)
        old.setattr(rust_provider_guard, "mask_token_tail", lambda *_: None)
        return mask_for_upload(text)


def _assignment_packet(raw):
    text = raw.decode()
    ranges = []
    for assignment in privacy._ASSIGNMENT.finditer(text):
        name = privacy._assignment_name(assignment, privacy._ASSIGNMENT)
        spans = privacy._assignment_value_spans(text, assignment, name) if name else None
        if spans:
            ranges.extend(span for span in spans if privacy._requires_mask(text, span))
    packet = [b"ARM1"]
    for start, end in ranges:
        value = text[start:end]
        if end - start in {4, 8} or not value.isascii():
            continue
        packet.append(
            struct.pack("<III", len(text[:start].encode()), len(text[:end].encode()), end - start)
        )
        packet.append(b"*" * (end - start))
    return b"".join(packet)


def _provider_packet(packet):
    offset = struct.unpack_from("<I", packet, 4)[0]
    tail = packet[8:]
    provider = b"PRM1" + b"".join(
        struct.pack("<II", *m.span()) + b"*" * len(m.group())
        for m in privacy._PROVIDER_TOKEN_BYTES.finditer(tail)
    )
    return b"PAM1" + struct.pack("<I", len(provider)) + provider + _assignment_packet(tail[offset:])


@pytest.fixture
def helper(monkeypatch, tmp_path):
    binary = tmp_path / "memory-rust-sync-clock"
    binary.touch()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    return binary


@pytest.mark.parametrize(
    "text, mode",
    [
        (_MIX, "--mask-provider-assignment-tail"),
        (_STANDALONE, "--mask-bounded-assignments"),
    ],
)
def test_native_real_replacements_cover_every_generic_assignment(monkeypatch, helper, text, mode):
    baseline = _legacy(monkeypatch, text)
    calls = []

    def invoke(args, **kwargs):
        assert args == [helper, mode]
        assert all(_KEY not in str(a) and _BEARER not in str(a) for a in args)
        assert all(_KEY not in v and _BEARER not in v for v in kwargs["env"].values())
        packet = kwargs["input"]
        assert len(packet) <= 4 * 64 * 1024 + 8
        calls.append(args)
        output = (
            _provider_packet(packet) if packet.startswith(b"PAQ1") else _assignment_packet(packet)
        )
        return subprocess.CompletedProcess(args, 0, output, b"")

    monkeypatch.setattr(rust_assignment_mask.subprocess, "run", invoke)
    original = privacy._redaction_assignment_spans

    def witness(text, pattern, cut=0):
        if pattern is privacy._ASSIGNMENT:
            assert cut > 0, "complete bounded certificate was not accepted"
        return original(text, pattern, cut)

    monkeypatch.setattr(privacy, "_redaction_assignment_spans", witness)
    actual = mask_for_upload(text)
    assert len(calls) == 1 and actual.encode() == baseline.encode()
    assert privacy.snapshot_sha256(actual) == privacy.snapshot_sha256(baseline)
    assert _BEARER.rstrip(".") not in actual and not privacy.find_sensitive(actual)


@pytest.mark.parametrize("bad", ["missing", "coordinate", "star", "timeout", "trailing"])
def test_faulty_receipt_falls_back_to_original_policy(monkeypatch, helper, bad):
    baseline = _legacy(monkeypatch, _STANDALONE)

    def invoke(args, **kwargs):
        if bad == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        packet = _assignment_packet(kwargs["input"])
        if bad == "missing":
            packet = b"ARM1"
        elif bad == "coordinate":
            packet = packet[:4] + b"\xff" * 4 + packet[8:]
        elif bad == "star":
            packet = packet[:-1] + b"x"
        else:
            packet += b"x"
        return subprocess.CompletedProcess(args, 0, packet, b"")

    monkeypatch.setattr(rust_assignment_mask.subprocess, "run", invoke)
    assert mask_for_upload(_STANDALONE) == baseline


def test_early_or_short_assignments_do_not_use_native_mask(monkeypatch, helper):
    def unexpected(*args, **kwargs):
        pytest.fail("uncertain assignment tail should not start a mask child")

    monkeypatch.setattr(rust_assignment_mask.subprocess, "run", unexpected)
    for text in (
        "ordinary note: preceding punctuation\n" + _STANDALONE,
        _STANDALONE + "password='zqpK'\r\n",
    ):
        assert mask_for_upload(text) == _legacy(monkeypatch, text)


def test_real_clock_supported_and_ambiguous_assignments_match_legacy(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    helper = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not helper.is_file():
        pytest.skip("build and supply bundled native clock for assignment mask parity")
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: helper)
    validated = [
        f"password={q}{value}{q}{e}"
        for q, value, e in itertools.product(
            ("", "'", '"'),
            ("synthetic-value", "*************", "undefined", "test", "token"),
            ("\n", " \r\n"),
        )
    ]
    validated += [
        f"{header}: {scheme}\t{value}\r\n"
        for header, scheme, value in itertools.product(
            ("Authorization", "proxy-authorization"),
            ("Bearer", "bEarer"),
            ("synthetic-value", "*************...", "Aa0_~+/.=-tokens...", "test..."),
        )
    ]
    for text in validated:
        raw = text.encode()
        r = subprocess.run(
            [helper, "--mask-bounded-assignments"],
            input=raw,
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert r.stdout == _assignment_packet(raw) and not r.stderr, text

    baseline = _legacy(monkeypatch, _MIX)
    native = rust_assignment_mask.mask_with_provider
    observed = []

    def witness(*args):
        result = native(*args)
        observed.append(result)
        return result

    monkeypatch.setattr(rust_assignment_mask, "mask_with_provider", witness)
    assert mask_for_upload(_MIX) == baseline
    assert len(observed) == 1 and observed[0] is not None
    unported = _STANDALONE + "password='зохиомол-нууц'\n"
    assert mask_for_upload(unported) == _legacy(monkeypatch, unported)
    prose = "Тэмдэглэл 🧪\nThe password is 'synthetic-early-prose'\n" + _STANDALONE
    observed.clear()
    previous = rust_assignment_mask.mask_standalone

    def standalone_witness(*args):
        result = previous(*args)
        observed.append(result)
        return result

    monkeypatch.setattr(rust_assignment_mask, "mask_standalone", standalone_witness)
    actual = mask_for_upload(prose)
    assert len(observed) == 1 and observed[0] is not None
    assert actual == _legacy(monkeypatch, prose)
    assert "synthetic-early-prose" not in actual


def test_real_clock_database_flags_share_one_provider_child(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    tail = (
        f"service identity {_KEY}\n"
        "mysql -u app -pжишээ…token\r\n"
        "  $ mysqldump  -pAlreadyMaskedHere; -pnot-a-match\n"
        "mariadb \t-pcleanExample& -pnot-a-second-match\n"
        "MYSQL  -pnot-a-lowercase-command\n"
        "mysql -punmatched-single-separator\n"
        "mysql  -p*************\n"
        "mysql  -p'quoted-not-ours' -punquotedExample"
    )
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    for scope, qualified in [(tail, True), (tail + "\nmysql  -ptest # template", False)]:
        text = _PREFIX + scope
        baseline = _legacy(monkeypatch, text)
        calls = []
        accepted = []

        def capture(binary, argument, data, calls=calls):
            calls.append(argument)
            assert "жишээ…token".encode() in data
            return run(binary, argument, data)

        def checked(*args, accepted=accepted):
            result = verify(*args)
            accepted.append(result is not None)
            return result

        with monkeypatch.context() as enabled:
            enabled.setattr(rust_assignment_mask, "_run", capture)
            enabled.setattr(rust_assignment_mask, "_verified", checked)
            actual = mask_for_upload(text)
            assert actual.encode() == baseline.encode()
            assert privacy.snapshot_sha256(actual) == privacy.snapshot_sha256(baseline)
        assert calls == ["--mask-provider-assignment-tail"]
        assert accepted == [qualified]
        if qualified:
            assert "mysql -u app -p" + "*" * len("жишээ…token") + "\r\n" in actual
        else:
            # Without a complete receipt the original global exception applies.
            assert "-ptest # template" in actual


def test_real_clock_database_flag_differential():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(1153)
    commands = ("mysql", "mariadb", "mysqldump", "MYSQL", "mysqlsuffix")
    values = (
        "notExample",
        "жишээ…value",
        "masked-fixture",
        "*********",
        "$VAR",
        "'bad'",
        "“quoted”",
    )
    text = "\n".join(
        rng.choice(("", "$ ", "$", "  ", "  $\t"))
        + rng.choice(commands)
        + rng.choice((" ", "  ", " \t"))
        + rng.choice(("", "-u app ", "argument;", "argument|", "argument& "))
        + "-p"
        + rng.choice(values)
        + rng.choice(("", "\r", "  -psecondValue", "& -psecondCandidate", " — punctuation"))
        for _ in range(500)
    )
    pattern = privacy.PATTERNS["database_password_flag"]
    expected = [
        m.span("value")
        for m in pattern.finditer(text)
        if privacy._requires_mask(text, m.span("value"))
    ]
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    witness = rust_assignment_mask.Plan(0, expected, frozenset({"database_password_flag"}))
    assert receipt is not None
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_real_clock_pgpass_shares_existing_batch_and_rejects_stale_helper(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    tail = (
        f"service identity {_KEY}\n"
        "server-Ж:٥٤٣٢:database.2:юзер:жишээ…value:remainder\n"
        "host:54:database:user:retained-crlf\r\n"
        "host:54:database:user:***********\n"
        "host:9:database:user:unmatched-port\n"
        "mysql  -potherExample\n"
        "host:54321:db:user:final-example"
    )
    text = _PREFIX + tail
    baseline = _legacy(monkeypatch, text)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    accepted = []

    def capture(*args):
        assert args[1] == "--mask-provider-assignment-tail"
        assert "жишээ…value".encode() in args[2]
        return run(*args)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", capture)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    assert mask_for_upload(text).encode() == baseline.encode()
    assert accepted == [True]
    assert "retained-crlf" in baseline
    assert "жишээ…value" not in baseline and "final-example" not in baseline

    def stale(*args):
        r = capture(*args)
        assert r is not None and r.startswith(b"PAM1")
        at = 8 + struct.unpack_from("<I", r, 4)[0]
        return r[:at] + b"ARM1"

    monkeypatch.setattr(rust_assignment_mask, "_run", stale)
    assert mask_for_upload(text).encode() == baseline.encode()
    assert accepted == [True, False]


def test_real_clock_pgpass_unicode_differential():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(661)
    words = ("host", "Ж.𐓘", "उप", "-db_", "x\u0301", "ix²", "", "invalid word")
    ports = ("03", "٥٤٣٢", "𐒡𐒣", "５４３２１", "3", "123456", "²²", "xia")
    values = ("passphrase… ", "secret:example", "жоохон…", "********", "🔑secretex", "secr\x1fret")
    text = "".join(
        ":".join(
            [
                rng.choice(words),
                rng.choice(ports),
                rng.choice(words),
                rng.choice(words),
                rng.choice(values),
            ]
        )
        + rng.choice(("\n", "\n", "\r\n", "\u2028\n"))
        for _ in range(800)
    )
    pattern = privacy.PATTERNS["pgpass"]
    expected = [
        m.span("value")
        for m in pattern.finditer(text)
        if privacy._requires_mask(text, m.span("value"))
    ]
    assert len(expected) > 10
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    witness = rust_assignment_mask.Plan(0, expected, frozenset({"pgpass"}))
    assert receipt is not None
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_real_clock_sql_credentials_share_existing_batch(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    tail = (
        f"service identity {_KEY}\n"
        "\n\u2003ALTER USER Ж WITH PaſsWord 'жишээ…value'; -- temp password later-secret\r\n"
        "prefix -- temp password first-value -- Temporary Password 'rightmost-value';\n"
        'CREATE ROLE worker PASSWORD "final-example";\n'
        "mysql  -potherExample\n"
        "host:54321:db:user:final-pgpass"
    )
    text = _PREFIX + tail
    baseline = _legacy(monkeypatch, text)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    calls = []
    accepted = []

    def capture(binary, mode, data):
        calls.append(mode)
        assert "жишээ…value".encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", capture)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    assert mask_for_upload(text).encode() == baseline.encode()
    assert calls == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert "жишээ…value" not in baseline and "rightmost-value" not in baseline
    assert "later-secret" in baseline and "first-value" in baseline

    # The early SQL credential can't be omitted by a truncated certificate.
    early = "ALTER USER fixture PASSWORD 'earlier-value';\n" + text
    assert mask_for_upload(early).encode() == _legacy(monkeypatch, early).encode()
    assert accepted[-1] is False


def test_real_clock_sql_differential_mixed_statements():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(83)
    statements = (
        "CREATE USER user",
        "aLTeR ROLE r",
        "alter userX role",
        "any -- temporary",
        "prefix -- temp",
        "create role",
        "prefix -- temp skip -- temp",
        "other",
    )
    keywords = ("PASSWORD", "with Paſſword", "password", "passWord", "pass word", "PASSWORDx")
    values = ("жишээ…value", "🔑sample", "x\x1cvalue", "*already*", "***********", "", "a;b")
    text = "".join(
        rng.choice(("", "  ", "\u2008 ", "\n\r\t", "preamble "))
        + rng.choice(statements)
        + rng.choice((" ", "   ", "\t", "", " \r"))
        + rng.choice(keywords)
        + rng.choice((" ", "  '", ' "', "\t", ""))
        + rng.choice(values)
        + rng.choice(("\n", "\r\n", "\n\n", "'\n"))
        for _ in range(750)
    )
    pattern = privacy.PATTERNS["sql_password"]
    expected = [
        m.span("value")
        for m in pattern.finditer(text)
        if privacy._requires_mask(text, m.span("value"))
    ]
    assert len(expected) > 80
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    witness = rust_assignment_mask.Plan(0, expected, frozenset({"sql_password"}))
    assert receipt is not None
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_shell_command_archive_outbound_one_batch_and_policy_compatibility(monkeypatch, tmp_path):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    tail = (
        f"service identity {_KEY}\n"
        "curl --user user:жишээ…value endpoint\r\n"
        "  ſQlpluſ USER/🔑synthetic-example@database\n"
        'curl --user user:"ignored" -u login:separate-example endpoint\n'
        "sqlplus USER/***********@database"
    )
    text = _PREFIX + tail
    baseline = _legacy(monkeypatch, text)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    modes = []
    accepted = []

    def recorded(binary, mode, data):
        modes.append(mode)
        assert "жишээ…value".encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    c = conversation()
    c["messages"][0]["text"] = text
    with Store(tmp_path / "shell-synthetic.db") as store:
        archive_id = store.ingest(c)
        builder = SegmentBuilder(store, target_words=250_000, max_words=450_000)
        segment = builder.build()[0]["id"]
        modes.clear()
        accepted.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(archive_id)["messages"][0]["text"] == text
    assert modes == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert baseline.encode() in outbound.encode()
    assert not privacy.find_sensitive(outbound)
    assert "жишээ…value" not in outbound and "🔑synthetic-example" not in outbound

    def not_allowed(*args):
        pytest.fail("unsafe or future-policy text reached the shell batch")

    monkeypatch.setattr(rust_assignment_mask, "_run", not_allowed)
    early = "CURL --USER fixture:earlier-example endpoint\n" + text
    assert mask_for_upload(early) == _legacy(monkeypatch, early)
    assert "earlier-example" not in mask_for_upload(early)

    # Version mismatch: a future policy must not use the v3 certificate.
    monkeypatch.setattr(privacy, "MASKING_POLICY", privacy.MASKING_POLICY + 1)
    assert mask_for_upload(text).encode() == baseline.encode()


def test_real_clock_shell_command_differential():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(553)
    curl_words = ("curl ", "CURL\t", "CurL ", "prefix curl ", "curl", "\tCurl  ")
    sql_words = ("sqlplus ", "ſQlpluſ ", "SQLPLUS\t", "not sqlplus ", "sqlplus", "\tSqlPlus  ")
    options = ("-u ", "--USER ", "--user\t", "--fake-u  ", "x -u ", "-u", "--usr ", "--user '")
    users = ("user", "xЖ", "a b", "", "_name", "🔑")
    vals = ("жишээ…value", "🔑synthetic", "*********", "bad@cut", "bad$cut", "'skip'", "x\x1fend")
    records = []
    for _ in range(800):
        trailer = rng.choice(("", " --user another:next-example", "@host", "\r\n", " more"))
        if rng.randrange(2):
            line = rng.choice(curl_words) + rng.choice(options) + rng.choice(users) + ":"
        else:
            line = rng.choice(sql_words) + rng.choice(users) + "/"
        records.append(line + rng.choice(vals) + trailer)
    text = "\n".join(records)
    pattern = privacy.PATTERNS["command_password"]
    expected = [
        m.span("value")
        for m in pattern.finditer(text)
        if privacy._requires_mask(text, m.span("value"))
    ]
    assert len(expected) > 70
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    witness = rust_assignment_mask.Plan(0, expected, frozenset({"command_password"}))
    assert receipt is not None
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_webhook_and_jwt_archive_outbound_one_batch(monkeypatch, tmp_path):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    webhook = f"https://hooks.slack.com/services/A1/B2/{_KEY}"
    jwt = "eyJAbCdEfGhIjKlM.Ab0123456789_.Kl9876543210-"
    untouched_jwt = "Ж" + jwt
    text = _PREFIX + f"webhook {webhook}\nJWT — {jwt}\nword-bound spelling {untouched_jwt}\n"
    baseline = _legacy(monkeypatch, text)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    modes = []
    accepted = []

    def recorded(binary, mode, data):
        modes.append(mode)
        assert webhook.encode() in data and jwt.encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    c = conversation()
    c["messages"][0]["text"] = text
    with Store(tmp_path / "webhook-jwt-synthetic.db") as store:
        archive_id = store.ingest(c)
        builder = SegmentBuilder(store, target_words=250_000, max_words=450_000)
        segment = builder.build()[0]["id"]
        modes.clear()
        accepted.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(archive_id)["messages"][0]["text"] == text
    assert modes == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert baseline.encode() in outbound.encode()
    assert not privacy.find_sensitive(outbound)
    assert webhook not in outbound and f"JWT — {jwt}" not in outbound
    assert untouched_jwt in outbound

    # A late candidate must never authorize ignoring an earlier token.
    early = f"{jwt}\n" + text
    assert mask_for_upload(early) == _legacy(monkeypatch, early)
    assert accepted[-1] is False


def test_real_clock_webhook_jwt_differential():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(827)
    webhook = (
        "https://hooks.slack.com/services/A1/B2/",
        "https://discord.com/api/webhooks/001/",
        "https://discordapp.com/api/webhooks/3/",
        "HTTPs://discord.com/api/webhooks/2/",
        "https://discord.com/api/webhooks/x/",
        "https://hooks.slack.com/services/A_1/B2/",
    )
    jwt = (
        "eyJAbCdEfGhIjKlM.Ab0123456789_.Kl9876543210-",
        "eyJAbCdEfGhIjK.Ab0123456789_.Kl9876543210-",
        "eyJAbCdEfGhIjKlM.eyJAbCdEfGhIjKlM.eyJAbCdEfGhIjKlM.eyJAbCdEfGhIjKlM",
        "eyJAbCdEfGhIjKlM.abc.eff",
    )
    text = "\n".join(
        rng.choice(("", "a", "Ж", "_", "—", "\u0301", " "))
        + (
            rng.choice(webhook) + rng.choice(("Z901_a-end", "", "-", "_", "слово", "a/third"))
            if rng.randrange(2)
            else rng.choice(jwt)
        )
        + rng.choice(("", "….tail", " ", "/anything", "\r"))
        for _ in range(950)
    )
    labels = ("jwt", "webhook")
    expected = sorted(
        m.span()
        for label in labels
        for m in privacy.PATTERNS[label].finditer(text)
        if privacy._requires_mask(text, m.span())
    )
    assert len(expected) > 180
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    witness = rust_assignment_mask.Plan(0, expected, frozenset(labels))
    assert receipt is not None
    assert rust_assignment_mask._verified(
        text, text, witness, privacy.PATTERNS["jwt"], privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_mixed_link_ordered_mask_union_runs_one_batch(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    public_prefix = (
        "password = 'independent-early-value'\n"
        + _PREFIX
        + "Docs links: https://docs.invalid/?page=ideas&day=monday\n"
    )
    tail = (
        f"provider {_KEY}\n"
        "database: postgres://demo:жишээ…value@host.invalid/db\n"
        f"combined: postgres://demo:préfixe?ToKen={_KEY}@host.invalid \n"
        "link: https://example.invalid/view?access_token=secondExample&view=default\n"
        "sample JWT eyJAbCdEfGhIjKlM.Ab0123456789_.Kl9876543210-\n"
    )
    text = public_prefix + tail
    baseline = _legacy(monkeypatch, text)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    modes = []
    accepted = []

    def recorded(binary, mode, data):
        modes.append(mode)
        assert "préfixe?ToKen".encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    assert mask_for_upload(text).encode() == baseline.encode()
    assert modes == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert "жишээ…value" not in baseline and "secondExample" not in baseline
    assert "page=ideas&day=monday" in baseline
    assert "independent-early-value" not in baseline

    def stale(*args):
        packet = recorded(*args)
        assert packet is not None and packet.startswith(b"PAM1")
        offset = 8 + struct.unpack_from("<I", packet, 4)[0]
        return packet[:offset] + b"ARM1"

    def no_second_child(*args):
        pytest.fail("a rejected mixed receipt must not start a per-family child")

    monkeypatch.setattr(rust_assignment_mask, "_run", stale)
    monkeypatch.setattr(privacy.rust_provider_url, "mask_provider_url_tail", no_second_child)
    monkeypatch.setattr(rust_provider_guard, "mask_token_tail", no_second_child)
    assert mask_for_upload(text).encode() == baseline.encode()
    assert modes == ["--mask-provider-assignment-tail"] * 2 and accepted == [True, False]


def test_mixed_link_ordered_mask_corpus():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(812)
    schemes = ("postgres://", "HTTPs://", "İco+o://", "bad_://", "s-tr://", "Жfoo://")
    users = ("user", "user+plus", "user@bad", "жишээ", "", "user/invalid")
    passwords = (
        "жишээ…value",
        "prefix?SiG=tokenExample",
        "prefix?ToKen=overlapSecret",
        "first&ACCESS_TOKEN=overlap",
        "************",
        "no/valid",
        "secret…",
    )
    tails = (
        "@host.invalid",
        "@host.invalid?k=public",
        "@host.invalid?tOken=oneExample",
        "@host.invalid?api_key=gtX1-versioned&x=2",
        " more",
        " x\r",
    )
    text = "\n".join(
        rng.choice(("", "a ", "—", "_", "…", "markdown: "))
        + rng.choice(schemes)
        + rng.choice(users)
        + ":"
        + rng.choice(passwords)
        + rng.choice(tails)
        for _ in range(750)
    )
    labels = ("url_password", "credential_query")
    matches = sorted(
        m.span("value")
        for label in labels
        for m in privacy.PATTERNS[label].finditer(text)
        if privacy._requires_mask(text, m.span("value"))
    )
    assert len(matches) > 200
    expected = []
    for start, end in matches:
        if expected and start <= expected[-1][1]:
            expected[-1] = (expected[-1][0], max(expected[-1][1], end))
        else:
            expected.append((start, end))
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    witness = rust_assignment_mask.Plan(0, expected, frozenset(labels))
    assert receipt is not None
    assert rust_assignment_mask._verified(
        text, text, witness, privacy.PATTERNS["jwt"], privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, matches)


def test_mapping_literal_default_uses_existing_provider_child(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    text = (
        "See [the docs](https://docs.invalid/).\n"
        + _PREFIX
        + f"provider {_KEY}\n"
        + 'os.environ["APP_PASSWORD"] = "жишээ…candidate"\n'
        + f"secret_settings['oauth-access_token'] = '{_KEY}';\n"
        + 'metadata["public-label"] = "keep this exact"\n'
        + 'os.environ["APP_PASSWORD"] = "***********"'
    )
    baseline = _legacy(monkeypatch, text)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    modes = []
    accepted = []

    def recorded(binary, mode, data):
        modes.append(mode)
        assert "жишээ…candidate".encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    assert mask_for_upload(text).encode() == baseline.encode()
    assert modes == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert "жишээ…candidate" not in baseline and "keep this exact" in baseline

    # An unsupported expression still receives canonical masking, never a
    # partial certificate that omits the expression's credential operand.
    complex_text = text + '\nconfig["client_secret"] = fetch() or "expression-example"'
    assert mask_for_upload(complex_text) == _legacy(monkeypatch, complex_text)
    assert accepted[-1] is False

    # A left bracket on the prefix can start a multiline mapping assignment.
    early = 'config[\n "password"\n] = "early-example"\n' + text
    assert mask_for_upload(early) == _legacy(monkeypatch, early)
    assert "early-example" not in mask_for_upload(early)


def test_mapping_literal_native_bytes_match_canonical_policy():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(667)
    names = (
        "userPassword",
        "APP_PASSWORD",
        "APP-SECRET_KEY",
        "private.key",
        "authToken",
        "refresh-token",
        "client_secret",
        "public-label",
        "USERNAME",
        "oauth.access_token",
        "encryption-key",
        "config.cookie",
        "z-" + "X" * 79 + "password",
    )
    literals = (
        "жишээ…credential",
        "🚀masked-by-default",
        "keep value",
        "************",
        "somelongvalue",
        " x and y literal ",
        "tail—punctuation",
        "🙂 fake Γ value",
    )
    records = []
    for _ in range(650):
        q1 = rng.choice(("'", '"'))
        q2 = rng.choice(("'", '"'))
        scope = rng.choice(("os.environ", "config", "secrets", "metadata", "my_map"))
        spaces = rng.choice(("", "  ", "\t"))
        records.append(
            f"{scope}[{spaces}{q1}{rng.choice(names)}{q1}{spaces}]{spaces}={spaces}"
            f"{q2}{rng.choice(literals)}{q2}{rng.choice(('', ' ', ';', ' ;'))}"
        )
    text = "\r\n".join(records)
    pattern = privacy._SUBSCRIPT_ASSIGNMENT
    expected = list(privacy._redaction_assignment_spans(text, pattern))
    assert len(expected) > 200
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    assert receipt is not None
    witness = rust_assignment_mask.Plan(0, expected, subscripts=True)
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_terraform_defaults_native_archive_render_with_yaml_fallback(monkeypatch, tmp_path):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    block = (
        'variable "db_password" {\n'
        '  description = "Database login"\n'
        "  type = string\n"
        '  default = "жишээ…credential"\n'
        "}\n"
        'VARİABLE "api_key" {\r\n'
        f"  EXAMPLE : '{_KEY}';\r\n"
        "}\r\n"
        'variable "public-name" {\n'
        '  default = "ordinary-public-content"\n'
        "}"
    )
    source = _PREFIX + f"provider {_KEY}\n" + block
    baseline = _legacy(monkeypatch, source)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    modes = []
    accepted = []

    def recorded(binary, mode, data):
        modes.append(mode)
        assert "жишээ…credential".encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    c = conversation()
    c["messages"][0]["text"] = source
    with Store(tmp_path / "terraform-synthetic.db") as store:
        archive_id = store.ingest(c)
        builder = SegmentBuilder(store, target_words=250_000, max_words=450_000)
        segment = builder.build()[0]["id"]
        modes.clear()
        accepted.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(archive_id)["messages"][0]["text"] == source
    assert modes == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert baseline.encode() in outbound.encode()
    assert "жишээ…credential" not in outbound and "ordinary-public-content" in outbound

    # The complete token-family certificate includes YAML. It cannot accept
    # the Terraform subset when a YAML member also requires policy masking.
    mixed = source + '\napp_password:\n  default: "synthetic-yaml-value with spaces"\n'
    assert mask_for_upload(mixed) == _legacy(monkeypatch, mixed)
    assert modes == ["--mask-provider-assignment-tail"] * 2 and accepted == [True, False]
    assert "synthetic-yaml-value" not in mask_for_upload(mixed)

    early = 'variable "prefix_paſſword" {\n default = "earlier-context"\n}\n' + source
    assert mask_for_upload(early) == _legacy(monkeypatch, early)
    assert "earlier-context" not in mask_for_upload(early)


def test_terraform_default_native_matches_generated_closed_blocks():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(9531)
    names = ("db_password", "service_secret", "cli-api-key", "github.apikey", "public-name")
    literals = (
        "жишээ…credential",
        "🔑masked-by-default",
        "************",
        "tail—punctuation",
        "note::application",
        "public-value-42",
    )
    blocks = []
    for _ in range(400):
        left = rng.choice(("variable", "VARİABLE", "VaRiAbLe"))
        q1 = rng.choice(("'", '"'))
        q2 = rng.choice(("'", '"'))
        indent = rng.choice((" ", "   ", "\t"))
        heading = f"{left} {q1}{rng.choice(names)}{q1} {{"
        props = rng.choice(("", "\n  type = string", '\n  description = "Application label"'))
        keyword = rng.choice(("default", "eXample", "DEFAULT"))
        value = f"{indent}{keyword}{rng.choice((' = ', ': '))}{q2}{rng.choice(literals)}{q2}"
        blocks.append(f"{heading}{props}\n{value}\n}}")
    text = rng.choice(("\r\n", "\n")).join(blocks)
    pattern = privacy.PATTERNS["credential_default"]
    expected = [
        m.span("value")
        for m in pattern.finditer(text)
        if privacy._requires_mask(text, m.span("value"))
    ]
    assert len(expected) > 200
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    assert receipt is not None
    witness = rust_assignment_mask.Plan(0, expected, frozenset({"credential_default"}))
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_yaml_and_terraform_defaults_share_existing_native_archive_batch(monkeypatch, tmp_path):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    source = (
        _PREFIX
        + f"provider {_KEY}\n"
        + 'variable "terraform_password" {\n  default = "terraform-literal"\n}\n'
        + '  db_password:\n    description: "database login"\n    default: "жишээ…credential"\n'
        + f"\tapi-key:\n\t\texample: {_KEY}\n"
        + '  nested_secret:\n    default: "***********"\n    example: "inert-later-field"\n'
        + "plain_field:\n  default: public-label\n"
    )
    baseline = _legacy(monkeypatch, source)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    modes = []
    accepted = []

    def recorded(binary, mode, data):
        modes.append(mode)
        assert "жишээ…credential".encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    c = conversation()
    c["messages"][0]["text"] = source
    with Store(tmp_path / "yaml-synthetic.db") as store:
        archive_id = store.ingest(c)
        builder = SegmentBuilder(store, target_words=250_000, max_words=450_000)
        segment = builder.build()[0]["id"]
        modes.clear()
        accepted.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(archive_id)["messages"][0]["text"] == source
    assert modes == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert baseline.encode() in outbound.encode()
    assert "жишээ…credential" not in outbound and "terraform-literal" not in outbound
    assert "public-label" in outbound

    # Already masked first default remains the first v3 match; the extra
    # publication YAML guard still sees and blocks this following literal.
    assert "inert-later-field" in outbound
    assert privacy.has_unmasked_yaml_default(outbound)


def test_yaml_default_native_matches_generated_indents_and_newlines():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(833)
    names = ("db_password", "service_secret", "cli-api-key", "github.apikey", "public-name")
    literals = (
        "жишээ…credential",
        "🔑masked-by-default",
        "************",
        "tail—punctuation",
        "public-value-42",
    )
    blocks = []
    for _ in range(540):
        indent = rng.choice(("", "  ", "\t", " \t"))
        child_indent = indent + rng.choice((" ", "   ", "\t"))
        metadata = rng.choice(("", f'{child_indent}description: "Application label"\n'))
        quote = rng.choice(("'", '"', ""))
        header_end = rng.choice(("\n", "\n", "\n", "\r\n"))
        value_end = rng.choice(("\n", "\r\n"))
        keyword = rng.choice(("default", "eXample", "DEFAULT"))
        blocks.append(
            f"{indent}{rng.choice(names)}:{header_end}{metadata}"
            f"{child_indent}{keyword}: {quote}{rng.choice(literals)}{quote}{value_end}"
            "# end fixture\n"
        )
    text = "".join(blocks)
    pattern = privacy.PATTERNS["credential_default"]
    expected = [
        m.span("value")
        for m in pattern.finditer(text)
        if privacy._requires_mask(text, m.span("value"))
    ]
    assert len(expected) > 220
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    assert receipt is not None
    witness = rust_assignment_mask.Plan(0, expected, frozenset({"credential_default"}))
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_mongolian_prose_native_archive_render_and_context_denials(monkeypatch, tmp_path):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    prose = (
        'Тэмдэглэл: НУУЦ ҮГИЙГ НЬ: "жишээ… credential"\r\n'
        "API ТҮЛХҮҮР БОЛ 'synthetic-application'.\n"
        f'Токен бол "{_KEY}"\n'
        'баруун-нууц үг нь "inert text"\n'
    )
    source = _PREFIX + f"provider {_KEY}\n" + prose
    baseline = _legacy(monkeypatch, source)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    modes = []
    accepted = []

    def recorded(binary, mode, data):
        modes.append(mode)
        assert "жишээ… credential".encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    c = conversation()
    c["messages"][0]["text"] = source
    with Store(tmp_path / "mongolian-prose-synthetic.db") as store:
        archive_id = store.ingest(c)
        builder = SegmentBuilder(store, target_words=250_000, max_words=450_000)
        segment = builder.build()[0]["id"]
        modes.clear()
        accepted.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(archive_id)["messages"][0]["text"] == source
    assert modes == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert baseline.encode() in outbound.encode()
    assert "жишээ… credential" not in outbound and "synthetic-application" not in outbound
    assert "inert text" in outbound

    # Expression, interpolation and cross-line cues stay canonical.
    expression = source + '\nнууц код бол "expression-password" + "second-fragment"'
    assert mask_for_upload(expression) == _legacy(monkeypatch, expression)
    assert modes == ["--mask-provider-assignment-tail"] * 2 and accepted == [True, False]
    early = 'нууц үг нь "earlier-mongolian-value"\n' + source
    assert mask_for_upload(early) == _legacy(monkeypatch, early)
    assert "earlier-mongolian-value" not in mask_for_upload(early)


def test_mongolian_prose_native_generated_unicode_grammar():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(8303)
    keys = (
        "нууц үг",
        "нууц үгээ",
        "нууц үгийг",
        "нууц үгийн",
        "нэвтрэх үг",
        "нууц түлхүүр",
        "api түлхүүр",
        "нууц код",
        "түлхүүр",
        "токен",
        "нууц",
        "нэвтрэх түлхүүр",
    )
    values = (
        "жишээ…credential",
        "🔑synthetic test",
        "tail—punctuation",
        "*************",
        "public-label-42",
        "Өнөөдөр нэг жишээ",
    )
    records = []
    for _ in range(620):
        key = rng.choice(keys)
        key = rng.choice((key, key.upper(), key.title())).replace(
            " ", rng.choice((" ", "  ", "\t"))
        )
        prefix = rng.choice(("", "Өнөөдөр: ", "…", "word-", "Ж", "—", "word\u0301"))
        operator = rng.choice((" нь ", "\tбол :", " НЬ: ", " БОЛ ", " бичсэн "))
        quote = rng.choice(("'", '"'))
        trailer = rng.choice(("", ".", " !", "?", ",", " \t"))
        records.append(f"{prefix}{key}{operator}{quote}{rng.choice(values)}{quote}{trailer}")
    text = "\r\n".join(records)
    pattern = privacy._MONGOLIAN_PROSE
    expected = list(privacy._redaction_assignment_spans(text, pattern))
    assert len(expected) > 200
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    assert receipt is not None
    witness = rust_assignment_mask.Plan(0, expected, mongolian_prose=True)
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_english_prose_native_archive_render_and_expression_denial(monkeypatch, tmp_path):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    prose = (
        'For the example, the PAſSWORD is "жишээ… credential".\r\n'
        "API KEY was changed to 'synthetic-application'.\n"
        f'Access_Token: "{_KEY}"\n'
        'Нууц үг нь "another-language-value"\n'
        'plaintext information: "untouched"\n'
    )
    source = _PREFIX + f"provider {_KEY}\n" + prose
    baseline = _legacy(monkeypatch, source)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    modes = []
    accepted = []

    def recorded(binary, mode, data):
        modes.append(mode)
        assert "жишээ… credential".encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    c = conversation()
    c["messages"][0]["text"] = source
    with Store(tmp_path / "english-prose-synthetic.db") as store:
        archive_id = store.ingest(c)
        builder = SegmentBuilder(store, target_words=250_000, max_words=450_000)
        segment = builder.build()[0]["id"]
        modes.clear()
        accepted.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(archive_id)["messages"][0]["text"] == source
    assert modes == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert baseline.encode() in outbound.encode()
    assert "жишээ… credential" not in outbound and "synthetic-application" not in outbound
    assert "another-language-value" not in outbound and "untouched" in outbound

    expression = source + '\npassword is "expression-password" + "second-fragment"'
    assert mask_for_upload(expression) == _legacy(monkeypatch, expression)
    assert modes == ["--mask-provider-assignment-tail"] * 2 and accepted == [True, False]

    # A special Unicode I spelling in the prefix disqualifies English
    # certification even though the original document contains a tail cue.
    early = ('APİ KEY is "legacy-inert-spelling"\nPAſſWORD is "earlier-prose-value"\n') + source
    actual = mask_for_upload(early)
    assert actual == _legacy(monkeypatch, early)
    assert "earlier-prose-value" not in actual and "legacy-inert-spelling" in actual


def test_english_prose_native_generated_literal_v3_grammar():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(9403)
    keys = (
        "password",
        "passwd",
        "Paſsphrase",
        "secret",
        "api Key",
        "private-key",
        "client_secret",
        "secret key",
        "authToken",
        "access-token",
        "refresh token",
        "session_token",
        "vaultToken",
        "bot-token",
        "example information",
    )
    values = (
        "жишээ…credential",
        "🔑synthetic test",
        "tail—punctuation",
        "*************",
        "public-label-42",
        "Өнөөдөр нэг жишээ",
    )
    records = []
    for _ in range(650):
        key = rng.choice(keys)
        key = rng.choice((key, key.upper(), key.title()))
        prefix = rng.choice(("", "Note: ", "…", "word-", "x", "Ж", "—", "word\u0301"))
        operator = rng.choice(
            (": ", " IS: ", " was changed to ", " are set to ", " were ", " said ")
        )
        quote = rng.choice(("'", '"'))
        trailer = rng.choice(("", ".", " !", "?", ",", " \t"))
        records.append(f"{prefix}{key}{operator}{quote}{rng.choice(values)}{quote}{trailer}")
    text = "\r\n".join(records)
    pattern = privacy._PROSE_ASSIGNMENT
    expected = list(privacy._redaction_assignment_spans(text, pattern))
    assert len(expected) > 200
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    assert receipt is not None
    witness = rust_assignment_mask.Plan(0, expected, english_prose=True)
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)


def test_mongolian_direct_canonical_refuses_incomplete_native_receipts(monkeypatch, tmp_path):
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_assignment_mask, "bundled_helper", lambda _: binary)
    prose = (
        'Тэмдэглэл: НУУЦ ҮГИЙГ := "жишээ… credential"\r\n'
        "API ТҮЛХҮҮР => 'synthetic-application'.\n"
        f'cfg.Токен: "{_KEY}"\n'
        'нууц үг нь "another-language-value"\n'
        'cfg-нууц үг == "inert comparison"\n'
    )
    source = _PREFIX + f"provider {_KEY}\n" + prose
    baseline = _legacy(monkeypatch, source)
    run = rust_assignment_mask._run
    verify = rust_assignment_mask._verified
    modes = []
    accepted = []

    def recorded(binary, mode, data):
        modes.append(mode)
        assert "жишээ… credential".encode() in data
        return run(binary, mode, data)

    def checked(*args):
        result = verify(*args)
        accepted.append(result is not None)
        return result

    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(rust_assignment_mask, "_verified", checked)
    c = conversation()
    c["messages"][0]["text"] = source
    with Store(tmp_path / "mongolian-direct-synthetic.db") as store:
        archive_id = store.ingest(c)
        builder = SegmentBuilder(store, target_words=250_000, max_words=450_000)
        segment = builder.build()[0]["id"]
        modes.clear()
        accepted.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(archive_id)["messages"][0]["text"] == source
    assert modes == ["--mask-provider-assignment-tail"] and accepted == [True]
    assert baseline.encode() in outbound.encode()
    assert "жишээ… credential" not in outbound and "synthetic-application" not in outbound
    assert "another-language-value" not in outbound and "inert comparison" in outbound

    malformed = source + '\nнууц үг = "open-literal-remains-sensitive'
    dynamic = source + '\nнууц код = fetch_value() or "second-fragment"'
    for variant in (malformed, dynamic):
        assert mask_for_upload(variant) == _legacy(monkeypatch, variant)
    assert modes == ["--mask-provider-assignment-tail"] * 3
    assert accepted == [True, False, False]

    def stale(*args):
        packet = recorded(*args)
        assert packet is not None and packet.startswith(b"PAM1")
        index = 8 + struct.unpack_from("<I", packet, 4)[0]
        return packet[:index] + b"ARM1"

    monkeypatch.setattr(rust_assignment_mask, "_run", stale)
    assert mask_for_upload(source) == baseline
    assert accepted[-1] is False
    early = 'токен: "earlier-file-literal"\n' + source
    assert mask_for_upload(early) == _legacy(monkeypatch, early)
    assert "earlier-file-literal" not in mask_for_upload(early)

    def failed_residual_verifier(_):
        raise RuntimeError("synthetic diagnostic only")

    # Even a fully accepted Rust mask receipt is not a publication verdict.
    monkeypatch.setattr(rust_assignment_mask, "_run", recorded)
    monkeypatch.setattr(segments, "find_sensitive", failed_residual_verifier)
    assert mask_for_upload(source) == "***"
    assert accepted[-1] is True


def test_mongolian_direct_native_generated_v3_grammar():
    supplied = os.environ.get("MEMORY_RUST_ASSIGNMENT_MASK_TEST_BINARY")
    if not supplied:
        pytest.skip("assignment clock not supplied")
    binary = Path(supplied).resolve()
    rng = random.Random(7321)
    keys = (
        "нууц үг",
        "нууц үгээ",
        "нууц үгийг",
        "нууц үгийн",
        "нэвтрэх үг",
        "нууц түлхүүр",
        "api түлхүүр",
        "нууц код",
        "түлхүүр",
        "токен",
        "нууц",
        "нэвтрэх түлхүүр",
    )
    values = (
        "жишээ…credential",
        "🔑synthetic test",
        "tail—punctuation",
        "*************",
        "public-label-42",
        "Өнөөдөр нэг жишээ",
    )
    records = []
    for _ in range(700):
        key = rng.choice(keys)
        key = rng.choice((key, key.upper(), key.title())).replace(
            " ", rng.choice((" ", "  ", "\t"))
        )
        prefix = rng.choice(("", "Өнөөдөр: ", "…", "word-", "cfg.", "Ж", "—", "word\u0301"))
        operator = rng.choice((" := ", "\t=> ", ":", " = ", " == ", " :=\t", " бичсэн "))
        quote = rng.choice(("'", '"'))
        trailer = rng.choice(("", ".", " !", "?", ",", " \t"))
        records.append(f"{prefix}{key}{operator}{quote}{rng.choice(values)}{quote}{trailer}")
    text = "\r\n".join(records)
    pattern = privacy._MONGOLIAN_ASSIGNMENT
    expected = list(privacy._redaction_assignment_spans(text, pattern))
    assert len(expected) > 300
    receipt = rust_assignment_mask._run(binary, "--mask-bounded-assignments", text.encode())
    assert receipt is not None
    witness = rust_assignment_mask.Plan(0, expected, mongolian_direct=True)
    assert rust_assignment_mask._verified(
        text, text, witness, pattern, privacy._requires_mask, receipt
    ) == privacy._mask_spans(text, expected)
