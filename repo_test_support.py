"""Shared pytest hooks and fixtures (state isolation, optional-resource skips).

Loaded by conftest.py at the repo root and by the per-suite conftests, so
the behaviour is the same whichever directory pytest is pointed at.
"""


# ---------------------------------------------------------------------------
# Import roots, test isolation and optional-resource skips
# ---------------------------------------------------------------------------
import sys
from pathlib import Path

import pytest

_REPO_ROOT = Path(__file__).resolve().parent
_VEYRA_ROOT = _REPO_ROOT / "veyra"

# The veyra suites import `soro.*` (lives in veyra/python/src) and
# `benchmarks.*` / `experiments.*` (live in veyra/). Put both roots on
# sys.path here, so pointing pytest at veyra/tests - or at one test file
# inside it - resolves exactly the same modules as the full root run.
for _import_root in (_VEYRA_ROOT, _VEYRA_ROOT / "python" / "src"):
    if str(_import_root) not in sys.path:
        sys.path.insert(0, str(_import_root))

MCPAGENTBENCH_PRESENT = (_REPO_ROOT / "third_party" / "MCPAgentBench" / "servers").is_dir()


# Tests that need the third_party/MCPAgentBench git submodule.
_NEEDS_MCPAGENTBENCH = (
    "test_mcpagent.py::test_official_checkout_is_present",
    "test_bench_mcp_real.py::",
    "test_bench_llm_agent.py::test_llm_agent_comparative_benchmark_all_seeds",
    "test_bench_llm_agent.py::test_llm_agent_harness_single_task",
)


def pytest_collection_modifyitems(config, items):
    if MCPAGENTBENCH_PRESENT:
        return
    skip = pytest.mark.skip(
        reason="third_party/MCPAgentBench submodule not checked out "
        "(git submodule update --init third_party/MCPAgentBench)"
    )
    for item in items:
        if any(key in item.nodeid for key in _NEEDS_MCPAGENTBENCH):
            item.add_marker(skip)


@pytest.fixture(autouse=True)
def _isolated_soro_boro_state(tmp_path, monkeypatch):
    """Give every test its own claim DB and WAL.

    The boundary defaults to ``runs/soro_boro_claims.db`` in the working
    directory with a 120 s dedupe window, so without this a second test run
    within two minutes sees the first run's claims and reports
    PREVENTED_DUPLICATE.
    """
    monkeypatch.setenv("SORO_BORO_CLAIMS_DB", str(tmp_path / "claims.db"))
    monkeypatch.setenv("SORO_BORO_WAL", str(tmp_path / "wal.jsonl"))
    yield
