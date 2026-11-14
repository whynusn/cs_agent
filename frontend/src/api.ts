import type { DecisionResponse, KnowledgeListResponse, LoginStatus, LLMConfig, LogResponse, QianniuOpenApiStatus } from './types'

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const response = await fetch(path, {
    ...init,
    headers: {
      ...(init?.body instanceof FormData ? {} : { 'Content-Type': 'application/json' }),
      ...init?.headers,
    },
  })
  const payload = await response.json().catch(() => ({}))
  if (!response.ok) throw new Error(payload.detail ?? `请求失败：${response.status}`)
  return payload as T
}

export const api = {
  health: () => request<{ status: string; service: string }>('/health'),
  connectors: () => request<{ platforms: string[]; fact_providers: string[] }>('/v1/connectors'),
  knowledge: () => request<KnowledgeListResponse>('/v1/knowledge'),
  logs: (limit = 120) => request<LogResponse>(`/v1/logs/tail?limit=${limit}`),
  importKnowledge: (file: File) => {
    const form = new FormData()
    form.append('file', file)
    return request<{ imported_count: number; kind_counts: Record<string, number>; clarification_count: number }>(
      '/v1/knowledge/import/xlsx',
      { method: 'POST', body: form },
    )
  },
  uploadAttachment: (file: File) => {
    const form = new FormData()
    form.append('file', file)
    return request<{ attachment_id: string; content_type: string; file_name: string; size: number }>(
      '/v1/attachments', { method: 'POST', body: form },
    )
  },
  knowledgeChange: (instruction: string, confirm = false) =>
    request<{ status: string; message: string; knowledge_ids: string[]; questions: string[]; diff: Record<string, unknown> }>(
      '/v1/knowledge/changesets',
      { method: 'POST', body: JSON.stringify({ instruction, confirm }) },
    ),
  decision: (payload: {
    platform: string
    shop_id: string
    conversation_id: string
    message: string
    order_ids: string[]
    product_ids: string[]
    attachment_ids: string[]
    reply_count: number
  }, signal?: AbortSignal) => request<DecisionResponse>('/v1/context/decision', { method: 'POST', body: JSON.stringify(payload), signal }),
  decisionStream: async (payload: {
    platform: string
    shop_id: string
    conversation_id: string
    message: string
    order_ids: string[]
    product_ids: string[]
    attachment_ids: string[]
    reply_count: number
  }, handlers: {
    onStage: (message: string) => void
    onToken: (text: string) => void
    onPartial: (data: {
      recommended_action?: string
      action_steps?: string[]
      internal_checks?: string[]
    }) => void
  }, signal?: AbortSignal) => {
    const response = await fetch('/v1/context/decision/stream', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      signal,
    })
    if (!response.ok) {
      const body = await response.json().catch(() => ({}))
      throw new Error(body.detail ?? `请求失败：${response.status}`)
    }
    if (!response.body) throw new Error('浏览器不支持流式响应')
    const reader = response.body.getReader()
    const decoder = new TextDecoder()
    let buffer = ''
    let result: DecisionResponse | null = null
    const consume = (block: string) => {
      let event = 'message'
      const data: string[] = []
      for (const line of block.split('\n')) {
        if (line.startsWith('event:')) event = line.slice(6).trim()
        if (line.startsWith('data:')) data.push(line.slice(5).trim())
      }
      if (!data.length) return
      const payload = JSON.parse(data.join('\n')) as {
        message?: string
        text?: string
        recommended_action?: string
        action_steps?: string[]
        internal_checks?: string[]
        [key: string]: unknown
      }
      if (event === 'stage' && payload.message) handlers.onStage(payload.message)
      else if (event === 'token' && payload.text) handlers.onToken(payload.text)
      else if (event === 'partial') handlers.onPartial(payload)
      else if (event === 'result') result = payload as unknown as DecisionResponse
      else if (event === 'error') throw new Error(String(payload.message ?? '决策生成失败'))
    }
    while (true) {
      const { value: chunk, done } = await reader.read()
      buffer += decoder.decode(chunk ?? new Uint8Array(), { stream: !done })
      const blocks = buffer.split('\n\n')
      buffer = blocks.pop() ?? ''
      for (const block of blocks) if (block.trim()) consume(block)
      if (done) break
    }
    if (buffer.trim()) consume(buffer)
    if (!result) throw new Error('流式响应未返回最终决策')
    return result
  },
  event: (payload: Record<string, unknown>) =>
    request<{ accepted: boolean; duplicate: boolean; conversation_id: string; context_revision: number; association_status: string }>(
      '/v1/platform/events',
      { method: 'POST', body: JSON.stringify(payload) },
    ),
  loginStart: (platform: string, transport = 'browser') =>
    request<LoginStatus>(`/v1/connectors/${platform}/login/start?transport=${encodeURIComponent(transport)}`, { method: 'POST' }),
  loginStatus: (platform: string, loginId: string) =>
    request<LoginStatus>(`/v1/connectors/${platform}/login/${loginId}`),
  loginClose: (platform: string, loginId: string) =>
    request<{ status: string }>(`/v1/connectors/${platform}/login/${loginId}/close`, { method: 'POST' }),
  loginConnect: (platform: string, loginId: string) =>
    request<LoginStatus>(`/v1/connectors/${platform}/login/${loginId}/connect`, { method: 'POST' }),
  qianniuApiConnect: () =>
    request<LoginStatus>('/v1/connectors/qianniu/openapi/connect', { method: 'POST' }),
  qianniuOAuthAuthorize: () =>
    request<{ authorize_url: string; state: string }>('/v1/connectors/qianniu/oauth/authorize'),
  qianniuOpenApiStatus: () =>
    request<QianniuOpenApiStatus>('/v1/connectors/qianniu/openapi/status'),
  llmConfig: () => request<LLMConfig>('/v1/llm/config'),
  llmSave: (payload: {
    enabled: boolean
    provider: string
    base_url: string
    model: string
    api_key?: string
    timeout_seconds: number
    stream: boolean
  }) => request<LLMConfig>('/v1/llm/config', { method: 'PUT', body: JSON.stringify(payload) }),
  llmTest: () => request<{ ok: boolean; message: string; preview?: string }>('/v1/llm/test', { method: 'POST' }),
}
