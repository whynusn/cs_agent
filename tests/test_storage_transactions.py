"""Transactional SQLite writes and off-loop batch ingestion."""

from __future__ import annotations

import asyncio
import threading
from datetime import UTC, datetime
from types import SimpleNamespace
from uuid import uuid4

import pytest
from starlette.requests import Request

from cs_agent.api.routers.ingestion import ingest_platform_event_batch
from cs_agent.ingestion.service import IngestionService
from cs_agent.schemas import EventBatchRequest
from cs_agent.storage.sqlite import SQLiteStore


def _event(conversation_id: str) -> dict:
    source_message_id = f"mid-{uuid4().hex}"
    return {
        "schema_version": "1.0",
        "event_id": f"evt_{uuid4().hex}",
        "message_type": "platform.message.created",
        "producer": "test-collector",
        "producer_instance": "vm-01",
        "occurred_at": datetime.now(UTC).isoformat(),
        "sent_at": datetime.now(UTC).isoformat(),
        "sequence": 1,
        "idempotency_key": f"qianniu|shop-tx|agent-tx|{source_message_id}",
        "payload": {
            "platform": "qianniu",
            "shop_id": "shop-tx",
            "account_id": "agent-tx",
            "conversation_id": conversation_id,
            "actor": {"type": "customer", "id": "buyer-tx"},
            "message": {
                "source_message_id": source_message_id,
                "type": "text",
                "text": "事务测试",
                "attachments": [],
            },
        },
    }


def _request() -> Request:
    request = Request({"type": "http", "method": "POST", "path": "/v1/platform/events/batch", "headers": []})
    request.scope["app"] = SimpleNamespace(state=SimpleNamespace(decision_scheduler=None))
    return request


def test_store_transaction_rolls_back_all_nested_writes(tmp_path):
    store = SQLiteStore(tmp_path / "tx.sqlite3")
    with pytest.raises(RuntimeError, match="boom"), store.transaction():
        store.set_setting("outer-key", "outer")
        with store.transaction():
            store.set_setting("inner-key", "inner")
        raise RuntimeError("boom")
    assert store.get_setting("outer-key") is None
    assert store.get_setting("inner-key") is None


def test_store_transaction_inner_rollback_preserves_outer_writes(tmp_path):
    store = SQLiteStore(tmp_path / "nested.sqlite3")
    with store.transaction():
        store.set_setting("outer-key", "outer")
        with pytest.raises(ValueError, match="inner"), store.transaction():
            store.set_setting("inner-key", "inner")
            raise ValueError("inner")
        assert store.get_setting("inner-key") is None
    assert store.get_setting("outer-key") == "outer"


def test_batch_ingestion_runs_off_the_event_loop_thread(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "offload.sqlite3")
    worker_threads: list[int] = []
    original = IngestionService.ingest_standard

    def spy(self, event, **kwargs):
        worker_threads.append(threading.get_ident())
        return original(self, event, **kwargs)

    monkeypatch.setattr(IngestionService, "ingest_standard", spy)
    batch = EventBatchRequest.model_validate({"events": [_event(f"conv-{uuid4().hex}")]})
    loop_thread = threading.get_ident()
    response = asyncio.run(ingest_platform_event_batch(batch, _request(), store))
    assert response.accepted == [batch.events[0]["event_id"]]
    assert worker_threads and worker_threads[0] != loop_thread


def test_batch_ingestion_rolls_back_unexpected_abort(tmp_path, monkeypatch):
    class BatchAbort(BaseException):
        pass

    store = SQLiteStore(tmp_path / "abort.sqlite3")
    first = _event(f"conv-{uuid4().hex}")
    second = _event(f"conv-{uuid4().hex}")
    calls = 0
    original = IngestionService.ingest_standard

    def spy(self, event, **kwargs):
        nonlocal calls
        calls += 1
        if calls == 2:
            raise BatchAbort()
        return original(self, event, **kwargs)

    monkeypatch.setattr(IngestionService, "ingest_standard", spy)
    batch = EventBatchRequest.model_validate({"events": [first, second]})
    with pytest.raises(BatchAbort):
        asyncio.run(ingest_platform_event_batch(batch, _request(), store))
    assert store.get_event_row(first["event_id"]) is None
    assert store.get_event_row(second["event_id"]) is None
