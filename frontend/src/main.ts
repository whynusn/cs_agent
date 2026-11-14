import './styles.css'

import { api } from './api'
import type { CollectorStatus, DeadLetter, DecisionResponse, KnowledgeProposal, KnowledgeUnit, LLMConfig, LogRecord, Page, SessionMessage, SessionSummary } from './types'

const state: {
  page: Page
  apiReady: boolean
  knowledge: KnowledgeUnit[]
  logs: LogRecord[]
  decision: DecisionResponse | null
  decisionInput: {
    platform: string
    shop_id: string
    conversation_id: string
    message: string
    order_ids: string[]
    product_ids: string[]
    attachment_ids: string[]
    reply_count: number
  } | null
  decisionStatus: 'idle' | 'loading' | 'success' | 'error' | 'timeout'
  decisionError: string | null
  decisionStages: string[]
  decisionStreamText: string
  decisionPreview: {
    recommended_action: string
    action_steps: string[]
    internal_checks: string[]
  } | null
  feedback: { status: 'idle' | 'submitting' | 'success' | 'error'; message: string } | null
  llm: LLMConfig | null
  attachments: { id: string; name: string; preview: string }[]
  sessions: SessionSummary[]
  selectedSession: SessionSummary | null
  sessionMessages: SessionMessage[]
  collectors: CollectorStatus[]
  deadLetters: DeadLetter[]
  proposals: KnowledgeProposal[]
} = {
  page: 'overview',
  apiReady: false,
  knowledge: [],
  logs: [],
  decision: null,
  decisionInput: null,
  decisionStatus: 'idle',
  decisionError: null,
  decisionStages: [],
  decisionStreamText: '',
  decisionPreview: null,
  feedback: null,
  llm: null,
  attachments: [],
  sessions: [],
  selectedSession: null,
  sessionMessages: [],
  collectors: [],
  deadLetters: [],
  proposals: [],
}

const app = document.querySelector<HTMLDivElement>('#app')!
let toastTimer: number | undefined

function escapeHtml(value: unknown): string {
  return String(value ?? '')
    .replaceAll('&', '&' + 'amp;')
    .replaceAll('<', '&' + 'lt;')
    .replaceAll('>', '&' + 'gt;')
    .replaceAll('"', '&' + 'quot;')
    .replaceAll("'", '&#039;')
}

function value(selector: string): string {
  const element = document.querySelector<HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement | HTMLElement>(selector)
  if (!element) return ''
  if ('value' in element) return String(element.value ?? '').trim()
  return (element.innerText || element.textContent || '').trim()
}

function readLLMForm(): {
  enabled: boolean
  provider: string
  base_url: string
  model: string
  api_key?: string
  timeout_seconds: number
  stream: boolean
} {
  return {
    enabled: document.querySelector<HTMLInputElement>('#llm-enabled')?.checked ?? false,
    provider: value('#llm-provider'),
    base_url: value('#llm-base-url'),
    model: value('#llm-model'),
    api_key: document.querySelector<HTMLInputElement>('#llm-api-key')?.value || undefined,
    timeout_seconds: Number(value('#llm-timeout')) || 8,
    stream: false,
  }
}

function readDecisionForm() {
  return {
    platform: value('#decision-platform'),
    shop_id: 'console-shop',
    conversation_id: value('#decision-conversation') || '当前会话',
    message: value('#decision-message'),
    order_ids: value('#decision-order') ? [value('#decision-order')] : [],
    product_ids: value('#decision-product') ? [value('#decision-product')] : [],
    attachment_ids: state.attachments.map((item) => item.id),
    reply_count: Math.min(5, Math.max(1, Number(value('#decision-reply-count')) || 1)),
  }
}

async function uploadDecisionImage(file: File): Promise<void> {
  if (file.size > 10 * 1024 * 1024) throw new Error('图片不能超过 10 MB。')
  const uploaded = await api.uploadAttachment(file)
  state.attachments.push({ id: uploaded.attachment_id, name: uploaded.file_name, preview: URL.createObjectURL(file) })
}

function refreshAttachmentView(): void {
  const root = document.querySelector<HTMLElement>('#decision-attachments')
  if (!root) return
  root.innerHTML = state.attachments.map((item) => `<div class="attachment-chip"><img src="${item.preview}" alt="${escapeHtml(item.name)}" /><span>${escapeHtml(item.name)}</span><button type="button" data-remove-attachment="${item.id}">×</button></div>`).join('')
  root.querySelectorAll<HTMLButtonElement>('[data-remove-attachment]').forEach((button) => button.addEventListener('click', () => {
    const id = button.dataset.removeAttachment
    const item = state.attachments.find((attachment) => attachment.id === id)
    if (item) URL.revokeObjectURL(item.preview)
    state.attachments = state.attachments.filter((attachment) => attachment.id !== id)
    refreshAttachmentView()
  }))
}

function setNotice(text: string, tone: 'success' | 'error' | 'info' = 'info'): void {
  let root = document.querySelector<HTMLDivElement>('#toast-root')
  if (!root) {
    root = document.createElement('div')
    root.id = 'toast-root'
    root.className = 'toast-root'
    document.body.append(root)
  }
  root.innerHTML = `<div class="toast ${tone}" role="status"><span>${escapeHtml(text)}</span><button aria-label="关闭提示">×</button></div>`
  root.querySelector('button')?.addEventListener('click', () => { root!.innerHTML = '' })
  if (toastTimer !== undefined) window.clearTimeout(toastTimer)
  toastTimer = window.setTimeout(() => { root!.innerHTML = '' }, 5000)
}

