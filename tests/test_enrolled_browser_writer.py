"""Generated launcher + real local socket frames; peer credential shim only in this fixture."""

import json
import os
import queue
import shutil
import socket
import struct
import subprocess
import sys
import threading
from pathlib import Path

import pytest

INSTANCE = "a" * 32
EXTENSION = "b" * 32
SERVICE_UID = 49211
PORTABLE = {"conversations": 1, "created": 1, "updated": 0, "unchanged": 0}
CHECK_OK = {"version": 1, "status": "ok", "archive_instance_id": INSTANCE}


def exact(peer, length):
    data = bytearray()
    while len(data) < length:
        part = peer.recv(length - len(data))
        if not part:
            raise EOFError
        data.extend(part)
    return bytes(data)


@pytest.mark.skipif(sys.platform != "linux" or os.geteuid() == 0, reason="Unprivileged Linux host")
def test_reviewed_enrollment_launches_service_route_without_local_writer(tmp_path):
    pkg = tmp_path / "lib"
    source = Path(__file__).resolve().parents[1] / "src" / "ai_memory"
    shim = shutil.copytree(source, pkg / "ai_memory")
    home = tmp_path / "home"
    home.mkdir(0o700)
    configure = home / ".config"
    env = {
        **os.environ,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(configure),
        "PYTHONPATH": str(pkg),
    }

    # This test runner cannot provision a different UID. Substitute only
    # the fixture endpoint/peer, in an isolated copy of the package. Check
    # the actual socket's kernel PID and UID even here. No archive exists.
    native = shim / "native.py"
    content = native.read_text()
    content = content.replace(
        'if __name__ == "__main__":\n    main()',
        """
def _fixture_socket(path, uid):
    assert os.fspath(path) == os.environ["MEMORY_FIXTURE_SOCKET"] and uid == 49211
def _deny_local_store(*args, **kwargs):
    raise AssertionError("selected writer must not open the local Store")
_verify_isolated_socket = _fixture_socket
Store = _deny_local_store
if __name__ == "__main__":
    main()""",
    )
    native.write_text(content)
    with (shim / "isolated_browser_writer.py").open("a") as stream:
        stream.write("""
_actual_socket = socket.socket
_fixture_fds = iter(int(n) for n in os.environ["MEMORY_FIXTURE_FDS"].split(",") if n)
class _FixturePeer:
    def __init__(self):
        self.peer = _actual_socket(fileno=next(_fixture_fds))
    def __enter__(self):
        return self
    def __exit__(self, *exc):
        self.peer.close()
    def __getattr__(self, key):
        return getattr(self.peer, key)
    def connect(self, path):
        assert path == os.environ["MEMORY_FIXTURE_SOCKET"]
def _verified_peer(peer, expected_uid):
    pid, uid, _ = _PEER.unpack(peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, _PEER.size))
    return expected_uid == 49211 and pid == int(os.environ["MEMORY_FIXTURE_PID"]) and uid == os.geteuid()
socket.socket = lambda *_, **__: _FixturePeer()
""")

    handle_errors = queue.Queue()
    observed = []
    next_replies = queue.Queue()
    endpoint = Path("/synthetic-writer.sock")
    env.update(MEMORY_FIXTURE_SOCKET=str(endpoint), MEMORY_FIXTURE_PID=str(os.getpid()))

    def serve(peer, response):
        try:
            with peer:
                peer.settimeout(3)
                (size,) = struct.unpack("!I", exact(peer, 4))
                body = json.loads(exact(peer, size))
                assert not peer.recv(1)
                observed.append(body)
                if response is not None:
                    data = json.dumps(response).encode()
                    peer.sendall(struct.pack("!I", len(data)) + data)
        except Exception as error:
            handle_errors.put(error)

    def run(command, stdin=None):
        workers, clients = [], []
        while not next_replies.empty():
            client, server = socket.socketpair()
            clients.append(client)
            worker = threading.Thread(target=serve, args=(server, next_replies.get_nowait()))
            worker.start()
            workers.append(worker)
        fds = tuple(peer.fileno() for peer in clients)
        try:
            return subprocess.run(
                command,
                cwd=home,
                env={**env, "MEMORY_FIXTURE_FDS": ",".join(map(str, fds))},
                input=stdin,
                capture_output=True,
                timeout=15,
                pass_fds=fds,
            )
        finally:
            for peer in clients:
                peer.close()
            for worker in workers:
                worker.join(timeout=4)
                assert not worker.is_alive()
            if not handle_errors.empty():
                raise handle_errors.get_nowait()

    enroll = [
        sys.executable,
        "-m",
        "ai_memory",
        "connect",
        "--isolated-archive-id",
        INSTANCE,
        "--extension-id",
        EXTENSION,
        "--browser",
        "chromium",
        "--isolated-socket",
        str(endpoint),
        "--isolated-service-uid",
        str(SERVICE_UID),
    ]

    denied = run(enroll)
    assert denied.returncode != 0 and not observed and not configure.exists()
    conflicting = run([*enroll, "--reviewed-isolated-writer", "--repair-native"])
    assert conflicting.returncode != 0 and not observed and not configure.exists()
    next_replies.put(CHECK_OK)
    outcome = run([*enroll, "--reviewed-isolated-writer"])
    assert outcome.returncode == 0 and not outcome.stderr
    registered = json.loads(outcome.stdout)
    assert registered["writer"] == "isolated-rust"
    assert "Check connection" in registered["pairing"]
    assert not list(home.rglob("*.sqlite"))
    descriptor = Path(registered["connection_file"])
    assert descriptor.stat().st_mode & 0o777 == 0o600
    assert registered["auto_connect"] is True
    host = json.loads(descriptor.read_bytes())["native_host"]
    manifests = configure / "chromium" / "NativeMessagingHosts"
    paired = json.loads((manifests / f"{host}.json").read_bytes())
    discovery = json.loads((manifests / f"org.ai_memory.connect_{EXTENSION}.json").read_bytes())
    origin = paired["allowed_origins"][0]

    def request(manifest, value, *args):
        data = json.dumps(value).encode()
        result = run([manifest["path"], *(args or [origin])], struct.pack("=I", len(data)) + data)
        assert result.returncode == 0 and not result.stderr
        assert struct.unpack("=I", result.stdout[:4]) == (len(result.stdout[4:]),)
        return json.loads(result.stdout[4:])

    check = {"op": "check", "archive_instance_id": INSTANCE}
    packet = {
        "source": "chatgpt-web",
        "adapter": "chatgpt-web",
        "archive_instance_id": INSTANCE,
        "conversations": [
            {
                "externalId": "fixture",
                "messages": [
                    {"id": "visible", "role": "user", "content": "public fixture"},
                    {
                        "id": "secret",
                        "role": "assistant",
                        "content": "private reasoning",
                        "metadata": {"channel": "analysis"},
                    },
                ],
            }
        ],
    }
    assert request(paired, check, "chrome-extension://" + "c" * 32 + "/") == {
        "error": "unauthorized"
    }
    assert request(paired, check, origin, "--isolated-registered") == {"error": "unauthorized"}
    assert request(paired, {**check, "archive_instance_id": "0" * 32}) == {
        "error": "archive_changed"
    }
    assert request(discovery, packet) == {"error": "invalid_payload"}
    assert len(observed) == 1
    next_replies.put(CHECK_OK)
    assert request(discovery, {"op": "discover"})["archive_instance_id"] == INSTANCE
    next_replies.put(CHECK_OK)
    assert request(paired, check)["archive_instance_id"] == INSTANCE
    next_replies.put({"version": 1, "error": "archive_changed"})
    assert request(paired, packet) == {"error": "archive_changed"}
    assert len(observed) == 4 and all(item["op"] == "check" for item in observed)

    next_replies.put(CHECK_OK)
    next_replies.put({"version": 1, "archive_instance_id": INSTANCE, "receipt": PORTABLE})
    assert request(paired, packet) == PORTABLE
    sent = observed[-1]
    assert sent["archive_instance_id"] == INSTANCE
    assert [m["text"] for m in sent["conversations"][0]["messages"]] == ["public fixture"]
    assert "private reasoning" not in json.dumps(sent)

    next_replies.put(CHECK_OK)
    next_replies.put(None)  # capture reached the socket, reply lost
    body = json.dumps(packet).encode()
    interrupted = run([paired["path"], origin], struct.pack("=I", len(body)) + body)
    assert interrupted.returncode == 75
    assert not interrupted.stdout and not interrupted.stderr
    if node := shutil.which("node"):
        lifecycle = source.parents[1] / "scripts/check_browser_native_resume.mjs"
        lifecycle_result = subprocess.run(
            [node, str(lifecycle), "transport-disconnect"],
            env={**os.environ, "AI_MEMORY_SYNTHETIC_CRASH_POINT": "1"},
            capture_output=True,
            text=True,
            check=True,
            timeout=15,
        )
        assert '"durablePending":true' in lifecycle_result.stdout
        assert "quarantine, no automatic replay" in lifecycle_result.stdout
    assert len(observed) == 8
    config = descriptor.with_name("writer.json")
    original = config.read_bytes()
    config.write_bytes(original.replace(b"49211", b"49212"))
    assert request(paired, packet) == {"error": "archive_unavailable"}
    config.unlink()
    assert request(paired, packet) == {"error": "archive_unavailable"}
    outsider = config.with_name("fake-settings")
    outsider.write_bytes(original)
    outsider.chmod(0o600)
    config.symlink_to(outsider)
    assert request(paired, packet) == {"error": "archive_unavailable"}
    config.unlink()
    os.link(outsider, config)
    assert request(paired, packet) == {"error": "archive_unavailable"}
    assert len(observed) == 8

    # Reviewed enrollment still cannot overwrite an owned but different host
    # manifest, even when the authenticated endpoint validates correctly.
    config.unlink()
    config.write_bytes(original)
    config.chmod(0o600)
    manifest_path = manifests / f"{host}.json"
    manifest_path.write_bytes(b"previous registration")
    next_replies.put(CHECK_OK)
    repeated = run([*enroll, "--reviewed-isolated-writer"])
    assert repeated.returncode != 0
    assert manifest_path.read_bytes() == b"previous registration"
    assert len(observed) == 9 and observed[-1]["op"] == "check"


