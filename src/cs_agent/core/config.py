"""Application settings."""

import os
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True, slots=True)
class Settings:
    """Runtime configuration for the local API."""

    database_path: Path
    log_directory: Path
    browser_profile_root: Path
    app_name: str = "cs-agent"


def load_settings() -> Settings:
    """Load settings from environment variables with safe local defaults."""

    database_path = Path(os.getenv("CS_AGENT_DB_PATH", "data/cs_agent.sqlite3"))
    database_path.parent.mkdir(parents=True, exist_ok=True)
    log_directory = Path(os.getenv("CS_AGENT_LOG_DIR", "data/logs"))
    log_directory.mkdir(parents=True, exist_ok=True)
    browser_profile_root = Path(os.getenv("CS_AGENT_BROWSER_PROFILE_DIR", "data/browser_profiles"))
    browser_profile_root.mkdir(parents=True, exist_ok=True)
    return Settings(
        database_path=database_path,
        log_directory=log_directory,
        browser_profile_root=browser_profile_root,
    )
