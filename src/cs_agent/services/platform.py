"""Normalized platform-event ingestion."""

import logging

from cs_agent.core.logging import log_event
from cs_agent.schemas import PlatformEvent, PlatformEventResponse
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)


class PlatformEventService:
    """Persist normalized platform events and update conversation state."""

    def __init__(self, store: SQLiteStore) -> None:
        self.store = store

    def ingest(self, event: PlatformEvent) -> PlatformEventResponse:
        """Accept an idempotent event and update its conversation snapshot."""

        inserted = self.store.save_event(event)
        if not inserted:
            state = self.store.get_conversation(event.conversation_id) or {}
            log_event(
                LOGGER,
                logging.INFO,
                "platform.event.duplicate",
                event_id=event.event_id,
                platform=event.platform,
                conversation_id=event.conversation_id,
                collector_id=event.collector_id,
            )
            return PlatformEventResponse(
                accepted=True,
                duplicate=True,
                conversation_id=event.conversation_id,
                context_revision=int(state.get("context_revision", 0)),
                association_status=state.get("association_status", "missing"),
            )
        revision, association_status = self.store.update_conversation(event)
        log_event(
            LOGGER,
            logging.INFO,
            "platform.event.accepted",
            event_id=event.event_id,
            platform=event.platform,
            conversation_id=event.conversation_id,
            collector_id=event.collector_id,
            context_revision=revision,
            association_status=association_status,
            attachment_count=len(event.attachments),
        )
        return PlatformEventResponse(
            accepted=True,
            duplicate=False,
            conversation_id=event.conversation_id,
            context_revision=revision,
            association_status=association_status,
        )
