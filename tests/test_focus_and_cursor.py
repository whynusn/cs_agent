"""Focus-priority scheduling and gap-free T5 reconnect cursor reconciliation."""

from __future__ import annotations

import asyncio
from datetime import UTC, datetime
from uuid import uuid4

from fastapi.testclient import TestClient

from cs_agent.decision.scheduler import DecisionScheduler
from cs_agent.main import app, runtime
from cs_agent.overlay.focus import resolve_focus_key
from cs_agent.schemas import DecisionResponse
from cs_agent.storage.sqlite import SQLiteStore


class _OrderRecordingDecisionService:
    def __init__(self, *, block_conversation: str) -> None:
        self.block_conversation = block_conversation
        self.started: list[str] = []
        self.release = asyncio.Event()
        self.entered = asyncio.Event()

    async def decide(self, request, *, on_stage=None, on_token=None, on_partial=None):
        self.started.append(request.conversation_id)
        if request.conversation_id == self.block_conversation:
            self.entered.set()
            await self.release.wait()
        return DecisionResponse(
            decision="ask",
            reply_draft="草稿",
            recommended_action="核对",
            action_steps=[],
            reply_cautions=[],
            evidence_ids=[],
            missing_facts=[],
            risk_flags=[],
            operator_signals=[],
            knowledge_snapshot="test",
            context_revision=1,
        )


def _session(store: SQLiteStore, name: str) -> str:
    session_id = f"sess-{name}-{uuid4().hex}"
    store.create_session(
        session_id=session_id,
        session_key=f"v1/qianniu/{session_id}",
        platform="qianniu",
        shop_id="shop-focus",
        account_id="agent-focus",
        conversation_id=session_id,
        state="active",
        payload={},
    )
    store.add_session_message(
        session_id=session_id,
        event_id=f"evt-{uuid4().hex}",
        source_message_id=None,
        occurred_at=datetime.now(UTC).isoformat(),
        actor_type="customer",
        actor_id="buyer-focus",
        message_type="text",
        text=f"问题-{name}",
        attachments=[],
        payload={},
    )
    return session_id


def test_focused_session_preempts_background_decisions(tmp_path):
    async def scenario() -> None:
        store = SQLiteStore(tmp_path / "focus.sqlite3")
        first, focused, background = (
            _session(store, "first"),
            _session(store, "focused"),
            _session(store, "background"),
        )
        service = _OrderRecordingDecisionService(block_conversation=first)
        scheduler = DecisionScheduler(
            store,
            decision_service=service,
            quiet_window_ms=300,
            max_wait_ms=4000,
            max_concurrent_sessions=1,
        )
        await scheduler.set_focused_session(str(store.get_session(focused)["session_key"]))
        task_a = await scheduler.submit(first)
        await asyncio.wait_for(service.entered.wait(), timeout=2)
        task_c = await scheduler.submit(background)
        task_b = await scheduler.submit(focused)
        service.release.set()
        await asyncio.gather(task_a, task_b, task_c)
        assert service.started == [first, focused, background]

    asyncio.run(scenario())


def test_focus_history_upload_updates_scheduler_focus():
    focus_key = f"v1/qianniu/focus-{uuid4().hex}"
    client = TestClient(app)
    response = client.post(
        "/v1/agent/focus-history",
        json={
            "batch_id": "fh-test",
            "entries": [
                {
                    "occurred_at": datetime.now(UTC).isoformat(),
                    "session_key": focus_key,
                    "state": "active",
                    "detail": "客户会话焦点",
                }
            ],
        },
    )
    assert response.status_code == 200
    assert response.json()["accepted"] == 1
    assert runtime.decision_scheduler._focused_session_key == focus_key
    runtime.decision_scheduler._focused_session_key = None


def test_resolve_focus_key_handles_native_states_and_clear():
    assert resolve_focus_key([
        {"state": "focus_gained", "session_key": "v1/a"},
        {"state": "session_switch", "session_key": "v1/b"},
    ]) == ("v1/b", True)
    assert resolve_focus_key([
        {"state": "session_switch", "session_key": "v1/b"},
        {"state": "focus_cleared", "session_key": None},
    ]) == (None, True)
    assert resolve_focus_key([
        {"state": "focus_cleared", "session_key": None},
        {"state": "focus_refresh", "session_key": "v1/c"},
    ]) == ("v1/c", True)
    assert resolve_focus_key([{"state": "heartbeat", "session_key": "v1/x"}]) == (None, False)


