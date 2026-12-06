"""Ordinary local-only import with stored NotebookLM ID, no provider work."""

import argparse
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

from check_isolated_bound_append import snapshot
from check_private_codex_first_rollout import canonical_source
from check_wheel_opencode_collect import sqlite_fixture, sqlite_turn

CONFIGURED_AUDIT = r"""
import json, runpy, sqlite3, sys
from contextlib import closing
from pathlib import Path

case = sys.argv[1]
platform = sys.argv[4]
database = Path.cwd() / "data/conversations.sqlite"
events = []

# This is test instrumentation of two plausible interleavings. A separate
# writer commits the exact setting; the installed package does not receive
# any user switch/force mode. The malicious/rebinding witness deliberately
# bypasses the real cooperating application lock on disposable data only.
def set_raw(key, value):
    with closing(sqlite3.connect(database)) as other, other:
        other.execute("UPDATE settings SET value=? WHERE key=?", (value, key))

from ai_memory import auto_publish, rust_codex_first, rust_opencode_json
bridge = rust_codex_first if platform == "codex" else rust_opencode_json

def activate_queue():
    with closing(sqlite3.connect(database)) as other, other:
        other.executescript('''
            INSERT INTO segments(id,state,revision,created_at) VALUES('SEG-1','sealed',1,'2026-01-01');
            INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(1,'SEG-1',1,'Fixture','pending');
        ''')

def publisher(store):
    events.append("kick-requested")
    assert case == "ineligible", "proved local-only import called publisher"

auto_publish.kick_sync = publisher
original_reply = bridge._reply

def reply(*args):
    answer = original_reply(*args)
    if case == "post-commit-enable":
        assert answer["imported_conversations"] == 1
        set_raw("tui_auto_sync", "true")
        events.append("auto-enabled-after-native-commit")
    return answer

bridge._reply = reply

def binding_aba():
    set_raw("notebook_id", '"temporary-synthetic-provider"')
    set_raw("notebook_id", '"synthetic-configured-never-published"')

def trace(event, args):
    if event != "subprocess.Popen":
        return
    if {"--private-opencode-decode","--private-codex-decode"}.intersection(args[1]):
        events.append("sealed-native-read")
        if case == "binding-aba-while-decoding":
            binding_aba()
    if {"--private-opencode-json","--private-codex-first"}.intersection(args[1]):
        helper = "codex-first" if platform == "codex" else "opencode-json"
        assert Path(args[0]).readlink().name == f"memfd:memory-{helper}-executable (deleted)"
        events.append("sealed-native-write")
        if case == "rebind-before-native":
            set_raw("notebook_id", '"different-synthetic-provider"')
        if case == "queue-before-native":
            activate_queue()
    if "--disable-warning=ExperimentalWarning" in args[1]:
        events.append("node")

    assert "ai_memory.auto_publish" not in args[1], "provider job spawned"

sys.addaudithook(trace)
sys.argv = sys.argv[2:]
try:
    runpy.run_path(sys.argv[0], run_name="__main__")
finally:
    print(json.dumps(events), file=sys.stderr)
"""


def env_for(cwd, no_node):
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in {"AI_MEMORY_DB", "PYTHONPATH"}
        and not k.startswith("AI_MEMORY_RUST_CODEX_FIRST_")
    }
    env["PYTHONHASHSEED"] = "0"
    if no_node:
        env["PATH"] = str(cwd / "deliberately-not-installed")
        assert shutil.which("node", path=env["PATH"]) is None
    return env


def audited(command, cwd, source, case, platform, *, code=0, no_node=None):
    if no_node is None:
        no_node = True
    result = subprocess.run(
        [
            command.with_name("python"),
            "-c",
            CONFIGURED_AUDIT,
            case,
            command,
            "collect",
            platform,
            source,
        ],
        env=env_for(cwd, no_node),
        cwd=cwd,
        capture_output=True,
        text=True,
        timeout=40,
    )
    assert result.returncode == code, (result.stdout, result.stderr)
    return json.loads(result.stdout), json.loads(result.stderr)


def collect(command, cwd, source, platform, *, no_node=False):
    result = subprocess.run(
        [command, "collect", platform, source],
        env=env_for(cwd, no_node),
        cwd=cwd,
        capture_output=True,
        text=True,
        timeout=40,
        check=True,
    )
    return json.loads(result.stdout)


