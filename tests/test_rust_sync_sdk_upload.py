"""One-shot SDK sidecar exercised through the actual pinned SDK's MockTransport."""
import asyncio
import ctypes
import errno
import fcntl
import hashlib
import io
import json
import os

import httpx
import pytest
from test_upload_registration import SOURCE_ID, synthetic_sdk

from ai_memory import rust_sync_sdk_upload as upload
from ai_memory.rust_sync_sdk_upload import _exchange

REQUEST_ID = "ab" * 16
NOTEBOOK_ID = "notebook-1"
DATA = "Synthetic approved Markdown: Монгол\n".encode()
SHA = hashlib.sha256(DATA).hexdigest()
TITLE = f"SEG-001-r2-{SHA[:16]}.md"


def frame(**fields):
    return json.dumps(fields).encode() + b"\n"


def input_stream(*, grant=SOURCE_ID, payload=DATA, extra=b""):
    raw = frame(kind="upload", request_id=REQUEST_ID, notebook_id=NOTEBOOK_ID,
                storage_path=None, title=TITLE, sha256=SHA, size=len(DATA))
    raw += payload
    if grant is not None:
        raw += frame(kind="registration_committed", request_id=REQUEST_ID, source_id=grant)
    return io.BytesIO(raw + extra)


def output_frames(output):
    return [json.loads(line) for line in output.getvalue().splitlines()]


@pytest.fixture(params=["runtime", "libc"])
def memfd_mode(monkeypatch, request):
    # Force the missing-wrapper path even on builds providing it.
    if request.param == "libc":
        for name in ("memfd_create", "MFD_CLOEXEC", "MFD_ALLOW_SEALING"):
            monkeypatch.delattr(os, name, raising=False)


@pytest.mark.asyncio
@pytest.mark.parametrize("result", ["match", "wrong-source", "no-grant", "trailing", "lost-finalize", "wrong-bytes"])
async def test_sdk_upload_wire_orders_durable_native_ack_before_real_sdk_body(monkeypatch, result, memfd_mode):
    monkeypatch.setattr("test_upload_registration.TITLE", TITLE)
    events = []
    output = io.BytesIO()

    async def prove_gate():
        assert output_frames(output) == [
            {"kind": "registration", "request_id": REQUEST_ID, "source_id": SOURCE_ID},
        ]

    async def finalize(_request, raw):
        assert raw == DATA
        if result == "lost-finalize":
            raise httpx.ReadError("synthetic loss")

    adapter, _ = synthetic_sdk(monkeypatch, events, pause_start=prove_gate, after_finalize=finalize)

    original = adapter.upload_tracked

    async def sealed_upload(path, title, record):
        fd = int(path.name)
        assert fcntl.fcntl(fd, fcntl.F_GETFD) & fcntl.FD_CLOEXEC
        assert fcntl.fcntl(fd, getattr(fcntl, "F_GET_SEALS", 1034)) & 15 == 15
        assert os.pread(fd, len(DATA) + 1, 0) == DATA
        with pytest.raises(PermissionError):
            os.pwrite(fd, b"x", 0)
        with pytest.raises(PermissionError):
            os.ftruncate(fd, 0)
        return await original(path, title, record)

    monkeypatch.setattr(adapter, "upload_tracked", sealed_upload)

    def factory(notebook_id, storage):
        assert (notebook_id, storage) == (NOTEBOOK_ID, None)
        return adapter

    grant = {"wrong-source": "different-id", "no-grant": None}.get(result, SOURCE_ID)
    payload = b"x" * len(DATA) if result == "wrong-bytes" else DATA
    stream = input_stream(grant=grant, payload=payload, extra=b"x" if result == "trailing" else b"")
    await _exchange(stream, output, factory)
    replies = output_frames(output)
    if result == "wrong-bytes":
        assert events == []
        assert replies == [{"kind": "unconfirmed", "request_id": REQUEST_ID}]
        return
    assert replies[0] == {"kind": "registration", "request_id": REQUEST_ID, "source_id": SOURCE_ID}
    outcome = {"kind": "complete" if result == "match" else "unconfirmed",
               "request_id": REQUEST_ID, "source_id": SOURCE_ID}
    assert replies == [replies[0], outcome]
    if result in {"match", "lost-finalize"}:
        assert events == ["register", "start", DATA]
    else:
        assert events == ["register"]