async function loadOverview(): Promise<void> {
  try {
    const [health, knowledge, logs, llm, sessions, collectors, deadLetters, proposals] = await Promise.all([
      api.health(), api.knowledge(), api.logs(20), api.llmConfig(),
      api.sessions(), api.collectors(), api.deadLetters(), api.proposals(),
    ])
    state.apiReady = health.status === 'ok'
    state.knowledge = knowledge.items
    state.logs = logs.items
    state.llm = llm
    state.sessions = sessions.items
    state.collectors = collectors.items
    state.deadLetters = deadLetters.items
    state.proposals = proposals.items
  } catch (error) {
    state.apiReady = false
    setNotice(error instanceof Error ? error.message : '后端连接失败', 'error')
  }
}

function pageTitle(): string {
  return ({
    overview: '系统总览', sessions: '会话接入', collectors: '采集器状态', approvals: '知识审批',
    knowledge: '知识管理', decision: '决策调试', logs: '运行日志', settings: '模型设置',
  })[state.page]
}

function navItem(page: Page, label: string, icon: string): string {
  return `<button class="nav-item ${state.page === page ? 'active' : ''}" data-page="${page}"><span class="nav-icon">${icon}</span><span>${label}</span></button>`
}

function shell(content: string): string {
  return `<div class="shell"><aside class="sidebar"><div class="brand"><div class="brand-mark">CS</div><div><strong>CS Agent</strong><span>决策辅助控制台</span></div></div><div class="nav-label">工作台</div><nav>${navItem('overview', '总览', '⌂')}${navItem('sessions', '会话接入', '⇄')}${navItem('collectors', '采集器', '◉')}${navItem('approvals', '知识审批', '✓')}${navItem('knowledge', '知识管理', '◇')}${navItem('decision', '决策调试', '✦')}${navItem('logs', '运行日志', '≡')}${navItem('settings', '模型设置', '⚙')}</nav><div class="sidebar-foot"><span class="status-dot ${state.apiReady ? 'on' : ''}"></span>${state.apiReady ? '核心服务在线' : '等待核心服务'}</div></aside><main class="main"><header class="topbar"><div><div class="eyebrow">本地控制台</div><h1>${pageTitle()}</h1></div><div class="top-actions"><span class="pill ${state.apiReady ? 'pill-green' : 'pill-red'}"><span class="status-dot ${state.apiReady ? 'on' : ''}"></span>${state.apiReady ? 'API 在线' : 'API 离线'}</span><button class="icon-button" data-refresh title="刷新">↻</button></div></header><section class="content">${content}</section></main></div>`
}

function renderOverview(): string {
  const riskCount = state.knowledge.filter((item) => item.risk_flags.length > 0).length
  const pendingApprovals = state.proposals.filter((item) => item.status === 'proposed').length
  const onlineCollectors = state.collectors.filter((item) => item.status !== 'offline').length
  const deadLetters = state.deadLetters.length
  return `<div class="hero"><div><span class="eyebrow">运行概览</span><h2>知识、事件与决策<br><em>收敛到一条链路</em></h2><p>千牛侧只保留已验证的本地采集路线；采集器把消息事件推送到本地服务，控制台负责会话、知识、决策和日志。</p></div><div class="hero-orbit"><div class="orbit-core">AI<br><small>运行时</small></div><i></i><b></b><span></span></div></div><div class="metrics"><div class="metric-card"><span>标准会话</span><strong>${state.sessions.length}</strong><small>平台+店铺+客服+会话</small></div><div class="metric-card"><span>在线采集器</span><strong>${onlineCollectors}</strong><small>心跳与本地队列状态</small></div><div class="metric-card"><span>待审批知识</span><strong>${pendingApprovals}</strong><small>仅审批后进入决策</small></div><div class="metric-card"><span>死信事件</span><strong>${deadLetters}</strong><small>可隔离回放</small></div><div class="metric-card"><span>风险知识</span><strong>${riskCount}</strong><small>包含风险或变量</small></div></div><div class="grid-two"><div class="panel"><div class="panel-head"><div><span class="eyebrow">快速开始</span><h3>从哪里开始</h3></div></div><div class="quick-grid"><button data-go="sessions" class="quick-card"><span class="quick-icon blue">⇄</span><strong>查看会话</strong><small>检查标准事件和会话绑定</small></button><button data-go="approvals" class="quick-card"><span class="quick-icon amber">✓</span><strong>审批知识</strong><small>审批通过后进入检索</small></button><button data-go="decision" class="quick-card"><span class="quick-icon violet">✦</span><strong>调试决策</strong><small>输入客户问题，查看证据和提示</small></button></div></div><div class="panel"><div class="panel-head"><div><span class="eyebrow">最近活动</span><h3>最近活动</h3></div><button class="text-button" data-go="logs">查看全部 →</button></div>${renderLogRows(state.logs.slice(-5).reverse())}</div></div>`
}

const platformLabels: Record<string, string> = { taobao: '千牛 / 淘宝', qianniu: '千牛', manual: '手动输入' }
const kindLabels: Record<string, string> = {
  fact: '业务事实', policy: '服务政策', rule: '售后规则', procedure: '处理流程', state_machine: '递进流程',
  template: '回复话术', style_guide: '表达规范', prohibition: '禁止事项', parameter: '参数规则',
  example_case: '案例', glossary: '术语', unknown: '待澄清',
}
const signalCodeLabels: Record<string, string> = {
  ORDER_LINK_REQUIRED: '需要确认订单', ATTACHMENT_REVIEW_REQUIRED: '需要查看附件',
  MANUAL_AMOUNT_REQUIRED: '补偿金额需人工填写', KNOWLEDGE_REVIEW_REQUIRED: '知识命中需复核',
  REPLY_DRAFT_READY: '回复草稿已生成', LLM_FALLBACK: '模型不可用，已本地兜底',
}
const riskFlagLabels: Record<string, string> = {
  requires_verified_slot: '发送前替换占位信息', action_evidence_required: '确认动作已实际执行',
  attachment_not_classified: '附件尚未判断', no_evidence: '没有匹配到适用知识', needs_clarification: '知识仍需澄清',
  high_risk_claim: '高风险表述需复核',
}
const missingFactLabels: Record<string, string> = {
  订单关联未完成: '系统未完成订单关联，请检查接入层上下文。',
}
const logMessageLabels: Record<string, string> = {
  'http.request.completed': '接口请求完成', 'http.request.failed': '接口请求失败',
  'platform.event.accepted': '平台事件已接收', 'platform.event.duplicate': '重复平台事件已忽略',
  'decision.context.assembled': '决策上下文已组装', 'decision.llm_fallback': '模型端点失败，已回退本地规则',
  'knowledge.changeset.drafted': '知识变更草稿已生成',
}

