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
    assert actual == expected
