"""Isolate the application runtime from local development data during tests."""

from __future__ import annotations

import os
import tempfile
from pathlib import Path

# cs_agent.main composes its runtime at import time.  Pytest imports this
# conftest before test modules, so the environment must be prepared here.
_TEST_ROOT = Path(tempfile.mkdtemp(prefix="cs-agent-tests-"))
os.environ["CS_AGENT_DB_PATH"] = str(_TEST_ROOT / "cs-agent.sqlite3")
os.environ["CS_AGENT_LOG_DIR"] = str(_TEST_ROOT / "logs")
os.environ["CS_AGENT_BROWSER_PROFILE_DIR"] = str(_TEST_ROOT / "browser-profiles")

import pytest  # noqa: E402


@pytest.fixture(autouse=True)
def _assert_global_runtime_store_is_isolated():
    """Guard against tests ever writing to the repo's local development DB."""

    from cs_agent.main import runtime

    db_file = str(runtime.store.connection.execute("PRAGMA database_list").fetchone()["file"])
    store_path = Path(db_file).resolve()
    assert store_path.is_relative_to(_TEST_ROOT.resolve()), (
        f"Global runtime.store points outside pytest temp dir: {store_path}"
    )
