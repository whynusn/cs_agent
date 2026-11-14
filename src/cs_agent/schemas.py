"""Public API schemas and internal value objects."""

from datetime import datetime
from typing import Any, Literal

from pydantic import BaseModel, ConfigDict, Field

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


class KnowledgeImportResponse(BaseModel):
    """Summary returned after importing a source file."""

    source_file: str
    imported_count: int
    kind_counts: dict[str, int]
    clarification_count: int
    knowledge_ids: list[str]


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


class LoginStatusResponse(BaseModel):
    """Safe browser-login status without session secrets."""

    login_id: str
    platform: str
    status: str
    current_url: str
    created_at: str
    last_checked_at: str
    error: str | None = None
    capture_status: str = "not_started"
    events_seen: int = 0
    last_event_at: str | None = None
    last_decision_status: str | None = None
    last_decision_preview: str | None = None
    capture_error: str | None = None
    transport: str = "browser"
    capture_diagnostics: dict[str, object] | None = None
    browser_ws_diagnostics: dict[str, object] | None = None


class DecisionRequest(BaseModel):
    """Input for local context assembly."""

    tenant_id: str = "default"
    platform: str = "manual"
    shop_id: str = "manual"
    conversation_id: str = "manual"
    message: str = Field(min_length=1)
    order_ids: list[str] = Field(default_factory=list)
    product_ids: list[str] = Field(default_factory=list)
    attachment_ids: list[str] = Field(default_factory=list)
    reply_count: int = Field(default=1, ge=1, le=5)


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