function humanKnowledgeMessage(message: string): string {
  if (message.includes('knowledge_id') || message.includes('请补充适用范围')) return '已生成知识草稿，请在知识管理中继续补充并确认发布。'
  return message
}

function renderKnowledgeItem(item: KnowledgeUnit): string {
  const risk = item.risk_flags.length ? '<span class="tag risk">需复核</span>' : ''
  return `<article class="knowledge-item"><div class="item-top"><span class="tag">${escapeHtml(kindLabels[item.kind] ?? '待澄清')}</span>${risk}<span class="item-source">${escapeHtml(item.source?.file_name ?? '手动创建')}</span></div><strong>${escapeHtml(item.title)}</strong><p>${escapeHtml(item.content.slice(0, 160))}${item.content.length > 160 ? '…' : ''}</p><div class="item-bottom"><span>触发：${escapeHtml(item.trigger || '未填写')}</span><span>版本 ${item.version}</span></div></article>`
}

function renderKnowledge(): string {
  return `<div class="grid-two knowledge-layout"><div class="panel"><div class="panel-head"><div><span class="eyebrow">导入</span><h3>导入非规范知识源</h3></div></div><label class="dropzone" for="knowledge-file"><input id="knowledge-file" type="file" accept=".xlsx,.xls" /><span class="drop-icon">↑</span><strong>点击选择 Excel 文件</strong><small>保留原始行号，自动识别规则、话术、流程和禁止项</small></label><div class="divider"></div><div class="panel-head compact"><div><span class="eyebrow">自然语言编辑</span><h3>用自然语言更新知识</h3></div></div><textarea id="knowledge-instruction" class="textarea" rows="5" placeholder="例如：把少件场景改成先补发配件，补发运费由商家承担"></textarea><div class="form-row"><button class="button primary" data-knowledge-submit>生成变更预览</button><span class="muted">系统会先生成变更预览，不直接覆盖当前知识快照</span></div></div><div class="panel"><div class="panel-head"><div><span class="eyebrow">知识快照</span><h3>已导入知识 <span class="count-badge">${state.knowledge.length}</span></h3></div><button class="text-button" data-refresh-knowledge>刷新</button></div><div class="knowledge-list">${state.knowledge.length ? state.knowledge.slice().reverse().map(renderKnowledgeItem).join('') : '<div class="empty">还没有知识单元。先导入一份 Excel。</div>'}</div></div></div>`
}

function shortTime(value: string | undefined): string {
  return escapeHtml((value ?? '').replace('T', ' ').slice(0, 19))
}

function sessionStateLabel(value: string): string {
  return ({ active: '活跃', provisional: '临时', ambiguous: '待确认', stale: '过期', closed: '已关闭' } as Record<string, string>)[value] ?? value
}

function renderSessionCard(session: SessionSummary): string {
  return `<article class="knowledge-item" data-session-id="${escapeHtml(session.session_id)}" role="button" tabindex="0"><div class="item-top"><span class="tag">${escapeHtml(session.platform)}</span><span class="tag">${escapeHtml(sessionStateLabel(session.state))}</span><span class="item-source">rev ${escapeHtml(session.revision)}</span></div><strong>${escapeHtml(session.conversation_id)}</strong><p>客服 ${escapeHtml(session.account_id || '未知')} · 店铺 ${escapeHtml(session.shop_id)}</p><div class="item-bottom"><span>${shortTime(session.last_seen_at)}</span><span>${escapeHtml(session.session_key.slice(0, 28))}…</span></div></article>`
}

function renderMessage(message: SessionMessage): string {
  const isCustomer = message.actor_type === 'customer'
  return `<div class="log-row"><time>${shortTime(message.occurred_at)}</time><span class="level ${isCustomer ? 'info' : 'warning'}">${isCustomer ? '客户' : escapeHtml(message.actor_type)}</span><strong>${escapeHtml(message.message_type)}</strong><span class="muted">${escapeHtml(message.text || `${message.attachments.length} 个附件`)}</span></div>`
}

function renderSessions(): string {
  if (state.selectedSession) {
    const session = state.selectedSession
    return `<div class="panel logs-panel"><div class="panel-head"><div><span class="eyebrow">标准会话</span><h3>${escapeHtml(session.conversation_id)}</h3></div><button class="button ghost" data-back-sessions>返回列表</button></div><div class="settings-rules"><p>会话键：${escapeHtml(session.session_key)}</p><p>状态：${escapeHtml(sessionStateLabel(session.state))} · 版本 ${escapeHtml(session.revision)} · 最近更新 ${shortTime(session.last_seen_at)}</p></div><div class="log-table"><div class="log-head"><span>时间</span><span>角色</span><span>类型</span><span>内容</span></div>${state.sessionMessages.length ? state.sessionMessages.map(renderMessage).join('') : '<div class="empty">该会话暂无消息。</div>'}</div></div>`
  }
  return `<div class="panel logs-panel"><div class="panel-head"><div><span class="eyebrow">会话接入</span><h3>标准会话 <span class="count-badge">${state.sessions.length}</span></h3></div><button class="button ghost" data-refresh-sessions>刷新</button></div><div class="knowledge-list">${state.sessions.length ? state.sessions.map(renderSessionCard).join('') : '<div class="empty">还没有标准会话。可使用 tools/event_simulator.py 注入测试事件。</div>'}</div></div>`
}