@pytest.fixture
def synthetic_reviewed_registration(tmp_path, monkeypatch):
    from ai_memory import isolated_browser_writer, native

    home = tmp_path / "home"
    home.mkdir(0o700)
    cfg = home / ".config"
    manifests = cfg / "chromium" / "NativeMessagingHosts"
    registry = home / ".ai-memory-isolated-browser"
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("XDG_CONFIG_HOME", str(cfg))
    monkeypatch.setattr(native, "_verify_isolated_socket", lambda path, uid: None)
    monkeypatch.setattr(
        isolated_browser_writer,
        "query_browser_writer_identity",
        lambda socket, uid, instance: instance,
    )

    def enroll():
        return native.register_isolated(
            INSTANCE,
            EXTENSION,
            "chromium",
            Path("/synthetic-writer.sock"),
            SERVICE_UID,
            reviewed=True,
        )

    return native, manifests, registry, enroll


@pytest.mark.skipif(sys.platform != "linux" or os.geteuid() == 0, reason="Unprivileged Linux host")
@pytest.mark.parametrize("failure", ("error", "race", "interrupt"))
def test_reviewed_install_rolls_back_only_its_own_new_artifacts(
    synthetic_reviewed_registration, monkeypatch, failure
):
    native, manifests, registry, enroll = synthetic_reviewed_registration
    manifest = manifests / f"org.ai_memory.archive_{INSTANCE}.json"
    unrelated = manifests / "unrelated.json"
    unrelated.parent.mkdir(parents=True, mode=0o700)
    unrelated.write_bytes(b"existing file")
    real_link = os.link
    linked = []

    def fail_at_manifest(source, destination, *, follow_symlinks):
        if destination == manifest:
            assert (registry / INSTANCE / EXTENSION / "writer.json").is_file()
            if failure == "interrupt":
                real_link(source, destination, follow_symlinks=follow_symlinks)
                raise KeyboardInterrupt
            if failure == "race":
                destination.write_bytes(b"concurrent manifest")
                destination.chmod(0o600)
            raise FileExistsError("synthetic publication failure")
        linked.append(destination)
        return real_link(source, destination, follow_symlinks=follow_symlinks)

    monkeypatch.setattr(native.os, "link", fail_at_manifest)
    error = KeyboardInterrupt if failure == "interrupt" else native.PublicInputError
    with pytest.raises(error):
        enroll()
    assert len(linked) == 4  # config, paired launcher, descriptor, discovery launcher
    assert unrelated.read_bytes() == b"existing file"
    assert not registry.exists()
    assert not list(manifests.glob(".enroll-*"))
    if failure == "race":
        assert manifest.read_bytes() == b"concurrent manifest"
    else:
        assert not manifest.exists()


