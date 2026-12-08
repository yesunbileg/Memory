"""Synthetic default outbound masking, independent verification and replay."""
import hashlib
import json
import os
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest

from ai_memory import privacy, rust_command_password_rule as rule, rust_policy_batch
from ai_memory.revisions import save_outbound
from ai_memory.segments import SegmentBuilder, mask_for_upload
from ai_memory.store import Store
from test_store import conversation

LABEL = "command_password"
PATTERN = privacy.PATTERNS[LABEL]
FIXTURES = (
    "curl -u fake:synthetic_value https://example.invalid\n"
    "  sqlplus fake/second_fixture\r\n",
    "fixture\ncurl --user fake:TEST\nsqlplus fake/Password\n"
    "curl -u fake:Your_key_here\nsqlplus fake/****\ncurl -u fake:<sample>",
    "curl -u fake:$variable --user fake:later_fixture\n"
    "curl --user fake:invalid@tail -u fake:unused\n"
    "\tCURL\t-U\tname:hyphen;tail\nSQLPLUS fake/other:tail\n"
    "curl -u fake:quoted'ignored\nsqlplus fake/abc\x1cstop\n",
    "ordinary\ncurl fake:x\ncurl -u fake:\nsqlplus fake/\n"
    "curl -u fake:@invalid\ncurl -u fake:real_fixture",
)


def records(text):
    return [[*m.span('value'), privacy._requires_mask(text, m.span('value'))]
            for m in PATTERN.finditer(text)]


def required(text):
    return [(left, right) for left, right, mask in records(text) if mask]


@pytest.fixture
def binary():
    path = os.environ.get('AI_MEMORY_RUST_NATIVE_TEST_BIN')
    if not path:
        pytest.skip('requires compiled native CLI')
    return Path(path).resolve()


def packet(binary, text, families=(LABEL,), **extra):
    raw = json.dumps(dict(version=10, operation='policy3_batch_spans', masking_policy=3,
                          families=list(families), text=text, **extra),
                     ensure_ascii=False, separators=(',', ':')).encode()
    result = subprocess.run([binary, '--render-masked-outbound'], input=raw,
                            capture_output=True, check=False, timeout=10)
    assert result.returncode == 0 and not result.stderr
    return raw, json.loads(result.stdout)


@pytest.mark.parametrize('text', FIXTURES)
def test_executable_and_independent_coverage(binary, text):
    assert rule._PATTERN == PATTERN.pattern
    raw, reply = packet(binary, text)
    assert reply == [10, hashlib.sha256(raw).hexdigest(), [[LABEL, records(text)]]]
    assert rule.verified_applied_spans(text, reply[2][0][1], privacy._requires_mask) == required(text)


@pytest.mark.parametrize('fault', ['omit', 'flip', 'short', 'extra', 'bool', 'order'])
def test_malformed_receipt_refuses(fault):
    text = FIXTURES[0]
    plan = records(text)
    if fault == 'omit':
        plan.pop()
    elif fault == 'flip':
        plan[0][2] = not plan[0][2]
    elif fault == 'short':
        plan[0][1] -= 1
    elif fault == 'extra':
        plan.append(plan[-1][:])
    elif fault == 'bool':
        plan[0][0] = False
    else:
        plan.reverse()
    assert rule.verified_applied_spans(text, plan, privacy._requires_mask) is None


def test_unsupported_inputs_and_family_isolation(binary, monkeypatch):
    def forbidden(_):
        pytest.fail('unexpected helper lookup')
    monkeypatch.setattr(rust_policy_batch, 'bundled_helper', forbidden)
    for text in ('CURL -u fake:sample', 'curl -u fake:', 'Монгол\ncurl -u fake:sample', 'ordinary'):
        assert rust_policy_batch.plan(text, {LABEL: PATTERN}, set(), 3, privacy._requires_mask) == {}
    text = 'Монгол\ncurl -u fake:sample\n?token=synthetic_value'
    raw, reply = packet(binary, text, ('credential_query', LABEL))
    query = [list(m.span('value')) for m in privacy.PATTERNS['credential_query'].finditer(text)]
    assert reply == [10, hashlib.sha256(raw).hexdigest(), [['credential_query', query], [LABEL, None]]]
    _, reply = packet(binary, 'CURL -u fake:sample')
    assert reply[2] == [[LABEL, []]]