function renderCollectors(): string {
  return `<div class="grid-two"><div class="panel"><div class="panel-head"><div><span class="eyebrow">采集器</span><h3>心跳与队列 <span class="count-badge">${state.collectors.length}</span></h3></div><button class="button ghost" data-refresh-collectors>刷新</button></div><div class="knowledge-list">${state.collectors.length ? state.collectors.map((collector) => `<article class="knowledge-item"><div class="item-top"><span class="tag">${escapeHtml(collector.status || 'unknown')}</span><span class="item-source">${shortTime(collector.last_seen_at)}</span></div><strong>${escapeHtml(collector.collector_id)}</strong><p>店铺 ${escapeHtml(collector.shop_id || '未知')} · 版本 ${escapeHtml(collector.version || '-')}</p><div class="item-bottom"><span>队列 ${escapeHtml(collector.queue_length ?? '-')}</span><span>UIA ${escapeHtml(collector.uia_status || '-')}</span><span>内存 ${escapeHtml(collector.memory_status || '-')}</span></div></article>`).join('') : '<div class="empty">暂无采集器心跳。</div>'}</div></div><div class="panel"><div class="panel-head"><div><span class="eyebrow">可靠性</span><h3>死信队列 <span class="count-badge">${state.deadLetters.length}</span></h3></div><button class="button ghost" data-refresh-dead-letters>刷新</button></div><div class="knowledge-list">${state.deadLetters.length ? state.deadLetters.map((item) => `<article class="knowledge-item"><div class="item-top"><span class="tag risk">${escapeHtml(item.error_code)}</span><span class="item-source">重放 ${escapeHtml(item.replay_attempts)} 次</span></div><strong>${escapeHtml(item.event_id)}</strong><p>${escapeHtml(item.error_message)}</p><div class="item-bottom"><span>${shortTime(item.failed_at)}</span><button class="button ghost" data-replay-dead-letter="${escapeHtml(item.event_id)}">回放</button></div></article>`).join('') : '<div class="empty">没有死信事件。</div>'}</div></div></div>`
}

function renderApprovals(): string {
  const pending = state.proposals.filter((item) => item.status === 'proposed')
  const drafts = state.knowledge.filter((item) => item.status === 'draft')
  return `<div class="grid-two"><div class="panel"><div class="panel-head"><div><span class="eyebrow">提案审批</span><h3>待处理 <span class="count-badge">${pending.length}</span></h3></div><button class="button ghost" data-refresh-proposals>刷新</button></div><div class="knowledge-list">${pending.length ? pending.map((proposal) => `<article class="knowledge-item"><div class="item-top"><span class="tag">${escapeHtml(proposal.operation)}</span><span class="tag risk">proposed</span><span class="item-source">${shortTime(proposal.created_at)}</span></div><strong>${escapeHtml(proposal.proposed_payload.title)}</strong><p>${escapeHtml(proposal.proposed_payload.content)}</p><div class="item-bottom"><span>${escapeHtml(proposal.reason || '无说明')}</span><span><button class="button primary" data-proposal-approve="${escapeHtml(proposal.proposal_id)}">通过</button> <button class="button ghost" data-proposal-reject="${escapeHtml(proposal.proposal_id)}">拒绝</button></span></div></article>`).join('') : '<div class="empty">没有待审批提案。</div>'}</div></div><div class="panel"><div class="panel-head"><div><span class="eyebrow">导入草稿</span><h3>待发布 <span class="count-badge">${drafts.length}</span></h3></div><button class="button ghost" data-refresh-knowledge>刷新</button></div><div class="knowledge-list">${drafts.length ? drafts.map((item) => `<article class="knowledge-item"><div class="item-top"><span class="tag">${escapeHtml(item.kind)}</span><span class="tag risk">draft</span></div><strong>${escapeHtml(item.title)}</strong><p>${escapeHtml(item.content.slice(0, 160))}</p><div class="item-bottom"><span>版本 ${escapeHtml(item.version)}</span><button class="button primary" data-knowledge-approve="${escapeHtml(item.knowledge_id)}">批准发布</button></div></article>`).join('') : '<div class="empty">没有待发布草稿。</div>'}</div></div></div>`
}

function renderDecisionResult(result: DecisionResponse): string {
  const generation = result.generation_status === 'llm_grounded' ? `模型已生成 · ${escapeHtml(result.model_name ?? '已配置模型')}` : '本地规则草稿'
  const checks = [...(result.missing_facts ?? []).map((item) => missingFactLabels[item] ?? item), ...(result.reply_cautions ?? [])]
    .filter((item, index, all) => all.indexOf(item) === index)
  const signals = (result.operator_signals ?? []).filter((signal) => {
    if (signal.code === 'REPLY_DRAFT_READY') return false
    if (signal.code === 'ORDER_LINK_REQUIRED' && (result.missing_facts ?? []).length) return false
    if (signal.code === 'ATTACHMENT_REVIEW_REQUIRED' && checks.some((item) => item.includes('图片'))) return false
    if (signal.code === 'MANUAL_AMOUNT_REQUIRED' && checks.some((item) => item.includes('补偿'))) return false
    return true
  })
  const risks = (result.risk_flags ?? []).filter((flag) => {
    if (flag === 'requires_verified_slot' && checks.some((item) => item.includes('占位') || item.includes('真实物流'))) return false
    if (flag === 'action_evidence_required' && checks.some((item) => item.includes('动作') || item.includes('补发'))) return false
    return true
  })
  const drafts = result.reply_drafts?.length ? result.reply_drafts : (result.reply_draft ? [result.reply_draft] : [])
  return `<div class="result-block"><span class="eyebrow">处理结论</span><p class="recommendation">${escapeHtml(result.recommended_action)}</p></div><div class="action-steps"><span class="eyebrow">建议步骤</span>${(result.action_steps ?? []).length ? `<ol>${result.action_steps.map((step) => `<li>${escapeHtml(step)}</li>`).join('')}</ol>` : '<p class="muted">暂无额外步骤。</p>'}</div><div class="draft-box"><div class="draft-label"><span>客户可读回复（${drafts.length} 个版本）</span><span class="tag">${generation}</span></div><div class="reply-variants">${drafts.map((draft, index) => `<article class="reply-variant"><div class="reply-variant-head"><strong>版本 ${index + 1}${index === 0 ? ' · 推荐' : ''}</strong><button class="button ghost copy-button" data-copy-draft-index="${index}">复制</button></div><p id="reply-draft-${index}">${escapeHtml(draft)}</p></article>`).join('')}</div></div>${checks.length || risks.length || signals.length ? `<div class="review-list"><span class="eyebrow">发送前确认</span>${checks.map((item) => `<div class="review-item warning"><span>!</span><p>${escapeHtml(item)}</p></div>`).join('')}${risks.map((flag) => `<div class="review-item warning"><span>!</span><p>${escapeHtml(riskFlagLabels[flag] ?? '命中需要复核的规则')}</p></div>`).join('')}${signals.map((signal) => `<div class="review-item ${signal.severity === 'high' ? 'high' : 'warning'}"><span>${signal.kind === 'report' ? '上报' : '提示'}</span><p><strong>${escapeHtml(signalCodeLabels[signal.code] ?? '需要人工关注')}</strong>：${escapeHtml(signal.message)}</p></div>`).join('')}</div>` : ''}<details class="evidence"><summary>系统依据（${result.evidence_ids.length} 条匹配知识）</summary><p class="muted">这些知识用于生成当前建议，客服无需逐条处理。</p></details>`
}

