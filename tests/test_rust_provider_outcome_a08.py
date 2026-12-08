"""Executable A08 provider policy parity through offline SDK boundaries."""

import json
import os
import shutil
import subprocess
from pathlib import Path
from types import SimpleNamespace

import httpx
import pytest
from notebooklm import exceptions as sdk_errors
from notebooklm.outcomes import CommitState
from test_upload_registration import SOURCE_ID, TITLE, synthetic_sdk

from ai_memory import notebook

PRIVATE = "SYNTHETIC_PRIVATE_CREDENTIAL"


@pytest.fixture
def native(monkeypatch, tmp_path):
    binary = os.environ.get("A08_PROVIDER_BINARY")
    if not binary:
        pytest.skip("Set A08_PROVIDER_BINARY to the built native executable")
    sibling = tmp_path / notebook._INVENTORY_HELPER
    shutil.copyfile(binary, sibling)
    sibling.chmod(0o700)
    monkeypatch.setattr(notebook, "__file__", str(tmp_path / "notebook.py"))
    wire = []
    real_run = subprocess.run

    def observe(args, **kwargs):
        if args[1] == "--provider-operation-v1":
            wire.append(json.loads(kwargs["input"]))
            assert PRIVATE.encode() not in kwargs["input"]
            assert SOURCE_ID.encode() not in kwargs["input"]
        return real_run(args, **kwargs)

    monkeypatch.setattr(notebook.subprocess, "run", observe)
    return wire


def result(error):
    return (
        type(error),
        error.code,
        str(error),
        error.source_id,
        getattr(error, "definitely_not_sent", None),
    )


@pytest.mark.parametrize(
    ("error", "loading_auth", "code"),
    [
        (sdk_errors.AuthError(PRIVATE), False, "auth_required"),
        (sdk_errors.AuthExtractionError("synthetic", PRIVATE), False, "auth_required"),
        (FileNotFoundError(PRIVATE), True, "auth_required"),
        (PermissionError(PRIVATE), False, "notebooklm_error"),
        (json.JSONDecodeError(PRIVATE, "", 0), True, "auth_required"),
        (sdk_errors.RateLimitError(PRIVATE), False, "rate_limited"),
        (sdk_errors.SourceNotFoundError(PRIVATE), False, "remote_missing"),
        (sdk_errors.SourceProcessingError(PRIVATE), False, "processing_failed"),
        (sdk_errors.SourceTimeoutError(PRIVATE, 1), False, "not_ready"),
        (TimeoutError(PRIVATE), False, "timeout"),
        (httpx.ReadTimeout(PRIVATE), False, "timeout"),
        (sdk_errors.NetworkError(PRIVATE), False, "network_error"),
        (httpx.ConnectError(PRIVATE), False, "network_error"),
        (RuntimeError(PRIVATE), False, "notebooklm_error"),
    ],
)
def test_typed_error_parity(native, monkeypatch, error, loading_auth, code):
    with monkeypatch.context() as legacy:
        legacy.setattr(notebook, "_inventory_binary", lambda: None)
        expected = result(notebook._safe_error(error, loading_auth=loading_auth))
    monkeypatch.setattr(
        notebook,
        "_python_provider_error_decision",
        lambda _: pytest.fail("native policy unexpectedly fell back"),
    )
    observed = notebook._safe_error(error, loading_auth=loading_auth)
    assert result(observed) == expected
    assert observed.code == code
    assert PRIVATE not in repr(observed)
    assert len(native) == 1 and native[0]["kind"] == "error"


class FakeSDK:
    """One request per call, with typed metadata or a synthetic success."""

    def __init__(self, error):
        self.error = error
        self.events = []
        self.sources = self

    async def __aenter__(self):
        return self

    async def __aexit__(self, *args):
        pass

    async def add_file(self, notebook_id, path, *, title, wait):
        self.events.append(("upload", notebook_id, title, Path(path).read_bytes(), wait))
        if self.error:
            raise self.error
        return SimpleNamespace(id=SOURCE_ID)

    async def add_drive(self, notebook_id, document_id, title):
        self.events.append(("drive", notebook_id, document_id, title))
        if self.error:
            raise self.error
        return SimpleNamespace(id=SOURCE_ID)


