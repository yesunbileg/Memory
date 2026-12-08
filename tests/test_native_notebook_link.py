"""The default existing setup reaches Rust only for the reviewed local parser."""

import json

import pytest

from ai_memory import notebook


def test_setup_link_uses_bundled_parser_before_portable_urlsplit(monkeypatch):
    monkeypatch.setattr(notebook, "bundled_helper", lambda name: "/installed/" + name)

    def run(args, **options):
        assert args == ["/installed/memory-rust-notebooklm"]
        assert json.loads(options["request"]) == {
            "kind": "parse_notebook_id",
            "value": "https://notebooklm.google.com/notebook/nb_001/?pli=1#top",
        }
        return b'{"notebook_id":"nb_001"}\n'

    def no_fallback(_url):
        pytest.fail("supported canonical link fell back to Python URL parsing")

    monkeypatch.setattr(notebook, "_run_local_rust", run)
    monkeypatch.setattr(notebook, "urlsplit", no_fallback)
    assert notebook._notebook_id("https://notebooklm.google.com/notebook/nb_001/?pli=1#top") == "nb_001"


@pytest.mark.parametrize(
    ("link", "expected"),
    [
        ("https://notebooklm.google.com/notebook/nb_002/?q=у", "nb_002"),
        ("nb_003", "nb_003"),
    ],
)
def test_unreviewed_url_and_plain_identifier_keep_portable_parser(monkeypatch, link, expected):
    def never(_name):
        pytest.fail("unreviewed input went to native helper")

    monkeypatch.setattr(notebook, "bundled_helper", never)
    assert notebook._notebook_id(link) == expected


def test_native_refusal_keeps_existing_invalid_notebook_error(monkeypatch):
    monkeypatch.setattr(notebook, "bundled_helper", lambda _name: "/installed/memory-rust-notebooklm")
    def reject(*_a, **_kw):
        raise notebook._BridgeError("invalid_notebook")

    monkeypatch.setattr(notebook, "_run_local_rust", reject)
    with pytest.raises(notebook.NotebookLMError) as err:
        notebook._notebook_id("https://notebooklm.google.com/notebook/bad/id")
    assert err.value.code == "invalid_notebook"


def test_installed_rust_parser_handles_link_without_portable_fallback(monkeypatch):
    if notebook.bundled_helper("memory-rust-notebooklm") is None:
        pytest.skip("requires installed native NotebookLM parser")

    def no_fallback(_url):
        pytest.fail("installed Rust parser fell back to Python")

    monkeypatch.setattr(notebook, "urlsplit", no_fallback)
    assert notebook._notebook_id("HTTPS://NotebookLM.Google.COM/notebook/nb_004/?pli=1#top") == "nb_004"



@pytest.mark.parametrize("failure", ["rust_timeout", "rust_process_failed", b'{"notebook_id":7}'])
def test_dispatched_failure_does_not_retry_in_python(monkeypatch, failure):
    monkeypatch.setattr(notebook, "bundled_helper", lambda name: "/installed/" + name)

    def result(*_args, **_kwargs):
        if isinstance(failure, str):
            raise notebook._BridgeError(failure)
        return failure

    def no_fallback(_url):
        pytest.fail("dispatched Rust failure retried in Python")

    monkeypatch.setattr(notebook, "_run_local_rust", result)
    monkeypatch.setattr(notebook, "urlsplit", no_fallback)
    with pytest.raises(notebook.NotebookLMError) as error:
        notebook._notebook_id("https://notebooklm.google.com/notebook/nb_001")
    assert error.value.code == "notebook_parser_unavailable"