function renderDecisionFeedback(): string {
  if (!state.decision || !state.decisionInput) return ''
  const feedback = state.feedback
  return `<div class="feedback-panel"><div class="panel-head compact"><div><span class="eyebrow">本轮复盘</span><h3>把人工判断沉淀回知识库</h3></div><span class="tag">只生成草稿</span></div><p class="muted">如果这轮建议不准确，直接写出正确规则或回复方式。系统会把本轮客户消息、当前建议和你的修正一起生成知识变更预览。</p><textarea id="decision-feedback" class="textarea" rows="4" placeholder="例如：少件场景第一轮只确认配件名称和数量，不要承诺已经补发；确认后再创建补发动作。"></textarea><div class="form-row"><button class="button secondary" data-feedback-submit ${feedback?.status === 'submitting' ? 'disabled' : ''}>${feedback?.status === 'submitting' ? '正在生成…' : '生成知识变更预览'}</button>${feedback && feedback.status !== 'submitting' ? `<span class="feedback-result ${feedback.status}">${escapeHtml(humanKnowledgeMessage(feedback.message))}</span>` : ''}</div></div>`
}

function updateDecisionStreamView(): void {
  const stage = document.querySelector<HTMLElement>('#stream-stage')
  const draft = document.querySelector<HTMLElement>('#stream-draft')
  const steps = document.querySelector<HTMLElement>('#stream-steps')
  const partial = document.querySelector<HTMLElement>('#stream-partial')
  const recommendation = document.querySelector<HTMLElement>('#stream-recommendation')
  const actionSteps = document.querySelector<HTMLElement>('#stream-action-steps')
  if (stage) stage.textContent = state.decisionStages.at(-1) ?? '准备分析…'
  if (draft) {
    draft.textContent = state.decisionStreamText
    draft.classList.toggle('visible', Boolean(state.decisionStreamText))
  }
  if (steps) steps.innerHTML = state.decisionStages.map((item, index) => `<span class="stream-step ${index === state.decisionStages.length - 1 ? 'active' : 'done'}">${escapeHtml(item)}</span>`).join('')
  if (partial) partial.classList.toggle('visible', Boolean(state.decisionPreview))
  if (recommendation) recommendation.textContent = state.decisionPreview?.recommended_action ?? ''
  if (actionSteps) actionSteps.innerHTML = (state.decisionPreview?.action_steps ?? []).map((step) => `<li>${escapeHtml(step)}</li>`).join('')
}

