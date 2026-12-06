"""Exercise the standard provider screen's Rust ordering, filters and selection."""

import math

import pytest
from test_rust_terminal_preview import rust_terminal  # noqa: F401
from test_store import conversation

from ai_memory import rust_terminal_session as terminal
from ai_memory.store import Store
from mem_backend import Backend


@pytest.mark.parametrize("width", [54, 140])
async def test_native_provider_screen_transitions_use_the_legacy_contract(
    tmp_path,
    rust_terminal,  # noqa: F811
    monkeypatch,
    width,
):
    pytest.importorskip("textual")
    from mem import Chat, Mem

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

        def show_chat(self, *args, **kwargs):
            pass

    path = tmp_path / "provider.sqlite"
    with Store(path) as store:
        store.ingest(conversation())
    app = OfflineMem(Backend(path))
    test_rows = [
        Chat("a", "Codex", "First display", 42.0, 1, nb="done"),
        Chat("b", "Codex", "Second display", 42.0, 1, nb="pending"),
        Chat("c", "Codex", "Most recent", math.nextafter(42.0, math.inf), 1, nb="partial"),
        Chat("d", "Codex", "Oldest", 1.0, 1, nb="running", parts=(1, 1)),
    ]
    monkeypatch.setattr(terminal, "bundled_helper", lambda name: rust_terminal)

    async with app.run_test(size=(width, 42)) as pilot:
        for _ in range(30):
            if not app.archive_loading:
                break
            await pilot.pause(0.02)
        assert not app.archive_loading
        app.chats = test_rows
        app.chat_index = {chat.id: chat for chat in test_rows}

        # Compare exact native row order, waiting count and selection before
        # disabling legacy; then exercise the actual filter actions/widgets.
        app.sel["Codex"] = "a"
        app.cite_id = "b"
        for f, ids, chosen in (
            ("all", ["c", "a", "b", "d"], "b"),
            ("wait", ["c", "b"], "b"),
            ("done", ["a", "d"], "a"),
        ):
            app.pfilter = f
            before = app._legacy_provider_view("Codex", test_rows)
            assert app._provider_view("Codex", test_rows) == before
            assert [chat.id for chat in before[0]] == ids and before[1:] == (2, chosen)

        def no_legacy(*args):
            raise AssertionError("The bounded provider screen did not use the native reducer")

        monkeypatch.setattr(app, "_legacy_provider_view", no_legacy)
        app.open_provider("Codex")
        assert app.route == "prov" and app.sel["Codex"] == "a"
        app.set_filter("wait")
        assert app.sel["Codex"] == "c"
        app.set_filter("all")
        assert app.sel["Codex"] == "c"
        app.set_filter("done")
        assert app.sel["Codex"] == "a"
        assert "4 чат" in app.q("#plist-head").render().plain


def test_provider_view_denies_malformed_order_and_excludes_private_metadata(monkeypatch):
    import json

    from ai_memory import rust_catalog

    monkeypatch.setattr(terminal, "bundled_helper", lambda name: "/native/memory-rust-terminal")
    rows = [(10.0, False), (1.0, True)]
    response = {"version": 1, "total": 2, "waiting": 1, "rows": [1, 0], "selected": 1}

    def fake(argv, **kwargs):
        assert argv == ["/native/memory-rust-terminal", "--provider-view-v1"]
        packet = json.loads(kwargs["request"])
        assert packet.keys() == {"version", "rows", "filter", "citation", "previous"}
        assert all(type(ts) is int and type(done) is bool for ts, done in packet["rows"])
        return json.dumps(response).encode()

    monkeypatch.setattr(rust_catalog, "_run_local_rust", fake)
    assert terminal.provider_view(rows, "all", None, None) is None
    response["rows"] = [0, 0]
    assert terminal.provider_view(rows, "all", None, None) is None
    response["rows"] = [0, 1]
    assert terminal.provider_view(rows, "all", None, None) is None
    response["selected"] = 0
    assert terminal.provider_view(rows, "all", None, None) == ([0, 1], 1, 0)
    assert terminal.provider_view(rows * 300, "all", None, None) is None
    assert terminal.provider_view([(math.inf, True)], "all", None, None) is None
