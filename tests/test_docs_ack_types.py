import pytest

from ai_memory.web_docs_protocol import confirmed_revision


@pytest.mark.parametrize(
    ("server", "start", "end"),
    [(False, 1, 1), (0.0, 1, 1), (0, True, 1), (0, 1, 1.0)],
)
def test_revision_ack_requires_json_integers(server, start, end):
    ack = {
        "metadata": {"needsTransformOnClient": False, "serverRevision": server},
        "revisionRanges": [[start, end]],
    }
    assert confirmed_revision(ack, 0) is None


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("value", "expected"),
    [
        ("save_timeout", "save_timeout"),
        ("save_http_failure", "save_http_failure"),
        ("secret: unsanitized response", None),
        ({"credential": "never log"}, None),
    ],
)
async def test_docs_write_reports_only_allowlisted_uncertain_reason(value, expected, caplog):
    import json

    from ai_memory.web_docs_transport import DocsWebError, WebDocsTransport

    class SyntheticTransport(WebDocsTransport):
        async def _run_script(self, file):
            return "AI_MEMORY_DOCS_RESULT=" + json.dumps(
                {"status": "uncertain", "diagnostic": value}
            ), 0

    with pytest.raises(DocsWebError) as caught:
        await SyntheticTransport().write(
            "secret-doc-id",
            "secret-transaction",
            "secret-before",
            "secret-after",
            ["secret-body"],
            recovering=False,
        )
    assert caught.value.code == "docs_web_uncertain"
    assert not caught.value.definitely_not_sent
    assert caught.value.diagnostic == expected
    assert (
        ("Google Docs write diagnostic: " + expected in caplog.text)
        if expected
        else not caplog.text
    )
    assert "secret" not in caplog.text
