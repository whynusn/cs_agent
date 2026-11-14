import importlib.util
from pathlib import Path

from cs_agent.services.ingestion import IngestionService
from cs_agent.storage.sqlite import SQLiteStore

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "tests" / "fixtures" / "qianniu_events.jsonl"


def _simulator():
    spec = importlib.util.spec_from_file_location("event_simulator", ROOT / "tools" / "event_simulator.py")
    module = importlib.util.module_from_spec(spec)
    assert spec.loader
    spec.loader.exec_module(module)
    return module


def test_fixture_contains_valid_standard_events():
    module = _simulator()
    events = module.load_events(FIXTURE)
    assert len(events) >= 6
    for event in events:
        assert IngestionService.validate_standard(event) == event
    assert len({event["event_id"] for event in events}) == len(events)
    assert len({event["idempotency_key"] for event in events}) == len(events)


def test_simulator_batches_and_summary_format():
    module = _simulator()
    events = module.load_events(FIXTURE)
    batches = module.to_batches(events, 4)
    assert [len(batch) for batch in batches] == [4, 2]
    summary = module.summarize_batch(
        {"batch_id": "b1", "accepted": ["a"], "duplicates": [], "rejected": [{"event_id": "b", "code": "SCHEMA_INVALID"}]}
    )
    assert "accepted=1" in summary
    assert "SCHEMA_INVALID" in summary


def test_fixture_events_ingest_into_distinct_sessions(tmp_path):
    module = _simulator()
    store = SQLiteStore(tmp_path / "fixture.sqlite3")
    service = IngestionService(store)
    results = [service.ingest_standard(event) for event in module.load_events(FIXTURE)]
    assert all(result.accepted for result in results)
    session_ids = {result.session_id for result in results if result.session_id}
    assert len(session_ids) == 3
    assert store.list_dead_letters() == []
