export type Page = 'overview' | 'sessions' | 'collectors' | 'approvals' | 'knowledge' | 'decision' | 'logs' | 'settings'

export interface KnowledgeUnit {
  knowledge_id: string
  tenant_id: string
  kind: string
  title: string
  trigger: string
  content: string
  notes: string
  conditions: string[]
  constraints: string[]
  variables: string[]
  risk_flags: string[]
  status: string
  source: { file_name: string; location: string; source_text: string } | null
  version: number
  created_at: string
}

export interface KnowledgeListResponse {
  items: KnowledgeUnit[]
  total: number
}

export interface OperatorSignal {
  kind: 'report' | 'present'
  code: string
  severity: 'info' | 'warning' | 'high'
  message: string
  requires_ack: boolean
}

export interface DecisionResponse {
  decision: 'present' | 'ask' | 'escalate'
  reply_draft: string | null
  reply_drafts: string[]
  recommended_action: string
  action_steps: string[]
  reply_cautions: string[]
  evidence_ids: string[]
  missing_facts: string[]
  risk_flags: string[]
  operator_signals: OperatorSignal[]
  knowledge_snapshot: string
  context_revision: number
  model_name: string | null
  generation_status: string
}

export interface LLMConfig {
  enabled: boolean
  provider: 'none' | 'openai_compatible' | 'ollama'
  base_url: string
  model: string
  api_key_configured: boolean
  timeout_seconds: number
  stream: boolean
}

export interface LogRecord {
  timestamp?: string
  level?: string
  logger?: string
  message?: string
  request_id?: string
  event_id?: string
  conversation_id?: string
  platform?: string
  [key: string]: unknown
}

export interface LogResponse {
  items: LogRecord[]
  count: number
}

export interface SessionSummary {
  session_id: string
  session_key: string
  platform: string
  shop_id: string
  account_id: string
  conversation_id: string
  state: string
  revision: number
  first_seen_at: string
  last_seen_at: string
}

export interface SessionMessage {
  event_id: string
  session_id: string
  source_message_id: string | null
  occurred_at: string
  actor_type: string
  actor_id: string | null
  message_type: string
  text: string | null
  attachments: { attachment_id?: string; url?: string; mime_type?: string }[]
}

export interface CollectorStatus {
  collector_id: string
  shop_id?: string
  last_seen_at?: string
  version?: string
  queue_length?: number
  memory_status?: string
  uia_status?: string
  max_pending_events?: number
  outbox_files?: number
  outbox_bytes?: number
  status?: 'online' | 'stale' | 'offline'
}

export interface DeadLetter {
  event_id: string
  error_code: string
  error_message: string
  failed_at: string
  replay_attempts: number
}

export interface KnowledgeProposal {
  proposal_id: string
  operation: 'create' | 'update' | 'archive'
  status: 'proposed' | 'approved' | 'rejected'
  base_knowledge_id?: string | null
  proposed_payload: KnowledgeUnit & { applied_knowledge_id?: string }
  reason?: string
  created_at: string
  decided_at?: string | null
}