@pytest.mark.asyncio
async def test_invalid_header_never_constructs_sdk():
    def never(*_):
        raise AssertionError("SDK constructed without a qualified upload command")

    duplicate = b'{"kind":"upload","kind":"upload"}\n'
    with pytest.raises(ValueError):
        await _exchange(io.BytesIO(duplicate), io.BytesIO(), never)


@pytest.mark.asyncio
async def test_real_pipe_registration_cannot_start_sdk_without_grant_and_eof(monkeypatch, memfd_mode):
    monkeypatch.setattr("test_upload_registration.TITLE", TITLE)
    events = []
    adapter, _ = synthetic_sdk(monkeypatch, events)
    request_reader, request_writer = os.pipe()
    reply_reader, reply_writer = os.pipe()

    def serve():
        with os.fdopen(request_reader, "rb") as inbound, os.fdopen(reply_writer, "wb") as outbound:
            asyncio.run(_exchange(inbound, outbound, lambda _notebook, _storage: adapter))

    worker = asyncio.create_task(asyncio.to_thread(serve))
    try:
        with os.fdopen(request_writer, "wb") as request, os.fdopen(reply_reader, "rb") as output:
            request.write(input_stream(grant=None).getvalue())
            request.flush()
            registered = await asyncio.wait_for(asyncio.to_thread(output.readline), timeout=3)
            assert json.loads(registered) == {
                "kind": "registration", "request_id": REQUEST_ID, "source_id": SOURCE_ID,
            }
            assert events == ["register"]
            request.write(frame(kind="registration_committed", request_id=REQUEST_ID,
                                source_id=SOURCE_ID))
            request.flush()
            # A grant is not released while additional unvalidated frames
            # could still be queued behind it; the native peer closes stdin.
            await asyncio.sleep(0.025)
            assert events == ["register"]
            request.close()
            completed = await asyncio.wait_for(asyncio.to_thread(output.readline), timeout=3)
            assert json.loads(completed) == {
                "kind": "complete", "request_id": REQUEST_ID, "source_id": SOURCE_ID,
            }
            assert events == ["register", "start", DATA]
    finally:
        await asyncio.wait_for(worker, timeout=3)


@pytest.mark.asyncio
@pytest.mark.parametrize("same_inventory", [True, False])
async def test_resident_transition_reuses_verified_adapter_without_reconnect(monkeypatch, same_inventory, memfd_mode):
    from ai_memory.rust_sync_sdk_upload import _resident_exchange

    monkeypatch.setattr("test_upload_registration.TITLE", TITLE)
    events, calls = [], []
    adapter, sdk = synthetic_sdk(monkeypatch, events)

    def real_adapter(notebook_id, storage_path):
        calls.append((notebook_id, storage_path))
        assert len(calls) == 1
        return adapter

    original = adapter.upload_tracked

    async def upload_through_same_connected_sdk(path, title, record):
        assert adapter._client is sdk
        return await original(path, title, record)

    monkeypatch.setattr(adapter, "upload_tracked", upload_through_same_connected_sdk)
    digest = hashlib.sha256(b"[]").hexdigest() if same_inventory else "0" * 64
    prefix = frame(kind="inventory", request_id=REQUEST_ID, notebook_id=NOTEBOOK_ID, storage_path=None)
    request = frame(kind="upload", request_id=REQUEST_ID, notebook_id=NOTEBOOK_ID,
                    storage_path=None, title=TITLE, sha256=SHA, size=len(DATA),
                    inventory_sha256=digest)
    grant = frame(kind="registration_committed", request_id=REQUEST_ID, source_id=SOURCE_ID)
    stream = io.BytesIO(prefix + request + DATA + grant)
    output = io.BytesIO()
    if same_inventory:
        await _resident_exchange(stream, output, real_adapter)
        assert events == ["register", "start", DATA]
        assert [r["kind"] for r in output_frames(output)] == [
            "inventory_complete", "registration", "complete",
        ]
    else:
        with pytest.raises(ValueError, match="not approved for resident inventory"):
            await _resident_exchange(stream, output, real_adapter)
        assert events == []
        assert [r["kind"] for r in output_frames(output)] == ["inventory_complete"]
    assert calls == [(NOTEBOOK_ID, None)]