function renderDecision(): string {
  const result = state.decision
  const input = state.decisionInput
  const output = state.decisionStatus === 'loading'
    ? `<div class="thinking-state"><div class="thinking-orb"><span></span><span></span><span></span></div><strong>正在分析这条客户消息</strong><p id="stream-stage">准备分析…</p><div id="stream-steps" class="stream-steps"></div><div id="stream-partial" class="stream-partial"><span class="partial-label">已形成建议</span><p id="stream-recommendation"></p><ol id="stream-action-steps"></ol></div><div id="stream-draft" class="stream-draft"></div><div class="thinking-bar"><i></i></div></div>`
    : state.decisionStatus === 'error' || state.decisionStatus === 'timeout'
      ? `<div class="decision-error"><span class="empty-icon">!</span><strong>${state.decisionStatus === 'timeout' ? '决策等待超时' : '决策生成失败'}</strong><p>${escapeHtml(state.decisionError ?? '请稍后重试。')}</p><button class="button secondary" data-decision-retry>重新生成</button></div>`
      : result ? renderDecisionResult(result) : '<div class="empty result-empty"><span class="empty-icon">✦</span><strong>还没有决策结果</strong><small>输入问题后，查看规则证据和人工提示。</small></div>'
  const platform = input?.platform ?? 'manual'
  const conversation = input?.conversation_id ?? ''
  const order = input?.order_ids?.[0] ?? ''
  const product = input?.product_ids?.[0] ?? ''
  const message = input?.message ?? ''
  const attachmentView = `<div id="decision-attachments" class="attachment-list">${state.attachments.map((item) => `<div class="attachment-chip"><img src="${item.preview}" alt="${escapeHtml(item.name)}" /><span>${escapeHtml(item.name)}</span><button type="button" data-remove-attachment="${item.id}">×</button></div>`).join('')}</div>`
  return `<div class="decision-layout"><div class="panel"><div class="panel-head"><div><span class="eyebrow">决策运行时</span><h3>输入客户问题</h3></div><span class="pill pill-blue">本地证据链${state.llm?.enabled ? ' + 模型' : ''}</span></div><div class="form-grid"><label>平台<select id="decision-platform"><option value="manual" ${platform === 'manual' ? 'selected' : ''}>手动输入</option><option value="taobao" ${platform === 'taobao' ? 'selected' : ''}>千牛 / 淘宝</option></select></label><label>内部会话标识<input id="decision-conversation" placeholder="留空则使用当前会话" value="${escapeHtml(conversation)}" /></label><label>内部订单标识<input id="decision-order" placeholder="由系统接入层提供" value="${escapeHtml(order)}" /></label><label>内部商品标识<input id="decision-product" placeholder="可选" value="${escapeHtml(product)}" /></label><label>回复版本数量<select id="decision-reply-count">${[1, 2, 3, 4, 5].map((count) => `<option value="${count}" ${((input?.reply_count ?? 1) === count) ? 'selected' : ''}>${count} 个版本</option>`).join('')}</select></label></div><div class="message-field"><span>客户消息</span><div id="decision-message" class="textarea rich-input" contenteditable="true" role="textbox" aria-multiline="true" data-placeholder="输入文字，或直接粘贴图片…">${escapeHtml(message)}</div><input id="decision-image" class="visually-hidden" type="file" accept="image/*" />${attachmentView}<small class="input-hint">可直接输入或粘贴文字，也可以把聊天截图粘贴到这里</small></div><div class="form-row"><button class="button primary" data-decision-submit ${state.decisionStatus === 'loading' ? 'disabled' : ''}>${state.decisionStatus === 'loading' ? '正在分析…' : '生成建议'}</button><span class="muted">可一次生成 1–5 个表达版本，图片会作为决策上下文</span></div></div><div class="panel result-panel"><div class="panel-head"><div><span class="eyebrow">输出</span><h3>决策结果</h3></div>${result ? `<span class="pill ${result.decision === 'present' ? 'pill-green' : 'pill-amber'}">${result.decision === 'present' ? '可直接呈现' : result.decision === 'ask' ? '需要补充内部信息' : '转人工'}</span>` : state.decisionStatus === 'loading' ? '<span class="pill pill-blue">分析中</span>' : ''}</div>${output}</div>${result ? renderDecisionFeedback() : ""}</div>`
}

function renderLogRows(logs: LogRecord[]): string {
  if (!logs.length) return '<div class="empty">暂无日志。</div>'
  return logs.map((log) => `<div class="log-row"><time>${escapeHtml((log.timestamp ?? '').replace('T', ' ').slice(0, 19))}</time><span class="level ${String(log.level ?? '').toLowerCase()}">${String(log.level ?? 'INFO').toUpperCase() === 'WARNING' ? '提醒' : String(log.level ?? 'INFO').toUpperCase() === 'ERROR' ? '错误' : '信息'}</span><strong>${escapeHtml(logMessageLabels[String(log.message ?? '')] ?? '运行事件')}</strong><span class="muted">${escapeHtml(platformLabels[String(log.platform ?? '')] ?? '')}</span></div>`).join('')
}

function renderLogs(): string {
  return `<div class="panel logs-panel"><div class="panel-head"><div><span class="eyebrow">可观测性</span><h3>结构化运行日志</h3></div><div class="form-row"><span class="muted">${state.logs.length} 条</span><button class="button ghost" data-refresh-logs>刷新</button></div></div><div class="log-table"><div class="log-head"><span>时间</span><span>级别</span><span>事件</span><span>上下文</span></div>${renderLogRows(state.logs.slice().reverse())}</div></div>`
}

function renderSettings(): string {
  const config = state.llm
  return `<div class="settings-layout"><div class="panel"><div class="panel-head"><div><span class="eyebrow">模型端点</span><h3>模型端点管理</h3></div><span class="pill ${config?.enabled ? 'pill-green' : 'pill-amber'}">${config?.enabled ? '已启用' : '未启用'}</span></div><p class="muted">端点配置保存在本机 SQLite。API 密钥只用于请求，不会在界面和日志中展示。</p><div class="form-grid settings-form"><label>接口类型<select id="llm-provider"><option value="none" ${config?.provider === 'none' ? 'selected' : ''}>未配置</option><option value="openai_compatible" ${config?.provider === 'openai_compatible' ? 'selected' : ''}>OpenAI 兼容接口</option><option value="ollama" ${config?.provider === 'ollama' ? 'selected' : ''}>本地 Ollama</option></select></label><label class="checkbox-label"><span>启用模型生成</span><input id="llm-enabled" type="checkbox" ${config?.enabled ? 'checked' : ''} /></label><label>服务地址<input id="llm-base-url" placeholder="例如 https://api.openai.com/v1 或 http://127.0.0.1:11434" value="${escapeHtml(config?.base_url ?? '')}" /></label><label>模型名称<input id="llm-model" placeholder="例如 gpt-4o-mini / qwen3:8b" value="${escapeHtml(config?.model ?? '')}" /></label><label>API 密钥<input id="llm-api-key" type="password" placeholder="${config?.api_key_configured ? '已保存，留空表示保持不变' : '可选'}" /></label><label>超时（秒）<input id="llm-timeout" type="number" min="1" max="120" value="${config?.timeout_seconds ?? 8}" /></label></div><div class="form-row"><button class="button primary" data-llm-save>保存配置</button><button class="button secondary" data-llm-test>测试连接</button><span class="muted">${config?.api_key_configured ? '已配置密钥' : '未配置密钥'}</span></div></div><div class="panel"><div class="panel-head compact"><div><span class="eyebrow">生成策略</span><h3>模型只负责草稿</h3></div></div><div class="settings-rules"><p>1. 本地知识检索和风险标记先执行。</p><p>2. 模型只能基于已命中的证据生成中文草稿。</p><p>3. 端点失败时自动回退本地规则，不阻塞客服查看。</p><p>4. 回复发送、订单修改和补偿执行仍需客服手动确认。</p></div></div></div>`
}