def test_focus_history_upload_accepts_native_states():
    focus_key = f"v1/qianniu/native-{uuid4().hex}"
    client = TestClient(app)
    response = client.post(
        "/v1/agent/focus-history",
        json={
            "batch_id": "fh-native",
            "entries": [
                {
                    "occurred_at": datetime.now(UTC).isoformat(),
                    "session_key": focus_key,
                    "state": "session_switch",
                    "detail": "source=native-log trigger=file-event",
                }
            ],
        },
    )
    assert response.status_code == 200
    assert response.json()["focus_session_key"] == focus_key
    assert runtime.decision_scheduler._focused_session_key == focus_key
    assert runtime.overlay_hub.focused_session_key == focus_key

    cleared = client.post(
        "/v1/agent/focus-history",
        json={
            "batch_id": "fh-clear",
            "entries": [
                {
                    "occurred_at": datetime.now(UTC).isoformat(),
                    "session_key": None,
                    "state": "focus_cleared",
                    "detail": "暂无采集记录",
                }
            ],
        },
    )
    assert cleared.status_code == 200
    assert cleared.json()["focus_session_key"] is None
    assert runtime.decision_scheduler._focused_session_key is None
    assert runtime.overlay_hub.focused_session_key is None


def test_ws_focus_message_updates_scheduler_and_broadcasts_to_clients():
    client = TestClient(app)
    focus_key = f"v1/qianniu/ws-focus-{uuid4().hex}"
    max_cursor = int(
        runtime.store.connection.execute("SELECT COALESCE(MAX(rowid), 0) FROM overlay_pushes").fetchone()[0]
    )
    with (
        client.websocket_connect(f"/v1/overlay/ws?last_cursor={max_cursor}") as sender,
        client.websocket_connect(f"/v1/overlay/ws?last_cursor={max_cursor}") as observer,
    ):
        sender.send_json({"type": "focus", "session_key": focus_key, "state": "session_switch"})
        sender_frames = [sender.receive_json() for _ in range(2)]
        acks = [frame for frame in sender_frames if frame["type"] == "focus_ack"]
        focus_frames = [frame for frame in sender_frames if frame["type"] == "focus"]
        assert acks == [{
            "type": "focus_ack",
            "session_key": focus_key,
            "state": "session_switch",
        }]
        assert focus_frames and focus_frames[0]["session_key"] == focus_key
        assert focus_frames[0]["source"] == "ws"
        assert runtime.decision_scheduler._focused_session_key == focus_key
        frame = observer.receive_json()
        assert frame["type"] == "focus"
        assert frame["session_key"] == focus_key
        assert frame["source"] == "ws"
        observer.send_json({"type": "ping"})
        pong = observer.receive_json()
        assert pong["type"] == "pong"
        assert pong["focus_session_key"] == focus_key

        sender.send_json({"type": "focus", "state": "focus_cleared"})
        cleared_frames = [sender.receive_json() for _ in range(2)]
        assert all(frame["session_key"] is None for frame in cleared_frames)
        assert observer.receive_json()["session_key"] is None
        assert runtime.decision_scheduler._focused_session_key is None
    assert runtime.overlay_hub.focused_session_key is None