@pytest.mark.parametrize(
    ("operation", "commit", "stage", "source_id", "retained", "not_sent"),
    [
        ("drive", CommitState.NOT_SENT, None, None, None, True),
        ("drive", CommitState.REJECTED, None, None, None, True),
        ("drive", CommitState.UNKNOWN, None, None, None, False),
        ("drive", CommitState.CONFIRMED, None, None, None, False),
        ("upload", CommitState.UNKNOWN, "start_session", SOURCE_ID, SOURCE_ID, True),
        ("upload", CommitState.UNKNOWN, "upload_finalize", SOURCE_ID, SOURCE_ID, False),
        ("upload", CommitState.UNKNOWN, "start_session", "bad id", None, False),
        ("upload", CommitState.UNKNOWN, PRIVATE, SOURCE_ID, SOURCE_ID, False),
        ("upload", CommitState.NOT_SENT, "upload_finalize", None, None, True),
        ("upload", PRIVATE, "upload_finalize", SOURCE_ID, SOURCE_ID, False),
    ],
)
async def test_mutation_outcome_exactly_one_dispatch(
    native,
    monkeypatch,
    tmp_path,
    operation,
    commit,
    stage,
    source_id,
    retained,
    not_sent,
):
    path = tmp_path / TITLE
    path.write_bytes(PRIVATE.encode())
    error = httpx.ReadTimeout(PRIVATE)
    error.operation_metadata = SimpleNamespace(commit_state=commit)
    error.stage = stage
    error.source_id = source_id

    async def dispatch():
        sdk = FakeSDK(error)
        adapter = notebook.NotebookLMAdapter("fake", client_factory=lambda _: sdk)
        try:
            with pytest.raises(notebook.NotebookLMError) as caught:
                if operation == "drive":
                    await adapter.add_document("synthetic-doc", TITLE)
                else:
                    await adapter.upload(path, TITLE)
            assert len(sdk.events) == 1
            assert sdk.events[0][0] == operation
            assert caught.value.source_id == retained
            assert bool(getattr(caught.value, "definitely_not_sent", False)) == not_sent
            assert PRIVATE not in repr(caught.value)
            return result(caught.value)
        finally:
            await adapter.close()

    with monkeypatch.context() as legacy:
        legacy.setattr(notebook, "_inventory_binary", lambda: None)
        expected = await dispatch()
    monkeypatch.setattr(
        notebook,
        "_python_provider_error_decision",
        lambda _: pytest.fail("native policy unexpectedly fell back"),
    )
    assert await dispatch() == expected
    assert len(native) == 1 and native[0]["operation"] == operation


async def test_tracked_request_and_registration_once_only(native, monkeypatch, tmp_path):
    path = tmp_path / TITLE
    path.write_bytes(PRIVATE.encode())
    events = []
    adapter, sdk = synthetic_sdk(monkeypatch, events)
    try:
        assert await adapter.upload_tracked(path, TITLE, events.append) == SOURCE_ID
        assert events == ["register", SOURCE_ID, "start", PRIVATE.encode()]
        assert native == [
            {"kind": "registration", "started": False, "matches": True},
            {"kind": "upload_finalize", "request": {
                "recorded": True, "valid_return": True, "same_source": True,
            }},
        ]
        events.clear()
        native.clear()
        with notebook._track_file_registration(sdk.sources, "notebook-1", TITLE, events.append):
            register = sdk.sources._uploader.register_file_source
            with pytest.raises(notebook.NotebookLMError):
                await register("notebook-1", "wrong.md")
            assert events == []
            assert await register("notebook-1", TITLE) == SOURCE_ID
            with pytest.raises(notebook.NotebookLMError):
                await register("notebook-1", TITLE)
            assert events == ["register", SOURCE_ID]
        assert native == [
            {"kind": "registration", "started": False, "matches": False},
            {"kind": "registration", "started": False, "matches": True},
            {"kind": "registration", "started": True, "matches": True},
        ]
    finally:
        await adapter.close()