function pageContent(): string {
  if (state.page === 'overview') return renderOverview()
  if (state.page === 'sessions') return renderSessions()
  if (state.page === 'collectors') return renderCollectors()
  if (state.page === 'approvals') return renderApprovals()
  if (state.page === 'knowledge') return renderKnowledge()
  if (state.page === 'decision') return renderDecision()
  if (state.page === 'settings') return renderSettings()
  return renderLogs()
}

function render(): void {
  const animate = app.childElementCount > 0
  app.classList.remove('page-transition')
  if (animate) void app.offsetWidth
  app.innerHTML = shell(pageContent())
  if (animate) {
    app.classList.add('page-transition')
    app.addEventListener('animationend', () => app.classList.remove('page-transition'), { once: true })
  }
  bindEvents()
}

function bindEvents(): void {
  document.querySelectorAll<HTMLButtonElement>('[data-page]').forEach((button) => button.addEventListener('click', () => { state.page = button.dataset.page as Page; render() }))
  document.querySelectorAll<HTMLButtonElement>('[data-go]').forEach((button) => button.addEventListener('click', () => { state.page = button.dataset.go as Page; render() }))
  document.querySelector<HTMLButtonElement>('[data-refresh]')?.addEventListener('click', async () => { await loadOverview(); render() })
  document.querySelector<HTMLInputElement>('#knowledge-file')?.addEventListener('change', async (event) => {
    const file = (event.target as HTMLInputElement).files?.[0]
    if (!file) return
    try { const result = await api.importKnowledge(file); await loadOverview(); setNotice(`已处理 ${result.imported_count} 条知识，${result.clarification_count} 条需要复核。`, 'success'); render() } catch (error) { setNotice(error instanceof Error ? error.message : '导入失败', 'error') }
  })
  document.querySelector<HTMLButtonElement>('[data-knowledge-submit]')?.addEventListener('click', async () => {
    const instruction = value('#knowledge-instruction')
    if (!instruction) return setNotice('先输入一条知识变更指令。', 'info')
    try { const result = await api.knowledgeChange(instruction); await loadOverview(); setNotice(humanKnowledgeMessage(result.message), 'success'); render() } catch (error) { setNotice(error instanceof Error ? error.message : '变更生成失败', 'error') }
  })
  document.querySelector<HTMLButtonElement>('[data-decision-submit]')?.addEventListener('click', async () => {
    const payload = readDecisionForm()
    if (!payload.message && !payload.attachment_ids.length) return setNotice('请输入客户消息或上传图片。', 'info')
    if (!payload.message && payload.attachment_ids.length) payload.message = '请识别图片中的客户问题，并生成合适的客服回复。'
    state.decisionInput = payload
    state.decision = null
    state.decisionError = null
    state.decisionStatus = 'loading'
    state.decisionStages = ['准备分析…']
    state.decisionStreamText = ''
    state.decisionPreview = null
    state.feedback = null
    render()
    const controller = new AbortController()
    let timedOut = false
    const timeout = window.setTimeout(() => { timedOut = true; controller.abort() }, 20000)
    try {
      state.decision = await api.decisionStream(payload, {
        onStage: (message) => { state.decisionStages.push(message); updateDecisionStreamView() },
        onToken: (text) => { state.decisionStreamText += text; updateDecisionStreamView() },
        onPartial: (data) => {
          state.decisionPreview = {
            recommended_action: data.recommended_action ?? '已完成初步匹配，正在整理建议。',
            action_steps: data.action_steps ?? [],
            internal_checks: data.internal_checks ?? [],
          }
          updateDecisionStreamView()
        },
      }, controller.signal)
      state.decisionStatus = 'success'
    } catch (error) {
      state.decisionStatus = timedOut ? 'timeout' : 'error'
      state.decisionError = timedOut ? '等待模型和规则链路超过 20 秒，已停止等待。可以重试，或暂时关闭模型使用本地规则。' : error instanceof Error ? error.message : '决策失败'
    } finally {
      window.clearTimeout(timeout)
      render()
    }
  })
  const handleImage = async (file: File) => {
    try {
      await uploadDecisionImage(file)
      setNotice('图片已上传，将作为决策上下文。', 'success')
      refreshAttachmentView()
    } catch (error) { setNotice(error instanceof Error ? error.message : '图片上传失败', 'error') }
  }
  document.querySelector<HTMLInputElement>('#decision-image')?.addEventListener('change', async (event) => {
    const file = (event.target as HTMLInputElement).files?.[0]
    if (file) await handleImage(file)
  })
  const richInput = document.querySelector<HTMLElement>('#decision-message')
  richInput?.addEventListener('paste', async (event) => {
    const image = Array.from(event.clipboardData?.items ?? []).find((item) => item.type.startsWith('image/'))
    if (image) {
      event.preventDefault()
      const file = image.getAsFile()
      if (file) await handleImage(file)
      return
    }
    const text = event.clipboardData?.getData('text/plain')
    if (text) {
      event.preventDefault()
      document.execCommand('insertText', false, text)
    }
  })
  richInput?.addEventListener('dragover', (event) => event.preventDefault())
  richInput?.addEventListener('drop', async (event) => {
    event.preventDefault()
    const file = Array.from(event.dataTransfer?.files ?? []).find((item) => item.type.startsWith('image/'))
    if (file) await handleImage(file)
  })
  refreshAttachmentView()
  document.querySelector<HTMLButtonElement>('[data-decision-retry]')?.addEventListener('click', () => {
    document.querySelector<HTMLButtonElement>('[data-decision-submit]')?.click()
  })
  document.querySelector<HTMLButtonElement>('[data-feedback-submit]')?.addEventListener('click', async () => {
    const correction = value('#decision-feedback')
    if (!correction || !state.decision || !state.decisionInput) return setNotice('先写下你希望补充或纠正的规则。', 'info')
    state.feedback = { status: 'submitting', message: '' }
    render()
    const instruction = `新增一条人工复盘规则。客户消息：${state.decisionInput.message}\n系统当前建议：${state.decision.recommended_action}\n当前回复草稿：${state.decision.reply_draft ?? '无'}\n人工补充或纠正：${correction}`
    try {
      const result = await api.knowledgeChange(instruction)
      state.feedback = { status: 'success', message: result.message }
    } catch (error) {
      state.feedback = { status: 'error', message: error instanceof Error ? error.message : '知识变更预览失败' }
    }
    render()
  })
  document.querySelectorAll<HTMLButtonElement>('[data-copy-draft-index]').forEach((button) => button.addEventListener('click', async () => {
    const draft = document.querySelector<HTMLElement>(`#reply-draft-${button.dataset.copyDraftIndex}`)?.textContent?.trim()
    if (!draft) return
    try { await navigator.clipboard.writeText(draft); setNotice('回复草稿已复制。', 'success') } catch { setNotice('当前环境无法访问剪贴板，请手动复制。', 'info') }
  }))
  document.querySelector<HTMLButtonElement>('[data-refresh-knowledge]')?.addEventListener('click', async () => { state.knowledge = (await api.knowledge()).items; render() })
  document.querySelector<HTMLButtonElement>('[data-refresh-sessions]')?.addEventListener('click', async () => { state.sessions = (await api.sessions()).items; render() })
  document.querySelectorAll<HTMLElement>('[data-session-id]').forEach((card) => {
    const open = async () => {
      const sessionId = card.dataset.sessionId
      if (!sessionId) return
      const response = await api.sessionMessages(sessionId)
      state.selectedSession = response.session
      state.sessionMessages = response.items
      render()
    }
    card.addEventListener('click', () => { void open() })
    card.addEventListener('keydown', (event) => { if (event.key === 'Enter') void open() })
  })
  document.querySelector<HTMLButtonElement>('[data-back-sessions]')?.addEventListener('click', () => { state.selectedSession = null; state.sessionMessages = []; render() })
  document.querySelector<HTMLButtonElement>('[data-refresh-collectors]')?.addEventListener('click', async () => {
    const [collectors, deadLetters] = await Promise.all([api.collectors(), api.deadLetters()])
    state.collectors = collectors.items
    state.deadLetters = deadLetters.items
    render()
  })
  document.querySelector<HTMLButtonElement>('[data-refresh-dead-letters]')?.addEventListener('click', async () => { state.deadLetters = (await api.deadLetters()).items; render() })
  document.querySelectorAll<HTMLButtonElement>('[data-replay-dead-letter]').forEach((button) => button.addEventListener('click', async () => {
    const eventId = button.dataset.replayDeadLetter
    if (!eventId) return
    try {
      const result = await api.replayDeadLetter(eventId)
      state.deadLetters = (await api.deadLetters()).items
      setNotice(result.replayed ? '事件已回放成功。' : '事件仍处理失败，已保留在死信队列。', result.replayed ? 'success' : 'error')
      render()
    } catch (error) { setNotice(error instanceof Error ? error.message : '回放失败', 'error') }
  }))
  document.querySelector<HTMLButtonElement>('[data-refresh-proposals]')?.addEventListener('click', async () => {
    const [proposals, knowledge] = await Promise.all([api.proposals(), api.knowledge()])
    state.proposals = proposals.items
    state.knowledge = knowledge.items
    render()
  })
  document.querySelectorAll<HTMLButtonElement>('[data-proposal-approve], [data-proposal-reject]').forEach((button) => button.addEventListener('click', async () => {
    const proposalId = button.dataset.proposalApprove ? `${button.dataset.proposalApprove}` : `${button.dataset.proposalReject}`
    const decision = button.dataset.proposalApprove ? 'approve' : 'reject'
    if (!proposalId) return
    try {
      await api.decideProposal(proposalId, decision)
      const [proposals, knowledge] = await Promise.all([api.proposals(), api.knowledge()])
      state.proposals = proposals.items
      state.knowledge = knowledge.items
      setNotice(decision === 'approve' ? '提案已通过并发布。' : '提案已拒绝。', 'success')
      render()
    } catch (error) { setNotice(error instanceof Error ? error.message : '提案处理失败', 'error') }
  }))
  document.querySelectorAll<HTMLButtonElement>('[data-knowledge-approve]').forEach((button) => button.addEventListener('click', async () => {
    const knowledgeId = button.dataset.knowledgeApprove
    if (!knowledgeId) return
    try {
      await api.approveImportedKnowledge(knowledgeId)
      state.knowledge = (await api.knowledge()).items
      setNotice('知识已批准发布。', 'success')
      render()
    } catch (error) { setNotice(error instanceof Error ? error.message : '知识审批失败', 'error') }
  }))
  document.querySelector<HTMLButtonElement>('[data-refresh-logs]')?.addEventListener('click', async () => { state.logs = (await api.logs()).items; render() })
  document.querySelector<HTMLButtonElement>('[data-llm-save]')?.addEventListener('click', async () => {
    try {
      state.llm = await api.llmSave(readLLMForm())
      setNotice('模型端点配置已保存。', 'success')
      render()
    } catch (error) { setNotice(error instanceof Error ? error.message : '模型配置保存失败', 'error') }
  })
  document.querySelector<HTMLButtonElement>('[data-llm-test]')?.addEventListener('click', async () => {
    try {
      state.llm = await api.llmSave(readLLMForm())
      const result = await api.llmTest()
      setNotice(result.message, result.ok ? 'success' : 'error')
      render()
    } catch (error) { setNotice(error instanceof Error ? error.message : '模型连接测试失败', 'error') }
  })
}

await loadOverview()
render()
