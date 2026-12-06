import os
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory import entrypoint


@pytest.mark.parametrize("module", ["ai_memory.entrypoint", "ai_memory.cli"])
@pytest.mark.parametrize(
    "scope", ["AI_MEMORY_MCP_ISOLATED_ENDPOINT", "AI_MEMORY_MCP_ISOLATED_ARCHIVE_ID"]
)
def test_isolated_configuration_never_starts_compatibility_mcp(tmp_path, module, scope):
    source = Path(entrypoint.__file__).resolve().parent.parent
    unused = tmp_path / "must-not-open.sqlite"
    request = tmp_path / "private-request"
    request.write_bytes(b'{"synthetic":"never-consumed"}\n')
    env = {**os.environ, "PYTHONPATH": str(source), scope: "", "AI_MEMORY_DB": str(unused)}
    with request.open("rb") as packet:
        result = subprocess.run(
            [
                sys.executable,
                "-c",
                f"from {module} import main; raise SystemExit(main())",
                "mcp",
            ],
            cwd=tmp_path,
            env=env,
            stdin=packet,
            capture_output=True,
            timeout=5,
        )
        assert packet.tell() == 0
    assert result.returncode == 2 and not result.stdout
    assert b"reviewed isolated MCP requires the installed native command" in result.stderr
    assert not unused.exists()