@pytest.mark.skipif(sys.platform != "linux" or os.geteuid() == 0, reason="Unprivileged Linux host")
def test_enrollment_keeps_foreign_alias_and_exact_retry_is_nonmutating(
    synthetic_reviewed_registration,
):
    _, manifests, registry, enroll = synthetic_reviewed_registration
    manifests.mkdir(parents=True, mode=0o700)
    alias = manifests / f"org.ai_memory.connect_{EXTENSION}.json"
    alias.write_bytes(b"owned by another archive")
    alias.chmod(0o600)
    result = enroll()
    assert result["auto_connect"] is False
    assert result["writer"] == "isolated-rust"
    assert "Connect a different archive manually" in result["pairing"]
    assert alias.read_bytes() == b"owned by another archive"
    assert not (registry / INSTANCE / EXTENSION / "discover").exists()
    descriptor = Path(result["connection_file"])
    assert set(json.loads(descriptor.read_bytes())) == {
        "schema",
        "application",
        "transport",
        "native_host",
        "archive_instance_id",
    }
    files = [path for root in (registry, manifests) for path in root.rglob("*") if path.is_file()]
    before = [(path.stat().st_ino, path.stat().st_mtime_ns, path.read_bytes()) for path in files]
    assert enroll() == result
    assert [
        (path.stat().st_ino, path.stat().st_mtime_ns, path.read_bytes()) for path in files
    ] == before


