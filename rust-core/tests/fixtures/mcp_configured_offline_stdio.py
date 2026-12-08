"""Configured MCP empty-scope and missing explicit storage: no Python process.

Run as the ordinary unprivileged user with compiled CLI/MCP binaries. The
existing configured typed peer is a synthetic bootstrap, not a live SDK;
its Python executable and the installed compatibility sibling are tripwires.
"""
import argparse
import hashlib
import json
import os
import select
import shutil
import socket
import sqlite3
import subprocess
import tempfile
from pathlib import Path

CONTRACT = json.loads((Path(__file__).resolve().parents[2] / 'src/mcp_ordinary_local_contract.json').read_text())
TOOLS = ['memory_status', 'memory_ask', 'memory_ask_all_goals_requirements']
CALLS = [(TOOLS[0], {}), (TOOLS[1], {'question': 'synthetic question'}),
         (TOOLS[2], {'topic': 'synthetic topic'})]


def exercise(argv, env, peer_bootstrap=False, change=None):
    link = peer = None
    if peer_bootstrap:
        link, peer = socket.socketpair()
        link.settimeout(10)
    p = subprocess.Popen(argv, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=peer if peer_bootstrap else subprocess.PIPE)
    if peer is not None:
        peer.close()
    try:
        if link is not None:
            with link.makefile('rb') as reader:
                assert reader.readline() == b'memory-mcp-typed-v2\n'
            link.sendall(json.dumps({'version': 2, 'initialize': CONTRACT['initialize'],
                                     'tool_list': CONTRACT['tools']}).encode() + b'\n')
        replies = []

        def request(method, rid=None, params=None):
            frame = {'jsonrpc': '2.0', 'method': method}
            if rid is not None:
                frame['id'] = rid
            if params is not None:
                frame['params'] = params
            p.stdin.write(json.dumps(frame).encode() + b'\n')
            p.stdin.flush()
            if rid is None:
                return None
            assert select.select([p.stdout], [], [], 12)[0], 'response timeout'
            raw = p.stdout.readline()
            assert raw, 'unexpected stdout EOF'
            reply = json.loads(raw)
            assert reply['jsonrpc'] == '2.0' and type(reply['id']) is type(rid) and reply['id'] == rid, reply
            replies.append(reply)
            return reply

        assert request('initialize', 1, {'protocolVersion': '2025-11-25', 'capabilities': {},
                       'clientInfo': {'name': 'synthetic', 'version': '1'}})['result'] == CONTRACT['initialize']
        request('notifications/initialized')
        assert request('tools/list', '1')['result'] == CONTRACT['tools']
        assert request('ping', 9007199254740993)['result'] == {}

        def call(rid, tool, arguments):
            result = request('tools/call', rid, {'name': tool, 'arguments': arguments})['result']
            data = result['structuredContent']
            assert json.loads(result['content'][0]['text']) == data
            assert result['isError'] == ('error' in data)
            return data

        status, ask, goals = [call(i, tool, args) for i, (tool, args) in enumerate(CALLS, 2)]
        assert status['notebook'] == {'configured': True, 'connected': False,
            'error': {'code': 'auth_required', 'message': 'Sign in to NotebookLM and retry.'}}, status
        assert status['last_verified_remote']['eligible_sources'] == 0, status
        for data in [ask, goals]:
            assert data['error']['code'] == 'no_synced_sources' and 'answer' not in data and 'sources' not in data, data
        assert call(5, TOOLS[1], {'question': []})['error']['code'] == 'invalid_question'
        assert request('tools/list', 6, {'cursor': 5})['error']['code'] == -32602
        if change:
            change()
            for i, (tool, args) in enumerate(CALLS, 10):
                data = call(i, tool, args)
                assert data['error']['code'] == 'unverified_sources' and set(data) == {'error'}, data
        if link is not None:
            assert not select.select([link], [], [], 0)[0], 'unexpected compatibility frame'
        p.stdin.close()
        if link is not None:
            link.shutdown(socket.SHUT_WR)
        assert p.wait(timeout=12) == 0
        assert not p.stdout.read()
        if not peer_bootstrap:
            assert not p.stderr.read()
        return replies
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        if link is not None:
            link.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('cli', type=Path)
    parser.add_argument('mcp', type=Path)
    parser.add_argument('--baseline-red', action='store_true')
    args = parser.parse_args()
    assert os.geteuid() not in (0, 65534)
    with tempfile.TemporaryDirectory(prefix='mcp-configured-offline-') as tmp:
        root = Path(tmp).resolve()
        home = root / 'home'
        home.mkdir(mode=0o700)
        binaries = root / 'bin'
        binaries.mkdir(mode=0o700)
        cli = binaries / 'ai-memory'
        mcp = binaries / 'memory-rust-mcp-isolated'
        shutil.copy2(args.cli.resolve(strict=True), cli)
        shutil.copy2(args.mcp.resolve(strict=True), mcp)
        compatibility = binaries / 'ai-memory-python'
        compatibility.write_text('#!/bin/sh\nprintf "compatibility-selected\\n"\nexit 99\n')
        compatibility.chmod(0o700)
        marker = home / 'worker-started'
        mock = home / 'mock-python'
        mock.write_text(f'#!/bin/sh\ntouch "{marker}"\nexit 98\n')
        mock.chmod(0o700)
        storage = home / 'explicitly-missing-storage'
        default = home / 'unused-default-storage'
        env = {'HOME': str(home), 'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8',
               **{f'XDG_{name}_HOME': str(home / name.lower()) for name in ('CONFIG', 'DATA', 'CACHE', 'STATE')}}
        archive = home / 'fixture.sqlite'
        subprocess.run([cli, '--db', archive, 'init', '--notebook-id', 'synthetic-offline'],
                       env=env, check=True, capture_output=True, timeout=15)
        with sqlite3.connect(archive) as db:
            def set_value(key, value):
                with db:
                    db.execute('INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)', (key, json.dumps(value)))
            set_value('storage_path', str(storage))
            # Keep WAL/SHM pinned across the subprocess runs, just as the existing configured fixture.
            db.execute('SELECT 1 FROM sqlite_schema').fetchone()
            oracle = exercise([mcp, '--stdio-configured-v1', archive, default, mock], env, True)
            assert not marker.exists(), 'existing configured local refusal already started a private worker'
            print('existing configured typed control: three tools, local auth/no-source payloads, zero private worker starts')
            probe = [mcp, '--ordinary-local-check-v1', archive]
            installed = [cli, '--db', archive, 'mcp']
            if args.baseline_red:
                p = subprocess.run(probe, env=env, input=b'', capture_output=True, timeout=12)
                assert p.returncode == 78, p
                p = subprocess.run(installed, env=env, input=b'', capture_output=True, timeout=12)
                assert p.returncode == 99 and p.stdout == b'compatibility-selected\n', p
                print('baseline: native probe refused; ordinary installed command selected Python compatibility sibling')
                return
            assert subprocess.run(probe, env=env, input=b'', capture_output=True, timeout=12).returncode == 0
            assert exercise(installed, env) == oracle
            assert exercise([mcp, '--ordinary-local-v1', archive], env) == oracle
            print('direct and installed native stdio: exact typed-control response parity')
            exercise(installed, env, change=lambda: storage.write_text('synthetic marker; not credential contents'))
            storage.unlink()
            exercise(installed, env, change=lambda: set_value('storage_path', None))
            set_value('storage_path', str(storage))
            print('storage appearance and explicit-path removal: all three tools fail closed')
            # Nonempty storage, implicit default, Docs and custom triggers are not admitted.
            for key, value in [('storage_path', None), ('storage_path', 'relative'), ('docs_web_session', 'background')]:
                set_value(key, value)
                assert subprocess.run(probe, env=env, input=b'', capture_output=True, timeout=12).returncode == 78, key
                set_value('storage_path', str(storage))
                set_value('docs_web_session', None)
            storage.write_text('synthetic marker')
            assert subprocess.run(probe, env=env, input=b'', capture_output=True, timeout=12).returncode == 78
            storage.unlink()
            with db:
                db.execute('CREATE TRIGGER synthetic_trigger AFTER INSERT ON checkpoints BEGIN SELECT 1; END')
            assert subprocess.run(probe, env=env, input=b'', capture_output=True, timeout=12).returncode == 78
            assert not marker.exists()
            with db:
                db.execute('DROP TRIGGER synthetic_trigger')
            # A qualified pending local conversation is still empty eligible
            # scope. Compare the full status, not just the refusal code.
            cid = 'CX-0123456789ABCDEF'
            mid = 'c' * 64
            with db:
                db.execute('INSERT INTO conversations(id,external_id,platform,account,models) VALUES(?,?,?,?,?)',
                           (cid, 'synthetic', 'chatgpt', 'synthetic', '[]'))
                db.execute('INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash) VALUES(?,?,?,?,?,?,?,?)',
                           (mid, cid, 'native', 1, 'user', 'text', 'synthetic evidence', 'synthetic-hash'))
            pending = exercise([mcp, '--stdio-configured-v1', archive, default, mock], env, True)
            assert exercise(installed, env) == pending
            print('pending local history: exact full configured status parity')

            def add_eligible_source():
                outbound = f'### {cid} · 0001 · User · Unknown\n\nsynthetic evidence\n\n---\n'.encode()
                digest = hashlib.sha256(outbound).hexdigest()
                with db:
                    db.execute('INSERT INTO segments(id,state,revision,created_at,content_hash,word_count) VALUES(?,?,?,?,?,?)',
                               ('SEG-001', 'sealed', 1, '2026-01-01', 'synthetic-hash', 2))
                    db.execute('INSERT INTO segment_messages VALUES(?,?,?)', ('SEG-001', mid, 0))
                    db.execute('INSERT INTO source_map VALUES(?,?,?)', ('SEG-001', 'synthetic-source', 1))
                    db.execute('INSERT INTO outbound_revisions VALUES(?,?,?,?,?)', ('SEG-001', 1, 3, digest, outbound))
                    db.execute('INSERT INTO source_receipts VALUES(?,?,?,?,?,?,?)', ('synthetic-source', 'SEG-001', 1, 3, digest, 1.0, 'ready'))
                    db.execute('INSERT INTO registered_sources VALUES(?)', ('synthetic-source',))

            exercise(installed, env, change=add_eligible_source)
            assert subprocess.run(probe, env=env, input=b'', capture_output=True, timeout=12).returncode == 78
            # A stale or corrupt receipt must not be turned into empty scope.
            with db:
                db.execute('UPDATE segments SET revision=2')
            assert subprocess.run(probe, env=env, input=b'', capture_output=True, timeout=12).returncode == 78
            with db:
                db.execute('UPDATE segments SET revision=1')
                db.execute('UPDATE outbound_revisions SET snapshot=?', (b'corrupt',))
            assert subprocess.run(probe, env=env, input=b'', capture_output=True, timeout=12).returncode == 78
            assert not marker.exists()
            print('eligible source appearance: all three tools withheld; 8 unsupported admission cases preserved; zero private worker starts')


if __name__ == '__main__':
    main()
