import json

from test_rust_terminal_preview import rust_terminal  # noqa: F401

from ai_memory import rust_catalog
from ai_memory import rust_terminal_session as terminal


def _packet(metrics, status="running", width=54):
    return {
        "version": 1,
        "width": width,
        "status": status,
        "auth_required": False,
        "steps": [
            {
                "state": "running",
                "label_cells": 25,
                "detail_cells": 48,
                "phase_detail": True,
                "metrics": metrics,
            }
        ],
    }


def test_native_sync_frame_does_not_infer_bytes_or_conflate_wait(
    rust_terminal,  # noqa: F811
    monkeypatch,
):
    monkeypatch.setattr(terminal, "bundled_helper", lambda name: rust_terminal)
    zero = {
        "phase": "upload",
        "tasks_processed": 0,
        "tasks_total": 5,
        "tasks_completed": 0,
        "upload_bytes_acknowledged": 0,
        "upload_seconds": 0.0,
    }
    plan = terminal.render_sync_frame(_packet(zero))
    assert plan["step_count"] == [0, 1]
    assert plan["steps"][0]["gap"] is None
    assert plan["steps"][0]["metrics"] == [
        "Багц · 0/5 боловсруулсан · 0%",
        "Дууссан · 0/5",
        "Хурд · эхний баталгаажуулалт хүлээж байна",
    ]
    ack = {
        **zero,
        "phase": "readiness",
        "tasks_processed": 2,
        "tasks_completed": 1,
        "upload_bytes_acknowledged": 8192,
        "upload_seconds": 2.0,
    }
    plan = terminal.render_sync_frame(_packet(ack, width=78))
    assert plan["steps"][0]["gap"] == 3
    assert plan["steps"][0]["phase"] == "Эх индексжихийг хүлээж байна"
    assert plan["steps"][0]["metrics"] == [
        "Багц · 2/5 боловсруулсан · 40%",
        "Дууссан · 1/5",
        "Markdown · 8.0 KiB · дундаж 4.0 KiB/с",
    ]
    retry = terminal.render_sync_frame(
        _packet({**ack, "phase": "reconcile", "upload_seconds": 0.0})
    )
    assert retry["steps"][0]["phase"] == "Одоо байгаа эхийг тулгаж байна"
    assert retry["steps"][0]["metrics"][-1] == "Markdown · 8.0 KiB"
    stopped = terminal.render_sync_frame(_packet(ack, "stopping"))
    assert stopped["steps"][0]["hide_detail"] is True
    assert not stopped["steps"][0]["metrics"] and stopped["stop_disabled"]


def test_monitor_bridge_denies_control_bytes_and_unexpected_shapes(monkeypatch):
    monkeypatch.setattr(terminal, "bundled_helper", lambda _: "/mock/memory-rust-terminal")
    packet = _packet({"phase": "upload"})
    response = {
        "version": 1,
        "steps": [
            {
                "state": "running",
                "hide_detail": False,
                "gap": None,
                "phase": "phase",
                "metrics": ["\x1b[invalid"],
            }
        ],
        "banner": "status",
        "done_style": False,
        "show_elapsed": True,
        "step_count": [0, 1],
        "stop": True,
        "stop_disabled": False,
        "login": False,
        "close": "Нуух",
    }

    def fake(command, **kwargs):
        assert command[-1] == "--sync-frame-v1"
        assert json.loads(kwargs["request"]) == packet
        return json.dumps(response).encode()

    monkeypatch.setattr(rust_catalog, "_run_local_rust", fake)
    assert terminal.render_sync_frame(packet) is None
    response["steps"][0]["metrics"] = ["safe rate"]
    response["steps"][0]["gap"] = 1024
    assert terminal.render_sync_frame(packet) is None
    response["steps"][0]["gap"] = None
    assert terminal.render_sync_frame(packet) == response


async def test_slow_old_native_frame_cannot_replace_current_retry_state(tmp_path, monkeypatch):
    import threading

    import pytest

    pytest.importorskip("textual")
    from mem import Job, JobDialog, Mem, Step
    from mem_backend import Backend

    original = threading.Event()
    entered = threading.Event()

    def slow(request):
        phase = request["steps"][0]["metrics"].get("phase")
        if phase == "upload":
            entered.set()
            assert original.wait(4)
            return {"steps": [{"metrics": ["STALE_FRAME"]}]}
        return None

    monkeypatch.setattr(terminal, "render_sync_frame", slow)
    app = Mem(Backend(tmp_path / "unused.sqlite"))
    job = Job(
        "Fixture sync",
        kind="sync",
        steps=[
            Step(
                "Fixture step",
                "running",
                "Шинэ хувилбарыг илгээж байна",
                {
                    "phase": "upload",
                    "upload_bytes_acknowledged": 8192,
                    "upload_seconds": 2,
                },
            )
        ],
    )
    async with app.run_test(size=(54, 32)) as pilot:
        dialog = JobDialog(lambda: job)
        app.dialog(dialog)
        try:
            for _ in range(30):
                if entered.is_set():
                    break
                await pilot.pause(0.03)
            assert entered.is_set()
            job.steps[0].detail = "Эх индексжихийг хүлээж байна"
            job.steps[0].progress = {"phase": "readiness"}
            original.set()
            for _ in range(35):
                if dialog._native_frame_disabled:
                    break
                await pilot.pause(0.04)
            assert dialog._native_frame_disabled
            rendered = dialog.query_one("#jbody").render().plain
            assert "индексжихийг" in rendered and "STALE_FRAME" not in rendered
            assert "8.0 KiB" not in rendered
        finally:
            original.set()
