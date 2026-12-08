"""Exercise ordinary paired native ELF MCP launch with a literal current-home path.

Use disposable installed-layout binaries, a fallback tripwire, and only local
synthetic archives. Run as an ordinary non-root owner; Python is the client
harness, never an MCP server or a provider. --baseline-red reproduces R54's
fallback before applying the source change.
"""
import argparse
import json
import os
import select
import shutil
import sqlite3
import subprocess
import tempfile
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('cli', type=Path)
    parser.add_argument('mcp', type=Path)
    parser.add_argument('--baseline-red', action='store_true')
    args = parser.parse_args()
    assert os.geteuid() not in (0, 65534)
    with tempfile.TemporaryDirectory(prefix='mcp-home-launch-') as scratch:
        root = Path(scratch)
        home = root / 'home'
        home.mkdir(mode=0o700)
        cwd = root / 'cwd'
        cwd.mkdir(mode=0o700)
        bin_dir = root / 'bin'
        bin_dir.mkdir(mode=0o700)
        cli = bin_dir / 'ai-memory'
        shutil.copy2(args.cli.resolve(strict=True), cli)
        shutil.copy2(args.mcp.resolve(strict=True), bin_dir / 'memory-rust-mcp-isolated')
        # Paired installation discovery recognizes this trusted executable.
        # It contains no Python or provider and fails whenever selected.
        shim = bin_dir / 'ai-memory-python'
        shim.write_text('#!/bin/sh\nprintf "compatibility-selected\\n"\nexit 99\n')
        shim.chmod(0o700)
        env = {'HOME': str(home), 'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8',
               'XDG_CONFIG_HOME': str(home / 'config'), 'XDG_DATA_HOME': str(home / 'data'),
               'XDG_CACHE_HOME': str(home / 'cache'), 'XDG_STATE_HOME': str(home / 'state')}
        archive = home / 'fixture.sqlite'
        subprocess.run([cli, '--db', archive, 'init'], env=env, cwd=cwd,
                       check=True, capture_output=True, timeout=15)
        # Make the chosen archive observably distinct from a possible literal
        # directory named '~' under CWD. Neither contains any real data.
        with sqlite3.connect(archive) as db:
            db.execute("INSERT INTO conversations(id,external_id,platform,account,models) VALUES('synthetic','synthetic','chatgpt','synthetic','[]')")

        def run(words, extra=None, expect_fallback=False):
            command = [cli, *words]
            e = {**env, **(extra or {})}
            if expect_fallback:
                result = subprocess.run(command, env=e, cwd=cwd, input=b'',
                                        capture_output=True, timeout=15)
                assert (result.returncode, result.stdout) == (99, b'compatibility-selected\n'), result
                return
            process = subprocess.Popen(command, env=e, cwd=cwd, stdin=subprocess.PIPE,
                                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            replies = []
            try:
                def request(method, request_id=None, params=None):
                    frame = {'jsonrpc': '2.0', 'method': method}
                    if request_id is not None:
                        frame['id'] = request_id
                    if params is not None:
                        frame['params'] = params
                    process.stdin.write(json.dumps(frame).encode() + b'\n')
                    process.stdin.flush()
                    if request_id is None:
                        return None
                    assert select.select([process.stdout], [], [], 10)[0], 'response timeout'
                    raw = process.stdout.readline()
                    response = json.loads(raw)
                    assert response['jsonrpc'] == '2.0' and response['id'] == request_id
                    replies.append(response)
                    return response['result']

                assert request('initialize', 1, {'protocolVersion': '2025-11-25', 'capabilities': {},
                    'clientInfo': {'name': 'synthetic', 'version': '1'}})['serverInfo']['name'] == 'AI Memory'
                request('notifications/initialized')
                tools = request('tools/list', '1')['tools']
                assert [tool['name'] for tool in tools] == ['memory_status', 'memory_ask', 'memory_ask_all_goals_requirements']
                assert request('ping', 9007199254740993) == {}
                for index, (tool, arguments, code) in enumerate([
                    ('memory_status', {}, None),
                    ('memory_ask', {'question': 'synthetic question'}, 'not_configured'),
                    ('memory_ask_all_goals_requirements', {'topic': 'synthetic topic'}, 'not_configured'),
                    ('memory_ask', {'question': []}, 'invalid_question'),
                ], 2):
                    result = request('tools/call', index, {'name': tool, 'arguments': arguments})
                    data = result['structuredContent']
                    assert result['isError'] == bool(code)
                    assert json.loads(result['content'][0]['text']) == data
                    if code:
                        assert data['error']['code'] == code
                        assert 'answer' not in data and 'sources' not in data
                    else:
                        assert data['notebook'] == {'configured': False, 'connected': False}
                        assert data['conversations'] == 1
                process.stdin.close()
                assert process.wait(timeout=10) == 0, process.stderr.read()
                assert not process.stdout.read()
                assert b'compatibility-selected' not in process.stderr.read()
                return replies
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
                process.stdin.close()
                process.stdout.close()
                process.stderr.close()

        expected = run(['--db', archive, 'mcp'])
        routes = [(['mcp'], {'AI_MEMORY_DB': '~/fixture.sqlite'}),
                  (['--db', '~/fixture.sqlite', 'mcp'], {}),
                  (['--db=~/fixture.sqlite', 'mcp'], {}),
                  (['--db=~//fixture.sqlite', 'mcp'], {})]
        for words, extra in routes:
            if args.baseline_red:
                run(words, extra, expect_fallback=True)
            else:
                assert run(words, extra) == expected, (words, extra)
            print(f'{words}: {"baseline fallback observed" if args.baseline_red else "native parity PASS"}')
        if not args.baseline_red:
            literal = cwd / '~'
            literal.mkdir(mode=0o700)
            subprocess.run([cli, '--db', literal / 'fixture.sqlite', 'init'], env=env, cwd=cwd,
                           check=True, capture_output=True, timeout=15)
            assert run(['--db=~/fixture.sqlite', 'mcp']) == expected
            # No widened eligibility for unsupported expansion or a symlink
            # at the archive leaf. The existing owner must still refuse.
            (home / 'link.sqlite').symlink_to(archive)
            for words, extra in [(['--db=~other/fixture.sqlite', 'mcp'], {}),
                                 (['--db=~/fixture.sqlite', 'mcp'], {'HOME': 'relative'}),
                                 (['--db=~/../home/fixture.sqlite', 'mcp'], {}),
                                 (['--db=~/link.sqlite', 'mcp'], {})]:
                run(words, extra, expect_fallback=True)
            print('decoy path and four preserved refusal routes PASS')


if __name__ == '__main__':
    main()