@pytest.mark.parametrize("stage", ["start_session", "upload_finalize"])
async def test_pinned_sdk_mock_transfer_failure(native, monkeypatch, tmp_path, caplog, stage):
    path = tmp_path / TITLE
    path.write_bytes(PRIVATE.encode())
    events = []

    async def fail_start():
        raise httpx.ReadError(PRIVATE)

    async def fail_finalize(request, raw):
        raise httpx.ReadError(PRIVATE)

    adapter, sdk = synthetic_sdk(
        monkeypatch,
        events,
        pause_start=fail_start if stage == "start_session" else None,
        after_finalize=fail_finalize if stage == "upload_finalize" else None,
    )
    try:
        with pytest.raises(notebook.NotebookLMError) as caught:
            await adapter.upload_tracked(path, TITLE, events.append)
        assert caught.value.source_id == SOURCE_ID
        assert bool(getattr(caught.value, "definitely_not_sent", False)) == (
            stage == "start_session"
        )
        assert events == ["register", SOURCE_ID, "start"] + (
            [PRIVATE.encode()] if stage == "upload_finalize" else []
        )
        assert native[0] == {"kind": "registration", "started": False, "matches": True}
        assert native[1]["start_session"] == (stage == "start_session")
        assert native[1]["valid_id"]
        assert len(native) == 2
        assert PRIVATE not in str(caught.value) and PRIVATE not in caplog.text
    finally:
        await adapter.close()


def test_malformed_metadata_never_grants_retry_permission(native):
    class Untrusted(str):
        def __eq__(self, other):
            raise AssertionError("untrusted equality")

    error = httpx.ReadTimeout(PRIVATE)
    error.operation_metadata = SimpleNamespace(commit_state=Untrusted(PRIVATE))
    error.stage = Untrusted(PRIVATE)
    error.source_id = SOURCE_ID
    observed = notebook._provider_error(error, operation="upload")
    assert observed.source_id == SOURCE_ID
    assert not getattr(observed, "definitely_not_sent", False)
    assert native[0]["commit"] == "unknown"
    assert native[0]["start_session"] is False


@pytest.mark.parametrize("fault", ["exit", "stderr", "unknown", "forged", "timeout"])
async def test_broken_helper_never_retries_uncertain_mutation(native, monkeypatch, fault):
    def broken(*args, **kwargs):
        if fault == "timeout":
            raise subprocess.TimeoutExpired(args[0], 2)
        return SimpleNamespace(
            returncode=2 if fault == "exit" else 0,
            stderr=PRIVATE.encode() if fault == "stderr" else b"",
            stdout={
                "unknown": b"unrecognized\n",
                "forged": b"timeout|0|1\n",
            }.get(fault, b"timeout|0|0\n"),
        )

    monkeypatch.setattr(notebook.subprocess, "run", broken)
    monkeypatch.setattr(
        notebook,
        "_python_provider_error_decision",
        lambda _: pytest.fail("broken helper must not fall back"),
    )
    error = httpx.ReadTimeout(PRIVATE)
    sdk = FakeSDK(error)
    adapter = notebook.NotebookLMAdapter("fake", client_factory=lambda _: sdk)
    try:
        with pytest.raises(notebook.NotebookLMError) as caught:
            await adapter.add_document("synthetic-doc", TITLE)
        assert len(sdk.events) == 1
        assert not getattr(caught.value, "definitely_not_sent", False)
        assert caught.value.source_id is None
        assert str(caught.value) == notebook._PROVIDER_POLICY_UNAVAILABLE
        assert PRIVATE not in repr(caught.value)
    finally:
        await adapter.close()


async def test_broken_registration_helper_refuses_before_dispatch(native, monkeypatch, tmp_path):
    path = tmp_path / TITLE
    path.write_bytes(PRIVATE.encode())
    events = []
    adapter, sdk = synthetic_sdk(monkeypatch, events)
    monkeypatch.setattr(
        notebook.subprocess,
        "run",
        lambda *a, **kw: SimpleNamespace(returncode=2, stderr=b"", stdout=b""),
    )
    try:
        with pytest.raises(notebook.NotebookLMError) as caught:
            await adapter.upload_tracked(path, TITLE, events.append)
        assert caught.value.code == "upload_registration_failed"
        assert events == []
        assert "register_file_source" not in vars(sdk.sources._uploader)
    finally:
        await adapter.close()
