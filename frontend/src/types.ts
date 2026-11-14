export type Page = 'overview' | 'knowledge' | 'platforms' | 'decision' | 'logs' | 'settings'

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

export interface LoginStatus {
  login_id: string
  platform: string
  status: string
  current_url: string
  created_at: string
  last_checked_at: string
  error: string | null
  capture_status: string
  events_seen: number
  last_event_at: string | null
  last_decision_status: string | null
  last_decision_preview: string | null
  capture_error: string | null
  transport?: string
  capture_diagnostics?: Record<string, string | number | boolean | null> | null
  browser_ws_diagnostics?: Record<string, string | number | boolean | null> | null
}

export interface QianniuOpenApiStatus {
  configured: boolean
  authorized: boolean
  transport: string
  endpoint: string
  oauth_user_nick: string | null
  oauth_expires_at: string | null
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
