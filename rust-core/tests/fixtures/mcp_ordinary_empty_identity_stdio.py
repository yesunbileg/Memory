"""Synthetic local MCP admission regression for an explicitly empty identity.

Run as the ordinary non-root archive owner. No SDK, provider, or real archive.
The client tests both the binary's admission probe and public stdio, plus the
existing installed launcher (with an executable compatibility tripwire).
"""
import argparse
import json
import os
import select
import shutil
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path

TOOLS = ('memory_status', 'memory_ask', 'memory_ask_all_goals_requirements')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('cli', type=Path)
    parser.add_argument('mcp', type=Path)
    parser.add_argument('--baseline-red', action='store_true')
    args = parser.parse_args()
    assert os.geteuid() not in (0, 65534)
    with tempfile.TemporaryDirectory(prefix='mcp-empty-identity-') as tmp:
        root = Path(tmp)
        home = root / 'home'
        home.mkdir(mode=0o700)
        binaries = root / 'bin'
        binaries.mkdir(mode=0o700)
        cli = binaries / 'ai-memory'
        mcp = binaries / 'memory-rust-mcp-isolated'
        shutil.copy2(args.cli.resolve(strict=True), cli)
        shutil.copy2(args.mcp.resolve(strict=True), mcp)
        shim = binaries / 'ai-memory-python'
        shim.write_text('#!/bin/sh\nprintf "compatibility-selected\\n"\nexit 99\n')
        shim.chmod(0o700)
        env = {'HOME': str(home), 'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8',
               **{f'XDG_{name}_HOME': str(home / name.lower())
                  for name in ('CONFIG', 'DATA', 'CACHE', 'STATE')}}
        archive = home / 'fixture.sqlite'
        subprocess.run([cli, '--db', archive, 'init'], env=env, cwd=home,
                       check=True, capture_output=True, timeout=15)
        with closing(sqlite3.connect(archive)) as db, db:
            db.execute("INSERT INTO conversations(id,external_id,platform,account,models) VALUES('synthetic','synthetic','chatgpt','synthetic','[]')")

        def setting(key, value):
            with closing(sqlite3.connect(archive)) as db, db:
                db.execute('INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)',
                           (key, json.dumps(value)))

        def clear(key):
            with closing(sqlite3.connect(archive)) as db, db:
                db.execute('DELETE FROM settings WHERE key=?', (key,))

        def probe(expected):
            completed = subprocess.run([mcp, '--ordinary-local-check-v1', archive],
                                       env=env, cwd=home, input=b'', capture_output=True, timeout=10)
            assert (completed.returncode, completed.stdout, completed.stderr) == (expected, b'', b''), completed

        def refused(diagnostic):
            completed = subprocess.run([mcp, '--ordinary-local-v1', archive],
                                       env=env, cwd=home, input=b'', capture_output=True, timeout=10)
            assert (completed.returncode, completed.stdout, completed.stderr.strip()) == (78, b'', diagnostic.encode()), completed

        def exercise(command, rebind=False):
            proc = subprocess.Popen(command, env=env, cwd=home, stdin=subprocess.PIPE,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            replies = []
            try:
                def request(method, rid=None, params=None):
                    frame = {'jsonrpc': '2.0', 'method': method}
                    if rid is not None:
                        frame['id'] = rid
                    if params is not None:
                        frame['params'] = params
                    proc.stdin.write(json.dumps(frame).encode() + b'\n')
                    proc.stdin.flush()
                    if rid is None:
                        return None
                    assert select.select([proc.stdout], [], [], 10)[0], 'response timeout'
                    reply = json.loads(proc.stdout.readline())
                    assert reply['jsonrpc'] == '2.0' and type(reply['id']) is type(rid) and reply['id'] == rid, reply
                    replies.append(reply)
                    return reply

                init = request('initialize', 1, {'protocolVersion': '2025-11-25', 'capabilities': {},
                    'clientInfo': {'name': 'synthetic', 'version': '1'}})
                assert init['result']['serverInfo']['name'] == 'AI Memory'
                request('notifications/initialized')
                assert [x['name'] for x in request('tools/list', '1')['result']['tools']] == list(TOOLS)
                assert request('ping', 9007199254740993)['result'] == {}
                calls = [(TOOLS[0], {}), (TOOLS[1], {'question': 'synthetic question'}),
                         (TOOLS[2], {'topic': 'synthetic topic'})]

                def call(rid, tool, arguments, code):
                    result = request('tools/call', rid, {'name': tool, 'arguments': arguments})['result']
                    data = result['structuredContent']
                    assert result['isError'] == bool(code) and json.loads(result['content'][0]['text']) == data
                    if code:
                        assert data['error']['code'] == code and 'answer' not in data and 'sources' not in data, data
                        if code == 'native_mcp_scope_changed':
                            assert set(data) == {'error'}, data
                    else:
                        assert data['notebook'] == {'configured': False, 'connected': False} and data['conversations'] == 1

                for i, ((tool, arguments), code) in enumerate(zip(calls, (None, 'not_configured', 'not_configured')), 2):
                    call(i, tool, arguments, code)
                call(5, TOOLS[1], {'question': []}, 'invalid_question')
                assert request('tools/list', 6, {'cursor': 5})['error']['code'] == -32602
                if rebind:
                    for j, (key, value) in enumerate((('notebook_identity', {'account': 'synthetic'}),
                                                       ('notebook_id', 'synthetic-binding'))):
                        setting(key, value)
                        for i, (tool, arguments) in enumerate(calls, 10 + j * 10):
                            call(i, tool, arguments, 'native_mcp_scope_changed')
                        if key == 'notebook_identity':
                            setting(key, {})
                        else:
                            clear(key)
                        for i, ((tool, arguments), code) in enumerate(zip(calls, (None, 'not_configured', 'not_configured')), 15 + j * 10):
                            call(i, tool, arguments, code)
                proc.stdin.close()
                assert proc.wait(timeout=10) == 0, proc.stderr.read()
                assert not proc.stdout.read() and not proc.stderr.read()
                return replies
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                proc.stdin.close()
                proc.stdout.close()
                proc.stderr.close()

        direct = [mcp, '--ordinary-local-v1', archive]
        installed = [cli, '--db', archive, 'mcp']
        probe(0)
        expected = exercise(direct)
        setting('notebook_identity', {})
        if args.baseline_red:
            probe(78)
            refused('native_mcp_configured')
            fallback = subprocess.run(installed, input=b'', capture_output=True, env=env, cwd=home, timeout=10)
            assert (fallback.returncode, fallback.stdout) == (99, b'compatibility-selected\n'), fallback
            print('baseline: empty identity rejected, installed compatibility selected; absent identity works')
            return
        probe(0)
        assert exercise(direct) == expected
        assert exercise(installed) == expected
        print('empty identity: probe, direct and installed stdio parity PASS')
        exercise(direct, rebind=True)
        print('live identity and notebook binding refusal, then fresh unbound recovery PASS')
        # Do not weaken the other authority checks or accept malformed identity.
        cases = [('notebook_identity', {'account': 'synthetic'}, 'native_mcp_configured'),
                 ('notebook_identity', {'unexpected': None}, 'native_mcp_configured'),
                 ('notebook_identity', {'account': 5}, 'native_mcp_scope_changed'),
                 ('notebook_identity', [], 'native_mcp_scope_changed'),
                 ('notebook_id', 'synthetic-binding', 'native_mcp_configured'),
                 ('notebook_login_profile', 'synthetic-profile', 'native_mcp_configured'),
                 ('storage_path', '/synthetic/not-read.json', 'native_mcp_configured'),
                 ('docs_web_session', 'background', 'native_mcp_scope_changed')]
        for key, value, diagnostic in cases:
            setting(key, value)
            probe(78)
            refused(diagnostic)
            if key == 'notebook_identity':
                setting(key, {})
            else:
                clear(key)
        print(f'{len(cases)} existing authority and malformed-setting refusals PASS')


if __name__ == '__main__':
    main()
