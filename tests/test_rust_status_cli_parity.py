"""Differential CLI status checks using only authored, disposable archives."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory.archive_files import backup_archive
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store

ROOT = Path(__file__).resolve().parents[1]
SCOPE_UNPORTED = (
    b'{"error": {"code": "native_status_scope_unported", '
    b'"message": "This archive configuration is not yet supported by native status."}}\n'
)


@pytest.fixture
def native():
    binary = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_NATIVE_TEST_BIN to the compiled CLI")
    return Path(binary)


def oracle(path):
    # Bypass the installed frontend so this stays a real Python oracle after
    # native dispatch is enabled.
    return subprocess.run(
        [
            sys.executable,
            "-c",
            "from ai_memory.cli import main; raise SystemExit(main())",
            "--db",
            str(path),
            "status",
        ],
        env={**os.environ, "PYTHONPATH": str(ROOT / "src")},
        cwd=path.parent,
        capture_output=True,
        timeout=15,
        check=False,
    )


def candidate(native, path, mode="--snapshot"):
    return subprocess.run(
        [str(native), mode, str(path), "status"],
        env={"PATH": os.defpath},
        cwd=path.parent,
        capture_output=True,
        timeout=15,
        check=False,
    )


def result(process):
    return process.returncode, process.stdout, process.stderr


def authored(store, state):
    packet = {
        "platform": "chatgpt",
        "account": "SYNTHETIC_PRIVATE_ACCOUNT",
        "external_id": "dot:" + "a" * 64 + "~" + "b" * 32,
        "messages": [
            {
                "native_id": "fixture",
                "sequence": 1,
                "role": "user",
                "text": "SYNTHETIC_PRIVATE_TEXT 🐎",
            },
        ],
    }
    if state in {"dot", "mixed"}:
        store.ingest(packet)
    if state in {"local", "mixed", "retry"}:
        store.ingest({**packet, "external_id": "ordinary"})
    if state == "retry":
        SegmentBuilder(store).build()
        segment, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        sha = store.save_outbound(segment, revision, "# Synthetic retry snapshot\n")
        store.connection.execute(
            """INSERT INTO sync_jobs(segment_id,revision,title,stage,error,attempts,next_attempt)
            VALUES(?,?,?,'blocked','SYNTHETIC_PRIVATE_ERROR',2,1e-7)""",
            (segment, revision, f"{segment}-r{revision}-{sha[:16]}.md"),
        )
        store.connection.execute("INSERT INTO checkpoints VALUES('capture-conflict:test','{}')")
        store.connection.commit()
    if state == "import-diagnostics":
        store.set_setting(
            "import_failures",
            [
                {"source_id": "a123456789abcdef", "failed_files": 2, "categories": ["parse", "timeout"]},
                {"source_id": "b123456789abcdef", "scope": "source", "categories": ["source_permission"]},
            ],
        )
    if state == "diagnostics":
        store.set_setting(
            "sync_preflight_errors",
            [
                "SYNTHETIC_PRIVATE_SCALAR",
                {"reason": "timeout", "path": "SYNTHETIC_PRIVATE_PATH"},
                {"reason": "SYNTHETIC_PRIVATE_ERROR"},
                {},
            ],
        )


@pytest.mark.parametrize("state", ["empty", "dot", "local", "mixed", "retry", "diagnostics", "import-diagnostics"])
@pytest.mark.parametrize("notebook_bound", [False, True])
def test_detached_status_matches_ordinary_python_bytes(native, tmp_path, state, notebook_bound):
    snapshot = tmp_path / "snapshot.sqlite"
    reference = tmp_path / "reference.sqlite"
    with Store(tmp_path / "owner.sqlite") as owner:
        authored(owner, state)
        if notebook_bound:
            owner.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
            owner.set_setting("storage_path", str(tmp_path / "SYNTHETIC_PRIVATE_TOKEN_FILE"))
            owner.set_setting("notebook_identity", {"account": "SYNTHETIC_PRIVATE_ACCOUNT"})
        backup_archive(owner, snapshot)
    shutil.copyfile(snapshot, reference)
    before = snapshot.read_bytes(), snapshot.stat().st_mode
    python = oracle(reference)
    assert python.returncode == 0, python.stdout + python.stderr
    actual = candidate(native, snapshot)
    assert result(actual) == result(python)
    assert json.loads(actual.stdout)["notebook_configured"] is notebook_bound
    assert b"SYNTHETIC_PRIVATE" not in actual.stdout
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == before
    assert not list(tmp_path.glob("snapshot.sqlite-*"))


def test_import_diagnostics_keep_more_than_128_current_sources(native, tmp_path):
    snapshot = tmp_path / "snapshot.sqlite"
    reference = tmp_path / "reference.sqlite"
    with Store(tmp_path / "owner.sqlite") as owner:
        owner.set_setting(
            "import_failures",
            [{"source_id": f"{index:016x}", "failed_files": 1,
              "categories": ["source_changed"]} for index in range(129)],
        )
        backup_archive(owner, snapshot)
    shutil.copyfile(snapshot, reference)
    actual = candidate(native, snapshot)
    assert actual.returncode == 0
    assert result(actual) == result(oracle(reference))


def test_missing_status_preserves_stdout_stderr_and_exit(native, tmp_path):
    absent = tmp_path / "absent.sqlite"
    python = oracle(absent)
    assert python.returncode == 1
    assert result(candidate(native, absent)) == result(python)
    assert result(candidate(native, absent, "--db")) == result(python)
    assert not absent.exists()


@pytest.mark.parametrize(
    ("setting", "value", "scope_unported"),
    [
        ("docs_web_session", "background", True),
        ("docs_web_session", 7, True),
        ("notebook_id", {"SYNTHETIC_PRIVATE_VALUE": True}, False),
        ("notebook_id", "invalid notebook!", False),
        ("docs_web_session", "SYNTHETIC_PRIVATE_VALUE", False),
        ("import_failures", "SYNTHETIC_PRIVATE_VALUE", False),
        ("import_failures", [{"source_id": "a123456789abcdef", "failed_files": 1,
                              "categories": ["parse"], "path": "SYNTHETIC_PRIVATE_PATH"}], False),
        ("import_failures", [{"source_id": "a123456789abcdef", "failed_files": 1,
                              "categories": ["SYNTHETIC_PRIVATE_VALUE"]}], False),
    ],
)
def test_detached_status_refuses_unproved_fields_without_exposing_content(
    native, tmp_path, setting, value, scope_unported
):
    snapshot = tmp_path / "snapshot.sqlite"
    with Store(tmp_path / "owner.sqlite") as owner:
        owner.set_setting(setting, value)
        backup_archive(owner, snapshot)
    before = snapshot.read_bytes()
    actual = candidate(native, snapshot)
    assert actual.returncode == 1
    if scope_unported:
        assert actual.stdout == SCOPE_UNPORTED
    else:
        assert json.loads(actual.stdout)["error"]["code"] == "native_status_unavailable"
    assert actual.stderr == b""
    assert b"SYNTHETIC_PRIVATE" not in actual.stdout
    assert snapshot.read_bytes() == before


@pytest.mark.skipif(
    sys.platform != "linux" or os.geteuid() == 0, reason="Protected WAL needs a private Linux owner"
)
@pytest.mark.parametrize("scope", ["local", "bound", "malformed", "mapped", "current", "docs"])
def test_protected_wal_status_uses_committed_snapshot_only(native, tmp_path, scope):
    protected = tmp_path / "protected"
    protected.mkdir(mode=0o700)
    archive = protected / "owner.sqlite"
    reference = tmp_path / "reference.sqlite"
    with Store(archive) as owner:
        owner.connection.execute("PRAGMA wal_autocheckpoint=0")
        if scope == "current":
            current_markdown(owner, scope)
        elif scope == "docs":
            unmapped_docs(owner, "partial")
        else:
            authored(owner, "mixed")
        if scope == "bound":
            owner.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
        elif scope == "malformed":
            owner.set_setting("notebook_id", {"SYNTHETIC_PRIVATE_VALUE": True})
        elif scope == "mapped":
            SegmentBuilder(owner).build()
            owner.connection.execute(
                "INSERT INTO source_map SELECT id,'SYNTHETIC_PRIVATE_SOURCE',revision FROM segments"
            )
            owner.connection.commit()
        backup_archive(owner, reference)
        python = oracle(reference)
        assert python.returncode == 0
        owner.connection.execute("BEGIN IMMEDIATE")
        if scope == "local":
            owner.connection.execute("DELETE FROM messages")
        elif scope == "bound":
            owner.connection.execute("DELETE FROM settings WHERE key='notebook_id'")
        elif scope == "current":
            owner.connection.execute("DELETE FROM source_receipts")
        elif scope == "docs":
            owner.connection.execute("DELETE FROM google_docs_parts")
        owner.connection.execute(
            "INSERT INTO checkpoints VALUES('capture-conflict:uncommitted','{}')"
        )
        paths = [archive, Path(f"{archive}-wal"), Path(f"{archive}-shm")]
        before = [path.read_bytes() for path in paths[:2]]
        for path in paths:
            path.chmod(0o400)
        protected.chmod(0o500)
        try:
            actual = candidate(native, archive, "--db")
            if scope in {"current", "docs"}:
                ordinary = installed_status(native, tmp_path, archive)
                assert result(ordinary) == result(python)
            if scope in {"local", "bound", "current", "docs", "mapped"}:
                assert result(actual) == result(python)
            elif scope == "malformed":
                assert actual.returncode == 1
                assert json.loads(actual.stdout)["error"]["code"] == "native_status_unavailable"
                assert actual.stderr == b""
            assert b"SYNTHETIC_PRIVATE" not in actual.stdout
            assert [path.read_bytes() for path in paths[:2]] == before
            assert all(path.stat().st_mode & 0o777 == 0o400 for path in paths)
            detached = candidate(native, archive)
            assert detached.returncode == 1
            assert json.loads(detached.stdout)["error"]["code"] == "native_status_unavailable"
        finally:
            protected.chmod(0o700)
            for path in paths:
                path.chmod(0o600)
            owner.connection.rollback()


def test_status_capability_does_not_open_archive(native, tmp_path):
    probe = subprocess.run(
        [str(native), "--supports-status"],
        cwd=tmp_path,
        env={"PATH": os.defpath},
        capture_output=True,
        timeout=15,
        check=False,
    )
    assert result(probe) == (0, b"memory-rust-status-v1\n", b"")
    assert not list(tmp_path.iterdir())


def installed_status(native, tmp_path, archive):
    from test_rust_native_default import run
    from test_rust_runtime_bundle import BINARIES, bundle

    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    binaries = tmp_path / "bin"
    binaries.mkdir()
    # This test only runs the CLI; use valid ELF bytes for the other members.
    for name in (*BINARIES, "memory-rust-cli"):
        shutil.copyfile(native, binaries / name)
        (binaries / name).chmod(0o500)
    artifact = tmp_path / "runtime.tar"
    assert bundle(binaries, artifact, "--format-version", "2").returncode == 0
    install = run(
        "rust-runtime-install",
        "--bundle",
        artifact,
        "--sha256",
        hashlib.sha256(artifact.read_bytes()).hexdigest(),
        "--commit",
        "a" * 40,
        home=home,
    )
    assert install.returncode == 0, install.stdout + install.stderr
    return run("--db", archive, "status", home=home)


def current_markdown(store, scope):
    authored(store, "mixed")
    store.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
    builder = SegmentBuilder(store)
    builder.build()
    segment, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
    source = "SYNTHETIC_PRIVATE_SOURCE"
    store.save_outbound(segment, revision, builder.render_outbound(segment))
    store.attest_source(source, segment, revision)
    store.connection.execute(
        "UPDATE source_receipts SET verified_at=1e-7 WHERE source_id=?", (source,)
    )
    store.connection.execute("INSERT INTO source_map VALUES(?,?,?)", (segment, source, revision))
    if scope == "pending":
        store.ingest(
            {
                "platform": "chatgpt",
                "account": "SYNTHETIC_PRIVATE_UNASSIGNED",
                "external_id": "never-published",
                "messages": [
                    {"native_id": "pending", "sequence": 1, "role": "user", "text": "pending"}
                ],
            }
        )
    elif scope == "duplicate":
        second = "SEG-999"
        second_source = "SYNTHETIC_PRIVATE_SECOND_SOURCE"
        store.connection.execute(
            """INSERT INTO segments
            SELECT ?, 'sealed', revision, created_at, content_hash, word_count
            FROM segments WHERE id=?""",
            (second, segment),
        )
        store.connection.execute(
            "INSERT INTO segment_messages SELECT ?,message_id,position FROM segment_messages",
            (second,),
        )
        store.save_outbound(second, revision, builder.render_outbound(segment))
        store.attest_source(second_source, second, revision)
        store.connection.execute(
            "UPDATE source_receipts SET verified_at=1e+16 WHERE source_id=?", (second_source,)
        )
        store.connection.execute(
            "INSERT INTO source_map VALUES(?,?,?)", (second, second_source, revision)
        )
    elif scope == "missing_job":
        store.connection.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,?,?,'missing')",
            (segment, revision, "unused"),
        )
    elif scope == "stale":
        store.connection.execute("UPDATE segments SET revision=revision+1 WHERE id=?", (segment,))
    elif scope == "unready":
        store.connection.execute(
            "UPDATE source_receipts SET remote_state='missing' WHERE source_id=?", (source,)
        )
    elif scope == "unauthenticated":
        store.connection.execute("DELETE FROM source_receipts WHERE source_id=?", (source,))
    store.connection.commit()


@pytest.mark.parametrize(
    "scope",
    ["current", "pending", "duplicate", "stale", "unready", "unauthenticated", "missing_job"],
)
def test_retained_markdown_status(native, tmp_path, scope):
    snapshot = tmp_path / "snapshot.sqlite"
    reference = tmp_path / "reference.sqlite"
    with Store(tmp_path / "owner.sqlite") as owner:
        current_markdown(owner, scope)
        backup_archive(owner, snapshot)
    shutil.copyfile(snapshot, reference)
    before = snapshot.read_bytes(), snapshot.stat().st_mode
    actual = candidate(native, snapshot)
    if scope in {"current", "pending", "duplicate"}:
        expected = oracle(reference)
        assert expected.returncode == 0, expected.stdout + expected.stderr
        assert result(actual) == result(expected)
        payload = json.loads(actual.stdout)
        assert payload["last_verified_remote"]["eligible_sources"] == (
            2 if scope == "duplicate" else 1
        )
        assert payload["ready_conversations"] == 1
        assert payload["sync_status"] == ("pending" if scope == "pending" else "up_to_date")
    else:
        expected = oracle(reference)
        assert expected.returncode == 0, expected.stdout + expected.stderr
        assert result(actual) == result(expected)
        payload = json.loads(actual.stdout)
        assert payload["ready_conversations"] == (1 if scope == "stale" else 0)
        assert payload["last_verified_remote"]["eligible_sources"] == (1 if scope == "stale" else 0)
    assert b"SYNTHETIC_PRIVATE" not in actual.stdout
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == before
    assert not list(tmp_path.glob("snapshot.sqlite-*"))


def unmapped_docs(store, phase):
    from ai_memory.web_docs_publication import enable_web_docs

    store.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
    enable_web_docs(store, "background")
    if phase == "setup":
        return
    authored(store, "mixed")
    SegmentBuilder(store).build()
    segment, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
    store.connection.executemany(
        """INSERT INTO google_docs_parts
             (segment_id,part,document_id,source_id,creating,linking,written_hash,indexed_hash)
           VALUES(?,?,?,?,?,?,?,?)""",
        [
            (segment, 0, "SYNTHETIC_PRIVATE_DOC_1", None, 0, 0, "a", "a"),
            (segment, 1, "SYNTHETIC_PRIVATE_DOC_2", None, 0, 1, "b", None),
            (segment, 2, None, None, 1, 0, None, None),
            (segment, 3, "SYNTHETIC_PRIVATE_DOC_3", None, 0, 0, None, None),
        ],
    )
    store.connection.execute(
        "INSERT INTO google_docs_publications VALUES(?,?,1,4)", (segment, revision)
    )
    store.connection.execute(
        """INSERT INTO sync_jobs(segment_id,revision,title,stage,failure_phase)
           VALUES(?,?,?,'superseded','google_docs_cutover')""",
        (segment, revision, "unused"),
    )
    if phase == "retired":
        store.connection.execute("UPDATE segments SET state='retired' WHERE id=?", (segment,))
    elif phase == "mapped":
        store.connection.execute(
            "INSERT INTO source_map VALUES(?,?,?)", (segment, "SYNTHETIC_PRIVATE_SOURCE", revision)
        )
    store.connection.commit()


@pytest.mark.parametrize("phase", ["setup", "partial", "retired", "mapped"])
def test_google_docs_status_matches_ordinary_cli_without_mapped_sources(native, tmp_path, phase):
    snapshot = tmp_path / "snapshot.sqlite"
    reference = tmp_path / "reference.sqlite"
    with Store(tmp_path / "owner.sqlite") as owner:
        unmapped_docs(owner, phase)
        backup_archive(owner, snapshot)
    shutil.copyfile(snapshot, reference)
    before = snapshot.read_bytes(), snapshot.stat().st_mode
    actual = candidate(native, snapshot)
    if phase == "mapped":
        assert result(actual) == (1, SCOPE_UNPORTED, b"")
    else:
        expected = oracle(reference)
        assert expected.returncode == 0, expected.stdout + expected.stderr
        assert result(actual) == result(expected)
        payload = json.loads(actual.stdout)
        assert payload["last_verified_remote"] == {"managed_sources": [], "eligible_sources": 0}
        assert (
            list(payload["google_docs"].values())
            == {
                "setup": [0, 0, 0, 0, 0],
                "partial": [3, 2, 1, 1, 1],
                "retired": [0, 0, 0, 1, 1],
            }[phase]
        )
    assert b"SYNTHETIC_PRIVATE" not in actual.stdout
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == before
    assert not list(tmp_path.glob("snapshot.sqlite-*"))