@pytest.mark.parametrize('fault', [None, 'omit', 'flip', 'digest', 'exit'])
def test_default_outbound_mask_and_immutable_revision(binary, monkeypatch, tmp_path, fault):
    text = FIXTURES[0]
    with monkeypatch.context() as portable:
        portable.setattr(rust_policy_batch, 'bundled_helper', lambda _: None)
        expected = mask_for_upload(text)
    assert 'synthetic_value' not in expected and 'second_fixture' not in expected
    c = conversation()
    c['messages'][0]['text'] = text
    with Store(tmp_path / 'archive.db') as store:
        key = store.ingest(c)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]['id']
        rev = store.connection.execute('SELECT revision FROM segments WHERE id=?', (segment,)).fetchone()[0]
        with monkeypatch.context() as portable:
            portable.setattr(rust_policy_batch, 'bundled_helper', lambda _: None)
            prior = builder.render_outbound(segment)
        sha = save_outbound(store, segment, rev, prior)
        store.connection.commit()
        previous = tuple(store.connection.execute('SELECT * FROM outbound_revisions').fetchone())
        real_run = subprocess.run
        calls = []

        def run(args, **kwargs):
            request = json.loads(kwargs['input'])
            calls.append(request['families'])
            result = real_run(args, **kwargs)
            if fault == 'exit':
                return subprocess.CompletedProcess(args, 1, b'', b'')
            assert result.returncode == 0
            reply = json.loads(result.stdout)
            if fault == 'omit':
                reply[2][-1][1].pop()
            elif fault == 'flip':
                reply[2][-1][1][0][2] = False
            elif fault == 'digest':
                reply[1] = '0' * 64
            return subprocess.CompletedProcess(args, 0, json.dumps(reply).encode(), b'')

        monkeypatch.setattr(rust_policy_batch, 'bundled_helper', lambda _: binary)
        monkeypatch.setattr(rust_policy_batch, 'subprocess', SimpleNamespace(run=run, TimeoutExpired=subprocess.TimeoutExpired))
        # The normal outbound caller must take the native route, or safely
        # reclassify on malformed replies, without changing immutable bytes.
        assert mask_for_upload(text) == expected
        outbound = builder.render_outbound(segment)
        assert calls.count([LABEL]) >= 2
        assert outbound == prior and expected in outbound
        assert not privacy.find_sensitive(outbound)
        assert store.get_conversation(key)['messages'][0]['text'] == text
        assert save_outbound(store, segment, rev, outbound) == sha
        assert tuple(store.connection.execute('SELECT * FROM outbound_revisions').fetchone()) == previous


def test_candidate_limit_refuses_entire_family(binary):
    _, reply = packet(binary, 'curl -u fake:sample\n' * 10_001)
    assert reply[2] == [[LABEL, None]]


@pytest.mark.parametrize('changes', [
    {'version': 9}, {'masking_policy': 4}, {'operation': 'unknown'},
    {'extra': True}, {'families': [LABEL, LABEL]}, {'text': 'x' * (2 * 1024 * 1024 + 1)},
])
def test_invalid_packet_refused_without_output(binary, changes):
    request = dict(version=10, operation='policy3_batch_spans', masking_policy=3,
                   families=[LABEL], text=FIXTURES[0])
    request.update(changes)
    result = subprocess.run([binary, '--render-masked-outbound'],
                            input=json.dumps(request).encode(), capture_output=True, timeout=10)
    assert result.returncode != 0 and not result.stdout


def test_differential_ascii_command_shapes(binary):
    # Include invalid earlier flags, ASCII whitespace, punctuation and
    # contextual placeholders without depending on external data.
    import itertools
    lines = []
    for indent, command, separator, user, value in itertools.product(
        ('', ' \t'), ('curl -u', 'curl --user', 'curl -u fake:$skip -u', 'sqlplus', 'CURL -U'),
        (' ', '\t'), ('fake', '', 'with:colon', 'with/slash'),
        ('sample', '****', '<example>', 'Your_key_here', 'test', '$skip', '@stop',
         'x;y', 'a\x1cend', 'a\r', "a'quote", '')):
        joiner = '/' if command == 'sqlplus' else ':'
        lines.append(indent + command + separator + user + joiner + value)
    text = '\n'.join(lines)
    raw, reply = packet(binary, text)
    assert reply == [10, hashlib.sha256(raw).hexdigest(), [[LABEL, records(text)]]]
    assert rule.verified_applied_spans(text, reply[2][0][1], privacy._requires_mask) == required(text)
