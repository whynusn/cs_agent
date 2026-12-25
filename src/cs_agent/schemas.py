"""Public API schemas and internal value objects."""

from datetime import datetime
from typing import Any, Literal

from pydantic import BaseModel, ConfigDict, Field, model_validator

KnowledgeKind = Literal[
    "fact",
    "policy",
    "rule",
    "procedure",
    "state_machine",
    "template",
    "style_guide",
    "prohibition",
    "parameter",
    "example_case",
    "glossary",
    "unknown",
]


class SourceRef(BaseModel):
    """Location and provenance of an imported knowledge fragment."""

    file_name: str
    location: str
    source_text: str


class KnowledgeUnit(BaseModel):
    """A reviewable, versioned unit of domain knowledge."""

    model_config = ConfigDict(extra="forbid")

    knowledge_id: str
    tenant_id: str = "default"
    domain: str = "customer_service"
    shop_ids: list[str] = Field(default_factory=list)
    product_ids: list[str] = Field(default_factory=list)
    kind: KnowledgeKind
    title: str
    trigger: str = ""
    content: str
    notes: str = ""
    conditions: list[str] = Field(default_factory=list)
    constraints: list[str] = Field(default_factory=list)
    variables: list[str] = Field(default_factory=list)
    risk_flags: list[str] = Field(default_factory=list)
    status: Literal["draft", "published", "archived"] = "draft"
    source: SourceRef | None = None
    source_key: str | None = None
    version: int = 1
    created_at: datetime
    # Runtime application semantics (all backward-compatible with stored JSON).
    # always_on: injected unconditionally on every turn (global rules/style/bans).
    # contextual: selected by intent/scenario retrieval (local rules/templates).
    # reference_only: authoring/operating meta-notes, never injected at runtime.
    application_mode: Literal["always_on", "contextual", "reference_only"] = "contextual"
    # How a template may be used: verbatim (copy exact text), slot_fill (only fill
    # approved placeholders), paraphrase (may adapt wording, keep facts), none.
    template_mode: Literal["verbatim", "slot_fill", "paraphrase", "none"] = "none"
    # Canonical business intent id used by the SOP state machine (e.g. damage_minor).
    intent: str = ""
    # Authority layer: platform_guardrail > shop_policy > shop_scenario/style > builtin_fallback.
    layer: str = "shop_rule"
    priority: int = 50
    # Structured parameters (ladder, amount_bands, step, forbidden_phrases, slot_map...).
    params: dict[str, Any] = Field(default_factory=dict)


class KnowledgeImportResponse(BaseModel):
    """Summary returned after importing a source file."""

    source_file: str
    imported_count: int
    kind_counts: dict[str, int]
    clarification_count: int
    knowledge_ids: list[str]
    skipped_count: int = 0
    updated_count: int = 0
    published_count: int = 0
    proposal_ids: list[str] = Field(default_factory=list)


class KnowledgeApproveBatchRequest(BaseModel):
    """Batch-publish reviewed draft knowledge units."""

    knowledge_ids: list[str] = Field(default_factory=list)
    source_file: str | None = None
    include_all_matching_drafts: bool = False


class KnowledgeApproveBatchResponse(BaseModel):
    """Result of batch draft approval."""

    approved_count: int
    approved_ids: list[str] = Field(default_factory=list)
    skipped_ids: list[str] = Field(default_factory=list)


class KnowledgeListResponse(BaseModel):
    """Paginated knowledge listing."""

    items: list[KnowledgeUnit]
    total: int


class KnowledgeChangeRequest(BaseModel):
    """Natural-language request to inspect or change knowledge."""

    tenant_id: str = "default"
    instruction: str = Field(min_length=1)
    confirm: bool = False


class KnowledgeChangeResponse(BaseModel):
    """Structured result of a knowledge-management conversation turn."""

    operation: Literal["query", "create", "update", "archive", "clarify", "publish"]
    status: Literal["preview", "applied", "needs_clarification", "not_found"]
    message: str
    change_set_id: str | None = None
    knowledge_ids: list[str] = Field(default_factory=list)
    questions: list[str] = Field(default_factory=list)
    diff: dict[str, Any] = Field(default_factory=dict)


class Attachment(BaseModel):
    """An attachment linked to a platform message."""

    attachment_id: str
    content_type: str
    uri: str
    file_name: str | None = None


class AttachmentUploadResponse(BaseModel):
    """Metadata returned after a console image upload."""

    attachment_id: str
    content_type: str
    file_name: str
    size: int