@pytest.mark.skipif(sys.platform != "linux" or os.geteuid() == 0, reason="Unprivileged Linux host")
def test_enrolled_rust_launcher_checks_service_before_compatibility(
    synthetic_reviewed_registration,
    tmp_path,
    monkeypatch,
):
    import hashlib
    import shlex

    native, manifests, _, enroll = synthetic_reviewed_registration
    binary = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")
    if not binary:
        pytest.skip("Set the compiled discovery helper path")
    binary = Path(binary).resolve()
    fallback = tmp_path / "pinned-python"
    witness = tmp_path / "capture-stdin"
    python = sys.executable
    fallback.write_text(
        f"#!{python}\n"
        "import pathlib\n"
        f"pathlib.Path({str(witness)!r}).touch()\n"
    )
    fallback.chmod(0o700)
    monkeypatch.setattr(native.sys, "executable", str(fallback))
    from ai_memory import _native_helpers

    real_helper = _native_helpers.bundled_helper
    monkeypatch.setattr(
        _native_helpers,
        "bundled_helper",
        lambda name: binary if name == "memory-rust-native-discovery" else real_helper(name),
    )
    result = enroll()
    assert result["native_host_stdio"] == "rust"
    descriptor = Path(result["connection_file"])
    host = json.loads(descriptor.read_text())["native_host"]
    paired = json.loads((manifests / f"{host}.json").read_text())
    discover = json.loads((manifests / f"org.ai_memory.connect_{EXTENSION}.json").read_text())
    script = Path(paired["path"]).read_text()
    executable = shlex.split(script.splitlines()[1])
    assert executable[1:4] == [str(binary), "--isolated-native-stdio", "paired"]
    assert hashlib.sha256(binary.read_bytes()).hexdigest() in executable
    origin = paired["allowed_origins"][0]

    def request(manifest, frame, *origins):
        completed = subprocess.run(
            [manifest["path"], *(origins or [origin])],
            input=frame,
            capture_output=True,
            check=True,
            timeout=15,
        )
        assert not completed.stderr
        assert struct.unpack("=I", completed.stdout[:4]) == (len(completed.stdout[4:]),)
        return json.loads(completed.stdout[4:])

    def frame(body):
        return struct.pack("=I", len(body)) + body

    check = frame(json.dumps({"op": "check", "archive_instance_id": INSTANCE}).encode())
    wrong = frame(json.dumps({"op": "check", "archive_instance_id": "0" * 32}).encode())
    capture = frame(
        f' {{ "archive_instance_id" : "{INSTANCE}", "source" : "fixture" }}  \n'.encode()
    )
    assert request(paired, check, "unauthorized") == {"error": "unauthorized"}
    assert request(paired, check, origin, "--isolated-capture-only") == {"error": "unauthorized"}
    assert request(paired, wrong) == {"error": "archive_changed"}
    assert request(paired, b"\x00\x00") == {"error": "invalid_payload"}
    assert request(discover, capture) == {"error": "invalid_payload"}
    # No daemon in this local fixture: Rust fails closed, never trying Python
    # or a local store on an admitted read or a lost identity response.
    assert request(paired, check) == {"error": "archive_unavailable"}
    assert not witness.exists()
    assert request(paired, capture + check) == {"error": "archive_unavailable"}
    assert not witness.exists()
    for adapter in ("chatgpt-web", "claude-web", "dot-web"):
        body = json.dumps(basic_browser_packet(adapter), ensure_ascii=False).encode()
        assert request(paired, frame(body)) == {"error": "archive_unavailable"}
        assert not witness.exists()

    config = descriptor.with_name("writer.json")
    config.write_bytes(config.read_bytes() + b" ")
    assert request(paired, capture) == {"error": "archive_unavailable"}
    assert not witness.exists()