def test_ws_replay_uses_global_cursor_and_cache_state_covers_all_sessions():
    client = TestClient(app)
    store = runtime.store
    session_id = f"cursor-{uuid4().hex}"
    session_key = f"v1/qianniu/{session_id}"
    store.create_session(
        session_id=session_id,
        session_key=session_key,
        platform="qianniu",
        shop_id="shop-cursor",
        account_id="agent-cursor",
        conversation_id=session_id,
        state="active",
        payload={},
    )
    pushes = [
        store.save_overlay_push(
            session_id=session_id,
            session_key=session_key,
            decision_id=None,
            payload={"type": "decision", "decision": {"reply_draft": f"草稿-{index}"}},
            expires_at=None,
        )
        for index in range(6)
    ]
    with client.websocket_connect(f"/v1/overlay/ws?last_cursor={pushes[3]['cursor']}") as websocket:
        replayed = [websocket.receive_json() for _ in range(2)]
        assert [item["push_id"] for item in replayed] == [pushes[4]["push_id"], pushes[5]["push_id"]]
        assert all(isinstance(item["cursor"], int) for item in replayed)

    session_keys = [session_key]
    for index in range(55):
        extra_id = f"cursor-multi-{uuid4().hex}"
        extra_key = f"v1/qianniu/{extra_id}"
        store.create_session(
            session_id=extra_id,
            session_key=extra_key,
            platform="qianniu",
            shop_id="shop-cursor",
            account_id="agent-cursor",
            conversation_id=extra_id,
            state="active",
            payload={},
        )
        store.save_overlay_push(
            session_id=extra_id,
            session_key=extra_key,
            decision_id=None,
            payload={"type": "decision", "decision": {"reply_draft": f"多会话-{index}"}},
            expires_at=None,
        )
        session_keys.append(extra_key)

    max_cursor = int(
        store.connection.execute("SELECT COALESCE(MAX(rowid), 0) FROM overlay_pushes").fetchone()[0]
    )
    with client.websocket_connect(f"/v1/overlay/ws?last_cursor={max_cursor}") as websocket:
        websocket.send_json(
            {"type": "cache_state", "sessions": [{"session_key": key} for key in session_keys]}
        )
        synced = []
        while True:
            frame = websocket.receive_json()
            if frame.get("type") == "sync_complete":
                break
            synced.append(frame)
        assert frame["requested_sessions"] == 56
        assert frame["sent_pushes"] == 60  # 5 newest for the first session + 55 single-push sessions
        assert frame["max_cursor"] == max_cursor
        assert len(synced) == 60


def test_ws_replay_and_cache_state_catch_up_beyond_single_batch():
    client = TestClient(app)
    store = runtime.store
    session_id = f"cursor-bulk-{uuid4().hex}"
    session_key = f"v1/qianniu/{session_id}"
    store.create_session(
        session_id=session_id,
        session_key=session_key,
        platform="qianniu",
        shop_id="shop-cursor",
        account_id="agent-cursor",
        conversation_id=session_id,
        state="active",
        payload={},
    )
    pushes = [
        store.save_overlay_push(
            session_id=session_id,
            session_key=session_key,
            decision_id=None,
            payload={"type": "decision", "decision": {"reply_draft": f"批量-{index}"}},
            expires_at=None,
        )
        for index in range(230)
    ]
    max_cursor = store.max_push_cursor()

    # Cursor replays are paged rather than capped at the first 200 rows.
    with client.websocket_connect(f"/v1/overlay/ws?last_cursor={pushes[0]['cursor']}") as websocket:
        frames = [websocket.receive_json() for _ in range(229)]
        assert [item["push_id"] for item in frames] == [
            item["push_id"] for item in pushes[1:]
        ]

    # Explicit `sync` catches up the remaining tail too.
    with client.websocket_connect(f"/v1/overlay/ws?last_cursor={max_cursor}") as websocket:
        websocket.send_json({"type": "sync", "last_cursor": pushes[0]["cursor"]})
        frames = []
        while True:
            frame = websocket.receive_json()
            if frame.get("type") == "sync_complete":
                break
            frames.append(frame)
        assert len(frames) == 229
        assert frame["max_cursor"] == max_cursor

    # cache_state with last_sequence returns every missing push for that session.
    with client.websocket_connect(f"/v1/overlay/ws?last_cursor={max_cursor}") as websocket:
        websocket.send_json(
            {
                "type": "cache_state",
                "sessions": [{"session_key": session_key, "last_sequence": 225}],
            }
        )
        frames = []
        while True:
            frame = websocket.receive_json()
            if frame.get("type") == "sync_complete":
                break
            frames.append(frame)
        assert len(frames) == 5
        assert [item["push_id"] for item in frames] == [
            item["push_id"] for item in pushes[225:]
        ]