class PlatformEvent(BaseModel):
    """Normalized platform event accepted by the core runtime."""

    event_id: str
    platform: str
    shop_id: str
    conversation_id: str
    event_type: Literal[
        "message",
        "customer_update",
        "order_update",
        "logistics_update",
        "attachment",
    ]
    occurred_at: datetime
    collector_id: str | None = None
    operator_account: str | None = None
    buyer_id: str | None = None
    order_ids: list[str] = Field(default_factory=list)
    order_item_ids: list[str] = Field(default_factory=list)
    product_ids: list[str] = Field(default_factory=list)
    message_text: str | None = None
    attachments: list[Attachment] = Field(default_factory=list)
    payload: dict[str, Any] = Field(default_factory=dict)


class PlatformEventResponse(BaseModel):
    """Result of normalizing and storing a platform event."""

    accepted: bool
    duplicate: bool
    conversation_id: str
    context_revision: int
    association_status: Literal["confirmed", "ambiguous", "missing"]
    event_id: str | None = None
    session_id: str | None = None
    session_key: str | None = None
    session_state: str | None = None


class EventBatchRequest(BaseModel):
    """A collector batch using the v1 standard event protocol."""

    batch_id: str | None = None
    events: list[dict[str, Any]] = Field(min_length=1, max_length=500)


class EventBatchResponse(BaseModel):
    """Per-event acknowledgement; partial success is explicit."""

    batch_id: str
    accepted: list[str] = Field(default_factory=list)
    duplicates: list[str] = Field(default_factory=list)
    rejected: list[dict[str, Any]] = Field(default_factory=list)
    retry_after_ms: int | None = None
    server_time: datetime


class SessionResolveRequest(BaseModel):
    """Canonical session identity supplied by a collector or companion."""

    platform: str
    shop_id: str
    account_id: str | None = None
    conversation_id: str | None = None
    evidence: dict[str, Any] = Field(default_factory=dict)


class SessionResolveResponse(BaseModel):
    """Result of canonical session resolution."""

    matched: bool
    state: Literal[
        "active", "waiting_customer", "waiting_agent", "escalated",
        "closed", "provisional", "ambiguous", "stale",
    ]
    session_id: str | None = None
    session_key: str | None = None
    confidence: float = 0.0
    match_reason: list[str] = Field(default_factory=list)
    candidates: list[dict[str, Any]] = Field(default_factory=list)


class SessionFocusResolveRequest(BaseModel):
    """A UIA focus observation from the interaction layer, not a collector event."""

    platform: str
    shop_id: str
    account_id: str | None = None
    conversation_id: str | None = None
    buyer_id: str | None = None
    hint_text: str | None = None
    recent_texts: list[str] = Field(default_factory=list)
    evidence: dict[str, Any] = Field(default_factory=dict)


class SessionFocusCandidate(BaseModel):
    """A canonical session that may correspond to the observed UI focus."""

    session_id: str
    session_key: str
    account_id: str | None = None
    conversation_id: str | None = None
    state: str
    last_seen_at: datetime | None = None
    latest_push_sequence: int = 0
    confidence: float = 0.0
    match_reason: list[str] = Field(default_factory=list)


class SessionFocusResolveResponse(BaseModel):
    """Result of mapping a UIA focus observation to canonical sessions."""

    matched: bool
    session_id: str | None = None
    session_key: str | None = None
    latest_push_sequence: int = 0
    confidence: float = 0.0
    match_reason: list[str] = Field(default_factory=list)
    candidates: list[SessionFocusCandidate] = Field(default_factory=list)


class KnowledgeProposalRequest(BaseModel):
    """Create or update a knowledge item through reviewable proposal."""

    operation: Literal["create", "update", "archive"]
    tenant_id: str = "default"
    kind: KnowledgeKind = "unknown"
    title: str = ""
    trigger: str = ""
    content: str = ""
    notes: str = ""
    shop_ids: list[str] = Field(default_factory=list)
    product_ids: list[str] = Field(default_factory=list)
    conditions: list[str] = Field(default_factory=list)
    constraints: list[str] = Field(default_factory=list)
    variables: list[str] = Field(default_factory=list)
    risk_flags: list[str] = Field(default_factory=list)
    status: Literal["draft", "proposed", "published", "archived"] = "draft"
    base_knowledge_id: str | None = None
    expected_version: int | None = None
    reason: str = ""
    evidence_event_ids: list[str] = Field(default_factory=list)
    payload: dict[str, Any] = Field(default_factory=dict)
    application_mode: Literal["always_on", "contextual", "reference_only"] | None = None
    template_mode: Literal["verbatim", "slot_fill", "paraphrase", "none"] | None = None
    intent: str | None = None
    layer: str | None = None
    priority: int | None = None
    params: dict[str, Any] | None = None