def test_normalization_only_child_matches_legacy_oracle_and_cannot_select_transport(tmp_path):
    from ai_memory.ingest import _normalize_packet

    def frame(data):
        body = json.dumps(data, ensure_ascii=False).encode()
        return struct.pack("=I", len(body)) + body

    def run(mode, body, *args):
        child = subprocess.run(
            [sys.executable, "-m", "ai_memory.native", "--isolated-normalize-only", mode, *args],
            input=body,
            capture_output=True,
            check=True,
            timeout=10,
        )
        assert not child.stderr
        assert struct.unpack("=I", child.stdout[:4]) == (len(child.stdout[4:]),)
        return json.loads(child.stdout[4:])

    for adapter in ("chatgpt-web", "claude-web", "dot-web"):
        packet = basic_browser_packet(adapter)
        if adapter == "chatgpt-web":
            packet["source"] = "chatgpt-web-workspace"
            packet["conversations"][0]["metadata"].pop("capturePrincipal")
        rows = _normalize_packet(packet)
        expected = {"version": 1, "archive_instance_id": INSTANCE, "conversations": rows}
        assert run("raw", frame(packet)) == expected
        assert run("compare", frame(packet) + frame(rows)) == expected
        assert run("compare", frame(packet) + frame([])) == {"error": "archive_unavailable"}
        assert run("raw", frame(packet) + b"x") == {"error": "invalid_payload"}
        assert run("raw", frame(packet), str(tmp_path / "not-a-socket")) == {
            "error": "invalid_payload"
        }


