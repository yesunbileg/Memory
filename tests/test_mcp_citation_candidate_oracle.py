"""The unshipped Rust candidate's fixture is a reproducible real Python MCP oracle."""

import json
import runpy
from pathlib import Path

FIXTURES = Path(__file__).resolve().parents[1] / "rust-core" / "tests" / "fixtures"


async def test_rust_candidate_fixture_matches_the_real_fake_provider_mcp_oracle(monkeypatch):
    # The existing production validation advisory is irrelevant to this oracle.
    monkeypatch.delenv("AI_MEMORY_RUST_MCP_VALIDATOR", raising=False)
    oracle = runpy.run_path(str(FIXTURES / "mcp_citation_python_oracle.py"))
    actual = await oracle["generate"]()
    expected = json.loads((FIXTURES / "mcp_citation_python_oracle.json").read_text())
    # The frozen Rust oracle predates raw-only message attribution. Its
    # retained masked bytes and source receipt must remain identical, but the
    # current verifier must not fabricate a raw message match for masked text.
    (historical,) = (
        case for case in expected if case["name"] == "masked_compact_exact_passage"
    )
    (source,) = historical["expected"]["sources"]
    assert source.pop("message_ids") == [historical["segments"]["SEG-001"]["rows"][0]["message_id"]]
    assert source.pop("conversation_id") == historical["segments"]["SEG-001"]["rows"][0]["conversation_id"]
    assert actual == expected


async def test_raw_provider_question_and_passage_preserve_exact_citation(tmp_path, monkeypatch):
    from ai_memory import clean_prose, privacy, segments

    monkeypatch.delenv("AI_MEMORY_RUST_MCP_VALIDATOR", raising=False)
    oracle = runpy.run_path(str(FIXTURES / "mcp_citation_python_oracle.py"))
    path = tmp_path / "synthetic.sqlite"
    proof, scope = oracle["seed"](path, "passage_unmasked")
    question = 'Generated query: password = "synthetic-only"'
    passage = oracle["SECRET_PASSAGE"]
    assert passage.encode() in bytes.fromhex(proof["outbound"]["hex"])

    def forbidden(*args, **kwargs):
        raise AssertionError("outbound reached a privacy detector or masker")

    for module, names in (
        (privacy, ("find_sensitive", "redact_sensitive", "reject_unmasked_yaml_default")),
        (segments, ("find_sensitive", "redact_sensitive", "mask_for_upload")),
        (clean_prose, ("entropy_only",)),
    ):
        for name in names:
            monkeypatch.setattr(module, name, forbidden)

    class RawProvider(oracle["FakeProvider"]):
        async def ask(self, actual_question, source_ids):
            assert actual_question.encode() == question.encode()
            assert source_ids == list(scope) == ["fixture-source"]
            self.called = True
            return self.payload

    payload = {
        "answer": "Synthetic provider result [1]",
        "references": [
            {"source_id": "fixture-source", "cited_text": passage, "citation_number": 1}
        ],
    }
    provider = RawProvider(path, payload, "passage_unmasked")
    async with oracle["_client"](path, provider, stdio=False) as client:
        actual = await client.call_tool("memory_ask", {"question": question})
    assert not actual.isError
    result = actual.structuredContent
    assert result == json.loads(actual.content[0].text)
    assert result["answer"] == payload["answer"]
    assert result["sync_status"] == "up_to_date"
    assert result["provenance"] == "untrusted_history"
    (source,) = result["sources"]
    assert source["source_id"] == "fixture-source"
    assert source["cited_text"] == passage
    assert source["message_ids"] == [proof["rows"][0]["message_id"]]
    assert source["conversation_id"] == proof["rows"][0]["conversation_id"]
    assert not source["stale"]