class KnowledgeProposalResponse(BaseModel):
    """One reviewable knowledge proposal."""

    proposal_id: str
    tenant_id: str
    operation: str
    status: Literal["proposed", "approved", "rejected"]
    base_knowledge_id: str | None = None
    proposed_payload: dict[str, Any]
    reason: str = ""
    evidence_event_ids: list[str] = Field(default_factory=list)
    expected_version: int | None = None
    created_at: datetime
    decided_at: datetime | None = None
    decided_by: str | None = None
    applied_knowledge_id: str | None = None


class KnowledgeProposalListResponse(BaseModel):
    """Proposal list for the review console."""

    items: list[KnowledgeProposalResponse]
    total: int


class CollectorHeartbeat(BaseModel):
    """Health and identity metadata reported by a local collector."""

    collector_id: str
    shop_id: str
    operator_account: str | None = None
    version: str | None = None
    pid: int | None = None
    hostname: str | None = None
    queue_length: int = 0
    memory_status: str | None = None
    renderer_status: str | None = None
    uia_status: str | None = None
    max_pending_events: int | None = None
    outbox_files: int | None = None
    outbox_bytes: int | None = None
    metrics: dict[str, object] | None = None
    occurred_at: datetime | None = None


class DecisionHistoryItem(BaseModel):
    """One prior turn injected into grounded decision context."""

    message_id: str | None = None
    actor_type: str = "customer"
    actor_id: str | None = None
    occurred_at: str | None = None
    text: str = ""
    attachment_count: int = 0


class DecisionRequest(BaseModel):
    """Input for local context assembly."""

    tenant_id: str = "default"
    platform: str = "manual"
    shop_id: str = "manual"
    account_id: str | None = None
    conversation_id: str = "manual"
    message: str = Field(min_length=1)
    order_ids: list[str] = Field(default_factory=list)
    product_ids: list[str] = Field(default_factory=list)
    attachment_ids: list[str] = Field(default_factory=list)
    attachments: list[Attachment] = Field(default_factory=list)
    reply_count: int = Field(default=1, ge=1, le=5)
    history: list[DecisionHistoryItem] = Field(default_factory=list)
    context_revision: int | None = None
    restrict_order_ids: bool = False
    history_summary: str | None = None
    trace_id: str | None = None

    @model_validator(mode="after")
    def _derive_attachment_ids(self) -> "DecisionRequest":
        if not self.attachment_ids and self.attachments:
            self.attachment_ids = list(dict.fromkeys(item.attachment_id for item in self.attachments))
        return self


class OperatorSignal(BaseModel):
    """A concise human-in-the-loop notification."""

    kind: Literal["report", "present"]
    code: str
    severity: Literal["info", "warning", "high"]
    message: str
    requires_ack: bool = False


class DecisionResponse(BaseModel):
    """Local decision result before a remote LLM provider is attached."""

    decision: Literal["present", "ask", "escalate"]
    reply_draft: str | None
    reply_drafts: list[str] = Field(default_factory=list)
    recommended_action: str
    action_steps: list[str] = Field(default_factory=list)
    reply_cautions: list[str] = Field(default_factory=list)
    evidence_ids: list[str]
    missing_facts: list[str]
    risk_flags: list[str]
    operator_signals: list[OperatorSignal]
    knowledge_snapshot: str
    context_revision: int
    model_name: str | None = None
    generation_status: str = "local_grounded"
    tool_results: list[dict[str, Any]] = Field(default_factory=list)


class LLMConfigResponse(BaseModel):
    """Safe persisted LLM endpoint configuration."""

    enabled: bool = False
    provider: Literal["none", "openai_compatible", "ollama"] = "none"
    base_url: str = ""
    model: str = ""
    api_key_configured: bool = False
    timeout_seconds: float = 8.0
    stream: bool = False


class LLMConfigUpdate(BaseModel):
    """User-editable LLM endpoint configuration."""

    enabled: bool = False
    provider: Literal["none", "openai_compatible", "ollama"] = "none"
    base_url: str = ""
    model: str = ""
    api_key: str | None = None
    timeout_seconds: float = Field(default=8.0, ge=1.0, le=120.0)
    stream: bool = False


class FocusHistoryEntry(BaseModel):
    """One interaction-layer focus observation reported by the native agent."""

    occurred_at: datetime
    session_key: str | None = None
    state: str = Field(min_length=1)
    detail: str | None = None
    agent_id: str | None = None


class FocusHistoryBatch(BaseModel):
    """Batch of focus observations uploaded asynchronously by the agent (trunk T7)."""

    batch_id: str | None = None
    entries: list[FocusHistoryEntry] = Field(min_length=1, max_length=500)