def basic_browser_packet(adapter):
    if adapter == "dot-web":
        room = "a" * 64 + "~" + "b" * 32
        return {
            "source": adapter,
            "adapter": adapter,
            "archive_instance_id": INSTANCE,
            "conversations": [
                {
                    "provider": "openai",
                    "externalId": "dot:" + room,
                    "title": "Visible synthetic Dot",
                    "model": None,
                    "metadata": {
                        "accountId": "verified-account",
                        "capturePrincipal": ["verified-user", "verified-account"],
                        "url": "https://chatgpt.com/dots/" + room,
                    },
                    "messages": [
                        {
                            "role": "assistant",
                            "content": "Visible Dot text",
                            "createdAt": 1700000000123,
                            "updatedAt": 1700000000456,
                            "model": None,
                            "metadata": {"id": "opaque~stable-id"},
                        }
                    ],
                }
            ],
        }
    account_key = "accountId" if adapter == "chatgpt-web" else "orgId"
    return {
        "source": adapter,
        "adapter": adapter,
        "archive_instance_id": INSTANCE,
        "conversations": [
            {
                "externalId": "synthetic-source",
                "title": "Монгол",
                "workspace": "Project",
                "createdAt": 951782400123,
                "updatedAt": 1700000015000,
                "model": "model-header",
                "metadata": {
                    "url": "https://example.test/source",
                    account_key: "account-synthetic",
                    "capturePrincipal": ["user-synthetic", "account-synthetic"],
                },
                "messages": [
                    {
                        "role": "user",
                        "id": "fallback-id",
                        "clientId": "preferred-id",
                        "content": "raw ignored due to parts",
                        "createdAt": -1,
                        "model": "a",
                        "metadata": {"id": "secondary-id", "kind": "progress"},
                        "parts": [
                            {"type": "text", "text": " a", "updatedAt": 2},
                            {"type": "text", "text": "private sentinel", "visibility": "hidden"},
                            {"type": "text", "text": "🦀\x00\r\n", "updatedAt": 4},
                        ],
                    },
                    {
                        "role": "assistant",
                        "content": "plain",
                        "metadata": {"id": "stable-assistant"},
                        "parts": [
                            {"type": "text", "text": "first"},
                            {"type": "thinking", "text": "private sentinel"},
                            {"type": "thinking", "text": "visible", "visibility": "ui"},
                            {"type": "text", "text": "last"},
                        ],
                        "model": "a",
                    },
                    {
                        "role": "assistant",
                        "content": "private sentinel",
                        "metadata": {"visibility": "hidden"},
                    },
                    {
                        "role": "assistant",
                        "content": "private sentinel",
                        "metadata": {"channel": "analysis"},
                    },
                    {
                        "role": "assistant",
                        "id": "stable-plain",
                        "content": "plain fallback",
                        "updatedAt": 4,
                    },
                ],
            }
        ],
    }


def test_claimed_capture_normalization_mismatch_never_sends_to_either_writer(monkeypatch):
    import copy
    import io

    from ai_memory import isolated_browser_writer, native
    from ai_memory.ingest import _normalize_packet

    socket_path = Path("/synthetic.sock")
    monkeypatch.setattr(native, "_isolated_config", lambda *args: (socket_path, SERVICE_UID))
    monkeypatch.setattr(
        isolated_browser_writer,
        "query_browser_writer_identity",
        lambda *args: INSTANCE,
    )
    submitted = []
    monkeypatch.setattr(
        isolated_browser_writer,
        "save_normalized_browser_packet",
        lambda *args: submitted.append(args) or PORTABLE,
    )

    def denied(*args):
        raise AssertionError("normalization failure must not retry the legacy writer")

    monkeypatch.setattr(isolated_browser_writer, "save_browser_packet", denied)
    monkeypatch.setattr(native, "Store", denied)
    packet = basic_browser_packet("chatgpt-web")
    original = json.dumps(packet, ensure_ascii=False).encode()
    expected = _normalize_packet(packet)
    reviewed = json.dumps(expected, ensure_ascii=False).encode()
    origin = f"chrome-extension://{EXTENSION}/"
    args = ["paired", "/fixture.json", "d" * 64, INSTANCE, origin, origin]

    def request(payload, *, tail=b""):
        first = struct.pack("=I", len(original)) + original
        second = struct.pack("=I", len(payload)) + payload
        return native._isolated_request(
            args,
            io.BytesIO(first + second + tail),
            capture_only=True,
            normalized=True,
        )

    for key, value in (("sequence", True), ("text", "tampered"), ("native_id", "another")):
        forged = copy.deepcopy(expected)
        forged[0]["messages"][0][key] = value
        assert request(json.dumps(forged).encode()) == {"error": "archive_unavailable"}
    assert request(reviewed, tail=b"extra") == {"error": "archive_unavailable"}
    assert request(b'[{"account":"x","account":"y"}]') == {"error": "archive_unavailable"}
    assert not submitted
    assert request(reviewed) == PORTABLE
    assert submitted == [(socket_path, SERVICE_UID, INSTANCE, expected)]
