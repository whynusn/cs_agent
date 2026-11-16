"""Three-way contract alignment: `schemas/v1` ↔ Python validation/models ↔ fixture.

The Rust native side pins the same schemas and fixture in
`native/csagent-proto/tests/contract_schemas.rs`; keep both in sync when the
protocol changes.
"""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from typing import Any

import pytest

from cs_agent.ingestion.service import EventValidationError, IngestionService
from cs_agent.overlay.hub import OverlayHub
from cs_agent.overlay.pushes import create_and_publish_push
from cs_agent.schemas import EventBatchResponse, SessionFocusResolveResponse
from cs_agent.storage.sqlite import SQLiteStore

SCHEMAS_DIR = Path(__file__).resolve().parents[1] / "schemas" / "v1"
FIXTURE_PATH = Path(__file__).resolve().parent / "fixtures" / "qianniu_events.jsonl"


def _schema(name: str) -> dict[str, Any]:
    return json.loads((SCHEMAS_DIR / name).read_text(encoding="utf-8"))


def _required(name: str) -> list[str]:
    return list(_schema(name)["required"])


def _fixture_events() -> list[dict[str, Any]]:
    return [
        json.loads(line)
        for line in FIXTURE_PATH.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def test_fixture_events_pass_validate_standard():
    assert len(_fixture_events()) >= 3
    for event in _fixture_events():
        assert IngestionService.validate_standard(event) == event


@pytest.mark.parametrize("field", _required("platform_event.schema.json"))
def test_missing_platform_event_required_field_is_rejected(field: str):
    event = _fixture_events()[0]
    event.pop(field)
    with pytest.raises(EventValidationError) as excinfo:
        IngestionService.validate_standard(event)
    assert excinfo.value.code == "SCHEMA_INVALID"


def test_schema_version_must_be_exactly_1_0():
    event = _fixture_events()[0]
    event["schema_version"] = "2.0"
    with pytest.raises(EventValidationError) as excinfo:
        IngestionService.validate_standard(event)
    assert excinfo.value.code == "SCHEMA_INVALID"


def test_message_type_enum_matches_schema():
    allowed = _schema("platform_event.schema.json")["properties"]["message_type"]["enum"]
    assert allowed == [
        "platform.message.created",
        "platform.customer.updated",
        "platform.order.updated",
        "platform.logistics.updated",
        "platform.attachment.created",
    ]


def test_event_batch_response_schema_matches_model():
    assert set(_required("event_batch_response.schema.json")) <= set(
        EventBatchResponse.model_fields
    )


def test_session_resolve_schema_matches_model():
    # `state` lives on candidates, not on the top-level resolve response.
    assert set(_required("session_resolve.schema.json")) <= set(
        SessionFocusResolveResponse.model_fields
    )


def test_overlay_push_payload_matches_schema(tmp_path: Path):
    schema_required = set(_required("overlay_push.schema.json"))

    async def scenario() -> dict[str, Any]:
        store = SQLiteStore(tmp_path / "contract.sqlite3")
        push = await create_and_publish_push(
            store,
            OverlayHub(),
            session_id="sess-contract",
            session_key="v1/qianniu/c2hvcA/YWdlbnQ/Y29udg",
            decision_id="decision-contract",
            payload={
                "decision": "present",
                "reply_draft": "您好，正在处理。",
                "recommended_action": "reply_with_review",
                "context_revision": 1,
            },
            revision=1,
        )
        return push["payload"]

    payload = asyncio.run(scenario())
    assert schema_required <= set(payload)
    assert payload["type"] == "decision"
