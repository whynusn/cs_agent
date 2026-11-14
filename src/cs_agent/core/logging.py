"""Structured, redacted application logging."""

from __future__ import annotations

import json
import logging
import re
from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from datetime import UTC, datetime
from logging.handlers import RotatingFileHandler
from pathlib import Path
from typing import Any

_context: ContextVar[dict[str, Any] | None] = ContextVar("cs_agent_log_context", default=None)
_SENSITIVE_KEYS = {"authorization", "password", "token", "cookie", "secret", "api_key", "access_token"}
_PHONE_PATTERN = re.compile(r"(?<!\d)1\d{10}(?!\d)")


def _redact(value: Any, key: str | None = None) -> Any:
    """Remove credentials and common personal identifiers from log fields."""

    if key and key.lower() in _SENSITIVE_KEYS:
        return "[REDACTED]"
    if isinstance(value, dict):
        return {str(item_key): _redact(item_value, str(item_key)) for item_key, item_value in value.items()}
    if isinstance(value, list):
        return [_redact(item) for item in value]
    if isinstance(value, str):
        return _PHONE_PATTERN.sub("[PHONE]", value)
    return value


class JsonFormatter(logging.Formatter):
    """Format each log record as one redacted JSON object."""

    def format(self, record: logging.LogRecord) -> str:
        """Serialize stable operational fields and exception metadata."""

        fields = {
            "timestamp": datetime.now(UTC).isoformat(),
            "level": record.levelname,
            "logger": record.name,
            "message": record.getMessage(),
            **(_context.get() or {}),
        }
        for key, value in record.__dict__.items():
            if key.startswith("_") or key in logging.LogRecord(None, 0, "", 0, "", (), None).__dict__:
                continue
            if key not in fields and key not in {"message", "asctime"}:
                fields[key] = value
        if record.exc_info:
            fields["exception"] = self.formatException(record.exc_info)
        return json.dumps(_redact(fields), ensure_ascii=False, default=str)


def configure_logging(log_directory: Path) -> None:
    """Configure stdout and rotating JSONL file logging once per process."""

    root = logging.getLogger()
    if getattr(root, "_cs_agent_configured", False):
        return
    root.setLevel(logging.INFO)
    formatter = JsonFormatter()
    stream_handler = logging.StreamHandler()
    stream_handler.setFormatter(formatter)
    file_handler = RotatingFileHandler(
        log_directory / "cs-agent.jsonl",
        maxBytes=10 * 1024 * 1024,
        backupCount=5,
        encoding="utf-8",
    )
    file_handler.setFormatter(formatter)
    root.handlers.clear()
    root.addHandler(stream_handler)
    root.addHandler(file_handler)
    root._cs_agent_configured = True  # type: ignore[attr-defined]


@contextmanager
def log_context(**values: Any) -> Iterator[None]:
    """Attach request/session identifiers to all logs in the current context."""

    current = _context.get() or {}
    token = _context.set({**current, **values})
    try:
        yield
    finally:
        _context.reset(token)


def log_event(logger: logging.Logger, level: int, message: str, **fields: Any) -> None:
    """Write a structured event without accepting raw customer payloads by default."""

    logger.log(level, message, extra=fields)