def test_memfd_prefers_native_wrapper_and_passes_linux_flags(monkeypatch):
    calls = []

    def native(name, flags):
        calls.append((name, flags))
        return 123

    def unexpected_libc(*_args, **_kwargs):
        pytest.fail("libc fallback invoked with a native wrapper present")

    monkeypatch.setattr(os, "memfd_create", native, raising=False)
    monkeypatch.setattr(ctypes, "CDLL", unexpected_libc)
    assert upload._create_sealable_memfd() == 123
    assert calls == [("ai-memory-approved-upload", 3)]


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["native-error", "missing-symbol", "libc-error"])
async def test_memfd_allocation_failure_is_unconfirmed_without_sdk(monkeypatch, failure):
    def native(*_):
        raise OSError(errno.EMFILE, "synthetic native failure")

    class FailedCreate:
        def __call__(self, name, flags):
            assert name == b"ai-memory-approved-upload"
            assert flags == 3
            ctypes.set_errno(errno.EMFILE)
            return -1

    class FailedLibc:
        memfd_create = FailedCreate()

    if failure == "native-error":
        monkeypatch.setattr(os, "memfd_create", native, raising=False)

        def unexpected_libc(*_args, **_kwargs):
            pytest.fail("native allocation failure must not trigger fallback")

        monkeypatch.setattr(ctypes, "CDLL", unexpected_libc)
    else:
        monkeypatch.delattr(os, "memfd_create", raising=False)
        monkeypatch.setattr(
            ctypes, "CDLL",
            lambda *_args, **_kwargs: object() if failure == "missing-symbol" else FailedLibc(),
        )

    def never(*_):
        pytest.fail("SDK constructed without a sealed snapshot")

    output = io.BytesIO()
    await _exchange(input_stream(), output, never)
    assert output_frames(output) == [{"kind": "unconfirmed", "request_id": REQUEST_ID}]


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["add-seals", "missing-seals", "get-seals"])
async def test_memfd_seal_failure_closes_fd_before_sdk(monkeypatch, failure, memfd_mode):
    created = []
    create = upload._create_sealable_memfd
    real_fcntl = fcntl.fcntl

    def tracked_create():
        fd = create()
        created.append(fd)
        return fd

    def broken_fcntl(fd, op, *args):
        if op == getattr(fcntl, "F_ADD_SEALS", 1033) and failure == "add-seals":
            raise OSError(errno.EPERM, "synthetic seal failure")
        if op == getattr(fcntl, "F_GET_SEALS", 1034):
            if failure == "get-seals":
                raise OSError(errno.EINVAL, "synthetic seal query failure")
            if failure == "missing-seals":
                return 0
        return real_fcntl(fd, op, *args)

    def never(*_):
        pytest.fail("SDK constructed without verified seals")

    monkeypatch.setattr(upload, "_create_sealable_memfd", tracked_create)
    monkeypatch.setattr(fcntl, "fcntl", broken_fcntl)
    output = io.BytesIO()
    await _exchange(input_stream(), output, never)
    assert output_frames(output) == [{"kind": "unconfirmed", "request_id": REQUEST_ID}]
    assert len(created) == 1
    with pytest.raises(OSError) as exc:
        os.fstat(created[0])
    assert exc.value.errno == errno.EBADF