def run(cli, legacy, audit, work, platform, *, multi_profile=False, sqlite_version=1):
    from ai_memory.store import Store

    with tempfile.TemporaryDirectory(prefix="memory-no-provider-work-", dir=work) as tmp:
        root = Path(tmp)
        if platform == "codex":
            (root / "input").mkdir(mode=0o700)
            source = canonical_source(root)
        else:
            source = sqlite_fixture(root / "synthetic-private-donor", sqlite_version)
        read_event = "sealed-native-read"
        expected_events = [read_event, "sealed-native-write"]
        relative_db = Path("data/conversations.sqlite")

        def pair(label, state="cold"):
            use, expect = root / f"{label}-native", root / f"{label}-oracle"
            for path in (use, expect):
                (path / "data").mkdir(mode=0o700, parents=True)
            with Store(use / relative_db) as store:
                store.archive_instance_id()
                store.set_setting("notebook_id", "synthetic-configured-never-published")
                store.set_setting("tui_auto_sync", False)
                if multi_profile:
                    for donor, account in (("opencode", "foreign-profile"), ("codex", "local")):
                        store.ingest(
                            {
                                "external_id": "ses_donor",
                                "platform": donor,
                                "account": account,
                                "title": "Unrelated profile Монгол",
                                "updated_at": "2026-01-01T00:00:00Z",
                                "messages": [
                                    {
                                        "native_id": "same-looking-id",
                                        "sequence": 1,
                                        "role": "user",
                                        "text": "unchanged foreign row",
                                    }
                                ],
                            }
                        )
                if state == "published":
                    store.connection.execute("INSERT INTO registered_sources VALUES ('historical')")
                    store.connection.commit()
                elif state == "unknown":
                    store.set_setting("notebook_identity", {"synthetic": True})
                elif state == "active-publication":
                    store.set_setting("tui_auto_sync", True)
            shutil.copyfile(use / relative_db, expect / relative_db)
            (expect / relative_db).chmod(0o600)
            return use, expect

        public = pair("public")
        observed = pair("audited")
        race = pair("race")
        denied = pair("stale")
        aba = pair("aba")
        queued = pair("queued-between")

        states = ("first", "append", "replay") if platform == "codex" else ("first", "append")
        for state in states:
            if state == "append":
                if platform == "codex":
                    last = json.loads(source.read_bytes().splitlines()[-1])
                    last["timestamp"] = "2026-01-01T12:00:03.078Z"
                    last["payload"]["id"] = "synthetic-configured-last"
                    with source.open("a", encoding="utf-8") as file:
                        file.write(json.dumps(last, ensure_ascii=False) + "\n")
                else:
                    sqlite_turn(source, sqlite_version, 2)
            a, b = public
            x = collect(cli, a, source, platform, no_node=True)
            y = collect(legacy, b, source, platform)
            assert x == y
            assert x["unchanged"] is (state == "replay") and x["imported_conversations"] == int(
                state != "replay"
            )
            assert snapshot(a / relative_db) == snapshot(b / relative_db)

            a, b = observed
            x, events = audited(audit, a, source, "stable", platform)
            y = collect(legacy, b, source, platform)
            assert x == y and events == expected_events
            assert snapshot(a / relative_db) == snapshot(b / relative_db)

        a, b = race
        x, events = audited(audit, a, source, "post-commit-enable", platform)
        y = collect(legacy, b, source, platform)
        assert x == y and events == [*expected_events, "auto-enabled-after-native-commit"]
        with Store(b / relative_db, existing=True) as provider_toggle:
            provider_toggle.set_setting("tui_auto_sync", True)
        assert snapshot(a / relative_db) == snapshot(b / relative_db)

        a, b = denied
        x, events = audited(audit, a, source, "rebind-before-native", platform, code=1)
        assert "no fallback was attempted" in x["error"]["message"]
        assert events == expected_events
        with Store(b / relative_db, existing=True) as reconfigured:
            reconfigured.set_setting("notebook_id", "different-synthetic-provider")
        assert snapshot(a / relative_db) == snapshot(b / relative_db)

        a, b = aba
        x, events = audited(audit, a, source, "binding-aba-while-decoding", platform, code=1)
        assert "no fallback was attempted" in x["error"]["message"]
        assert events == [read_event]
        assert snapshot(a / relative_db) == snapshot(b / relative_db)

        a, b = queued
        x, events = audited(audit, a, source, "queue-before-native", platform, code=1)
        assert "no fallback was attempted" in x["error"]["message"]
        assert events == expected_events
        with Store(b / relative_db, existing=True) as queued_oracle:
            queued_oracle.connection.executescript("""
                INSERT INTO segments(id,state,revision,created_at) VALUES('SEG-1','sealed',1,'2026-01-01');
                INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(1,'SEG-1',1,'Fixture','pending');
            """)
        assert snapshot(a / relative_db) == snapshot(b / relative_db)

        for state in ("published", "unknown", "active-publication"):
            a, b = pair(state, state)
            x, events = audited(audit, a, source, "ineligible", platform, no_node=False)
            # The tests never call the real publisher with enabled auto.
            if state == "active-publication":
                y, same = audited(legacy, b, source, "ineligible", platform, no_node=False)
                assert same == events
            else:
                y = collect(legacy, b, source, platform)
            assert x == y and events == ["node", "kick-requested"]
            assert snapshot(a / relative_db) == snapshot(b / relative_db)

        if multi_profile:
            a, b = public
            x = collect(cli, a, source, platform, no_node=True)
            y = collect(legacy, b, source, platform)
            assert x == y and x["unchanged"]
            assert snapshot(a / relative_db) == snapshot(b / relative_db)
            for ambiguity in ("competing-source", "legacy-alias", "unpaired-local-account"):
                a, b = pair(ambiguity)
                for location in (a, b):
                    with Store(location / relative_db, existing=True) as store:
                        if ambiguity == "unpaired-local-account":
                            store.ingest(
                                {
                                    "external_id": "different-local-thread",
                                    "platform": "opencode",
                                    "account": "local",
                                    "messages": [
                                        {
                                            "native_id": "unpaired-local-message",
                                            "sequence": 1,
                                            "role": "user",
                                            "text": "Cannot attribute this to a source",
                                        }
                                    ],
                                }
                            )
                        else:
                            key = (
                                "opencode:local:/synthetic/old.db"
                                if ambiguity == "competing-source"
                                else "message-alias:unclassified"
                            )
                            store.connection.execute(
                                "INSERT INTO checkpoints VALUES (?,?)", (key, "a" * 64)
                            )
                            store.connection.commit()
                x, events = audited(audit, a, source, "ineligible", platform, no_node=False)
                y = collect(legacy, b, source, platform)
                assert x == y and events == ["sealed-native-read", "node", "kick-requested"]
                assert snapshot(a / relative_db) == snapshot(b / relative_db)

        if platform == "codex":
            alias = source.with_name("aliased.jsonl")
            shutil.copyfile(
                Path(__file__).resolve().parent.parent / "tests/fixtures/codex-visible.jsonl", alias
            )
            alias.chmod(0o600)
            a, b = pair("alias")
            x, events = audited(audit, a, alias, "ineligible", platform, no_node=False)
            y = collect(legacy, b, alias, platform)
            assert x == y and events == ["sealed-native-read", "node", "node", "kick-requested"]
            assert snapshot(a / relative_db) == snapshot(b / relative_db)

        print(
            f"WHEEL_CONFIGURED_MULTI_PROFILE_OPENCODE_V{sqlite_version}_PASS"
            if multi_profile
            else f"WHEEL_CONFIGURED_LOCAL_{platform.upper()}_NO_PUBLISH_PASS",
            flush=True,
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("native", type=Path)
    parser.add_argument("legacy", type=Path)
    parser.add_argument("--audit-command", type=Path, required=True)
    parser.add_argument("--work-parent", type=Path, default=Path("/tmp"))
    parser.add_argument("--platform", choices=("opencode", "codex"), default="opencode")
    parser.add_argument("--multi-profile", action="store_true")
    parser.add_argument("--sqlite-version", type=int, choices=(1, 2), default=1)
    args = parser.parse_args()
    if args.multi_profile and args.platform != "opencode":
        parser.error("--multi-profile is the OpenCode donor test")
    run(
        args.native.resolve(),
        args.legacy.resolve(),
        args.audit_command.resolve(),
        args.work_parent.resolve(),
        args.platform,
        multi_profile=args.multi_profile,
        sqlite_version=args.sqlite_version,
    )
