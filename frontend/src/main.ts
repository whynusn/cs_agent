import './styles.css'

import { api } from './api'
import type { DecisionResponse, KnowledgeUnit, LLMConfig, LogRecord, LoginStatus, Page, QianniuOpenApiStatus } from './types'

const state: {
  page: Page
  apiReady: boolean
  knowledge: KnowledgeUnit[]
  logs: LogRecord[]
  connectors: string[]
  login: Record<string, LoginStatus | undefined>
  qianniuOpenApi: QianniuOpenApiStatus | null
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
} = { page: 'overview', apiReady: false, knowledge: [], logs: [], connectors: [], login: {}, qianniuOpenApi: null, decision: null, decisionInput: null, decisionStatus: 'idle', decisionError: null, decisionStages: [], decisionStreamText: '', decisionPreview: null, feedback: null, llm: null, attachments: [] }

const app = document.querySelector<HTMLDivElement>('#app')!
let loginPollTimer: number | undefined
let toastTimer: number | undefined

function escapeHtml(value: unknown): string {
  return String(value ?? '')
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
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
    const [health, knowledge, connectors, logs, llm, qianniuOpenApi] = await Promise.all([
      api.health(), api.knowledge(), api.connectors(), api.logs(20), api.llmConfig(), api.qianniuOpenApiStatus(),
    ])
    state.apiReady = health.status === 'ok'
    state.knowledge = knowledge.items
    state.connectors = connectors.platforms
    state.logs = logs.items
    state.llm = llm
    state.qianniuOpenApi = qianniuOpenApi
  } catch (error) {
    state.apiReady = false
    setNotice(error instanceof Error ? error.message : '后端连接失败', 'error')
  }
}

function startLoginPolling(): void {
  if (loginPollTimer !== undefined) return
  loginPollTimer = window.setInterval(async () => {
    let changed = false
    for (const [platform, login] of Object.entries(state.login)) {
      if (!login || login.status === 'closed') continue
      try {
        const next = await api.loginStatus(platform, login.login_id)
        if (next.status === 'not_found') {
          // Backend restarted or session garbage-collected: drop the stale
          // local entry so the card returns to "choose an access method".
          state.login[platform] = undefined
          changed = true
          continue
        }
        const changedFields = ['status', 'capture_status', 'events_seen', 'capture_error', 'last_decision_status', 'last_decision_preview'] as const
        const meaningfulChanged = changedFields.some((field) => next[field] !== login[field])
        if (meaningfulChanged) {
          state.login[platform] = next
          changed = true
        }
      } catch {
        // The login card remains usable while the backend restarts.
      }
    }
    if (changed) render()
  }, 4000)
}

function pageTitle(): string {
  return ({ overview: '系统总览', knowledge: '知识管理', platforms: '平台连接', decision: '决策调试', logs: '运行日志', settings: '模型设置' })[state.page]
}

function navItem(page: Page, label: string, icon: string): string {
  return `<button class="nav-item ${state.page === page ? 'active' : ''}" data-page="${page}"><span class="nav-icon">${icon}</span><span>${label}</span></button>`
}

function shell(content: string): string {
  return `<div class="shell"><aside class="sidebar"><div class="brand"><div class="brand-mark">CS</div><div><strong>CS Agent</strong><span>决策辅助控制台</span></div></div><div class="nav-label">工作台</div><nav>${navItem('overview', '总览', '⌂')}${navItem('knowledge', '知识管理', '◇')}${navItem('platforms', '平台连接', '↔')}${navItem('decision', '决策调试', '✦')}${navItem('logs', '运行日志', '≡')}${navItem('settings', '模型设置', '⚙')}</nav><div class="sidebar-foot"><span class="status-dot ${state.apiReady ? 'on' : ''}"></span>${state.apiReady ? '核心服务在线' : '等待核心服务'}</div></aside><main class="main"><header class="topbar"><div><div class="eyebrow">本地控制台</div><h1>${pageTitle()}</h1></div><div class="top-actions"><span class="pill ${state.apiReady ? 'pill-green' : 'pill-red'}"><span class="status-dot ${state.apiReady ? 'on' : ''}"></span>${state.apiReady ? 'API 在线' : 'API 离线'}</span><button class="icon-button" data-refresh title="刷新">↻</button></div></header><section class="content">${content}</section></main></div>`
}

function renderOverview(): string {
  const riskCount = state.knowledge.filter((item) => item.risk_flags.length > 0).length
  const platformCount = state.connectors.length
  return `<div class="hero"><div><span class="eyebrow">运行概览</span><h2>把知识、平台和决策<br><em>收进一个工作台</em></h2><p>先用本地规则和证据跑通链路，再逐步接入真实平台与模型。</p></div><div class="hero-orbit"><div class="orbit-core">AI<br><small>运行时</small></div><i></i><b></b><span></span></div></div><div class="metrics"><div class="metric-card"><span>知识单元</span><strong>${state.knowledge.length}</strong><small>当前 SQLite 快照</small></div><div class="metric-card"><span>待复核知识</span><strong>${riskCount}</strong><small>包含风险或变量</small></div><div class="metric-card"><span>可用平台</span><strong>${platformCount}</strong><small>已提供登录入口</small></div><div class="metric-card"><span>最近日志</span><strong>${state.logs.length}</strong><small>可追踪运行事件</small></div></div><div class="grid-two"><div class="panel"><div class="panel-head"><div><span class="eyebrow">快速开始</span><h3>从哪里开始</h3></div></div><div class="quick-grid"><button data-go="knowledge" class="quick-card"><span class="quick-icon amber">◇</span><strong>导入知识源</strong><small>上传 Excel，生成可复核知识单元</small></button><button data-go="platforms" class="quick-card"><span class="quick-icon blue">↔</span><strong>登录平台</strong><small>启动持久化浏览器登录会话</small></button><button data-go="decision" class="quick-card"><span class="quick-icon violet">✦</span><strong>调试决策</strong><small>输入客户问题，查看证据和提示</small></button></div></div><div class="panel"><div class="panel-head"><div><span class="eyebrow">最近活动</span><h3>最近活动</h3></div><button class="text-button" data-go="logs">查看全部 →</button></div>${renderLogRows(state.logs.slice(-5).reverse())}</div></div>`
}

const platformLabels: Record<string, string> = { pdd: '拼多多商家版', qianniu: '千牛', manual: '手动输入' }
const kindLabels: Record<string, string> = {
  fact: '业务事实', policy: '服务政策', rule: '售后规则', procedure: '处理流程', state_machine: '递进流程',
  template: '回复话术', style_guide: '表达规范', prohibition: '禁止事项', parameter: '参数规则',
  example_case: '案例', glossary: '术语', unknown: '待澄清',
}
const loginStatusLabels: Record<string, string> = {
  starting: '正在启动', browser_open: '浏览器已打开', logged_in_candidate: '已登录，等待连接',
  error: '启动失败', closed: '已关闭', not_found: '会话不存在',
}
const captureStatusLabels: Record<string, string> = {
  not_started: '未监听', connecting: '正在连接消息流', connected: '消息监听中',
  waiting_for_login: '等待千牛登录态', unsupported: '暂未支持消息监听', error: '监听异常', stopped: '已停止',
}
const decisionStatusLabels: Record<string, string> = {
  local_grounded: '本地规则已生成建议', llm_grounded: '模型已生成建议', error: '决策生成失败',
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
  'platform.login.browser_open': '平台登录窗口已打开', 'platform.login.start_failed': '平台登录窗口启动失败',
  'platform.login.closed': '平台登录会话已关闭', 'platform.capture.connected': '平台消息监听已连接',
  'platform.capture.failed': '平台消息监听异常', 'platform.capture.decision_failed': '事件决策生成失败',
  'platform.event.accepted': '平台事件已接收', 'platform.event.duplicate': '重复平台事件已忽略',
  'decision.context.assembled': '决策上下文已组装', 'decision.llm_fallback': '模型端点失败，已回退本地规则',
  'knowledge.changeset.drafted': '知识变更草稿已生成',
}

function humanStatus(value: string | undefined, labels: Record<string, string>, fallback = '未知'): string {
  return value ? labels[value] ?? fallback : fallback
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

function renderPlatformCard(platform: string, name: string, code: string, description: string): string {
  const login = state.login[platform]
  const active = Boolean(login && login.status !== 'closed')
  const captureTone = login?.capture_status === 'connected' ? 'on' : ''
  const transportLabel = login?.transport === 'api' ? '官方 API 会话' : login?.transport === 'direct_ws' ? '直连 WebSocket 会话' : login?.transport === 'accs_ws' ? 'ACCS H5 通道会话' : '浏览器会话'
  const common = `<div class="login-state"><span class="status-dot ${login?.status === 'logged_in_candidate' ? 'on' : ''}"></span><strong>${login ? humanStatus(login.status, loginStatusLabels, '登录状态') : '尚未登录'}</strong><span class="muted">${login ? `${transportLabel}已创建` : '请选择接入方式'}</span></div><div class="capture-state"><span class="status-dot ${captureTone}"></span><strong>${humanStatus(login?.capture_status, captureStatusLabels, '未监听')}</strong>${login?.events_seen ? `<span class="muted">已接收 ${login.events_seen} 条消息</span>` : ''}</div>${login?.last_decision_status ? `<p class="muted decision-status">${humanStatus(login.last_decision_status, decisionStatusLabels, '决策状态已更新')}</p>` : ''}${login?.last_decision_preview ? `<div class="decision-preview"><span>最近一条建议</span><p>${escapeHtml(login.last_decision_preview)}</p></div>` : ''}${login?.capture_error ? `<p class="capture-error">${escapeHtml(login.capture_error)}</p>` : ''}`
  if (platform === 'qianniu') return renderQianniuCard(name, code, description, login, active, common)
  return `<div class="panel platform-card"><div class="platform-head"><div class="platform-logo ${platform}">${code}</div><div><h3>${name}</h3><span class="muted">${description}</span></div></div>${common}<div class="form-row"><button class="button primary" data-login-start="${platform}" data-transport="browser">${active ? '刷新状态' : '打开登录窗口'}</button>${active && login ? `<button class="button secondary" data-login-connect="${platform}" ${login.capture_status === 'connected' || login.capture_status === 'connecting' ? 'disabled' : ''}>${login.capture_status === 'connected' ? '监听中' : '开始监听消息'}</button><button class="button ghost" data-login-close="${platform}">关闭</button>` : ''}</div></div>`
}

function renderQianniuCard(
  name: string,
  code: string,
  description: string,
  login: LoginStatus | undefined,
  active: boolean,
  common: string,
): string {
  const openApi = state.qianniuOpenApi
  const oauthState = openApi?.authorized ? '已授权' : openApi?.configured ? '待授权' : '未配置'
  const oauthTone = openApi?.authorized ? 'pill-green' : openApi?.configured ? 'pill-amber' : 'pill-red'
  const browserButton = active ? '' : `<button class="button secondary" data-login-start="qianniu" data-transport="browser">打开工作台</button>`
  const directButton = active ? '' : `<button class="button secondary" data-login-start="qianniu" data-transport="direct_ws">实验直连 WebSocket</button>`
  const accsButton = active ? '' : `<button class="button secondary" data-login-start="qianniu" data-transport="accs_ws">连接 ACCS H5 通道</button>`
  const apiButton = openApi?.authorized && !active ? `<button class="button primary" data-qianniu-api-connect>启动官方 API</button>` : ''
  const oauthButton = `<button class="button ghost" data-qianniu-oauth ${openApi?.configured ? '' : 'disabled'}>${openApi?.authorized ? '重新授权' : openApi?.configured ? '前往 OAuth 授权' : '需先配置 OAuth'}</button>`
  const captureAction = login?.capture_status === 'connected'
    ? '监听中'
    : login?.capture_status === 'connecting'
      ? '自动连接中'
      : login?.capture_status === 'waiting_for_login'
        ? '手动重试'
        : '重新连接'
  const activeActions = active && login ? `<div class="form-row"><button class="button secondary" data-login-connect="qianniu" ${login.capture_status === 'connected' || login.capture_status === 'connecting' ? 'disabled' : ''}>${captureAction}</button><span class="muted">登录成功后会自动验证并监听；此按钮仅用于立即重试。</span><button class="button ghost" data-login-close="qianniu">关闭</button></div>` : ''
  const diagnostics = { ...(login?.browser_ws_diagnostics ?? {}), ...(login?.capture_diagnostics ?? {}) }
  const diagnosticsText = diagnostics
    ? Object.entries(diagnostics)
        .filter(([, value]) => value !== null && value !== undefined)
        .map(([key, value]) => `${key}: ${String(value)}`)
        .join('，')
    : ''
  const diagnosticsView = diagnosticsText ? `<p class="muted capture-diagnostics">连接诊断：${escapeHtml(diagnosticsText)}</p>` : ''
  return `<div class="panel platform-card"><div class="platform-head"><div class="platform-logo qianniu">${code}</div><div><h3>${name}</h3><span class="muted">${description}</span></div></div>${common}${diagnosticsView}<div class="access-methods"><article class="access-method"><div class="access-method-head"><div><strong>官方 OAuth / API</strong><span>读取官方消息和订单事实</span></div><span class="pill ${oauthTone}">${oauthState}</span></div><p class="muted">适合稳定部署；需要在服务端配置 AppKey、AppSecret 和回调地址。</p><div class="form-row">${apiButton}${oauthButton}</div></article><article class="access-method"><div class="access-method-head"><div><strong>浏览器工作台登录</strong><span>不需要 OAuth</span></div><span class="pill pill-blue">可用</span></div><p class="muted">打开可见的千牛工作台；登录成功后，系统会自动验证会话并启动消息监听。</p><div class="form-row">${browserButton}</div></article><article class="access-method"><div class="access-method-head"><div><strong>实验直连 WebSocket</strong><span>复用浏览器登录态，不依赖 DOM</span></div><span class="pill pill-amber">实验中</span></div><p class="muted">直接连接千牛 IM 长连接并解析消息帧；启动后会自动等待有效登录态，成功后自动监听。</p><div class="form-row">${directButton}</div></article><article class="access-method"><div class="access-method-head"><div><strong>ACCS H5 通道</strong><span>诊断新版工作台的第二条长连接</span></div><span class="pill pill-amber">诊断中</span></div><p class="muted">连接 ws-msgacs.m.taobao.com 的 ACCS H5 网关，验证消息盒子业务是否走该通道；通常与直连 WebSocket 配合用于双通道对照。</p><div class="form-row">${accsButton}</div></article></div>${activeActions}</div>`
}

function renderPlatforms(): string {
  return `<div class="platform-banner"><div><span class="eyebrow">平台接入</span><h2>选择适合你的接入方式</h2><p>千牛同时支持官方 OAuth/API 和浏览器工作台登录。前者适合稳定部署与订单事实查询，后者不需要 OAuth，适合先验证消息链路。消息进入后统一走事件归一化、上下文更新和 AI 决策链路。</p></div><span class="pill pill-amber">两种方式可选</span></div><div class="platform-grid">${renderPlatformCard('pdd', '拼多多商家版', '拼多', '支持登录后监听消息、买家和订单字段')}${renderPlatformCard('qianniu', '千牛', '千牛', '官方 API 与浏览器工作台均可接入')}</div><div class="panel capture-note"><div class="panel-head compact"><div><span class="eyebrow">事件链路</span><h3>消息进入系统后的处理</h3></div></div><p class="muted">平台消息 → 事件归一化 → 会话上下文 → 订单事实查询 → 知识检索 → 决策建议。浏览器方式只负责消息监听；官方 API 方式还可查询订单事实。图片和无法自动确认的订单会以人工提示呈现，不会自动发送回复。</p></div></div>`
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
  return `<div class="decision-layout"><div class="panel"><div class="panel-head"><div><span class="eyebrow">决策运行时</span><h3>输入客户问题</h3></div><span class="pill pill-blue">本地证据链${state.llm?.enabled ? ' + 模型' : ''}</span></div><div class="form-grid"><label>平台<select id="decision-platform"><option value="manual" ${platform === 'manual' ? 'selected' : ''}>手动输入</option><option value="pdd" ${platform === 'pdd' ? 'selected' : ''}>拼多多商家版</option><option value="qianniu" ${platform === 'qianniu' ? 'selected' : ''}>千牛</option></select></label><label>内部会话标识<input id="decision-conversation" placeholder="留空则使用当前会话" value="${escapeHtml(conversation)}" /></label><label>内部订单标识<input id="decision-order" placeholder="由系统接入层提供" value="${escapeHtml(order)}" /></label><label>内部商品标识<input id="decision-product" placeholder="可选" value="${escapeHtml(product)}" /></label><label>回复版本数量<select id="decision-reply-count">${[1, 2, 3, 4, 5].map((count) => `<option value="${count}" ${((input?.reply_count ?? 1) === count) ? 'selected' : ''}>${count} 个版本</option>`).join('')}</select></label></div><div class="message-field"><span>客户消息</span><div id="decision-message" class="textarea rich-input" contenteditable="true" role="textbox" aria-multiline="true" data-placeholder="输入文字，或直接粘贴图片…">${escapeHtml(message)}</div><input id="decision-image" class="visually-hidden" type="file" accept="image/*" />${attachmentView}<small class="input-hint">可直接输入或粘贴文字，也可以把聊天截图粘贴到这里</small></div><div class="form-row"><button class="button primary" data-decision-submit ${state.decisionStatus === 'loading' ? 'disabled' : ''}>${state.decisionStatus === 'loading' ? '正在分析…' : '生成建议'}</button><span class="muted">可一次生成 1–5 个表达版本，图片会作为决策上下文</span></div></div><div class="panel result-panel"><div class="panel-head"><div><span class="eyebrow">输出</span><h3>决策结果</h3></div>${result ? `<span class="pill ${result.decision === 'present' ? 'pill-green' : 'pill-amber'}">${result.decision === 'present' ? '可直接呈现' : result.decision === 'ask' ? '需要补充内部信息' : '转人工'}</span>` : state.decisionStatus === 'loading' ? '<span class="pill pill-blue">分析中</span>' : ''}</div>${output}</div>${result ? renderDecisionFeedback() : ""}</div>`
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
  if (state.page === 'knowledge') return renderKnowledge()
  if (state.page === 'platforms') return renderPlatforms()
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
  document.querySelector<HTMLButtonElement>('[data-qianniu-oauth]')?.addEventListener('click', async () => {
    try {
      const authorization = await api.qianniuOAuthAuthorize()
      window.location.assign(authorization.authorize_url)
    } catch (error) { setNotice(error instanceof Error ? error.message : 'OAuth 授权入口启动失败', 'error') }
  })
  document.querySelector<HTMLButtonElement>('[data-qianniu-api-connect]')?.addEventListener('click', async () => {
    try {
      state.login.qianniu = await api.qianniuApiConnect()
      state.qianniuOpenApi = await api.qianniuOpenApiStatus()
      setNotice('千牛官方 API 消息监听已启动。', 'success')
      render()
    } catch (error) { setNotice(error instanceof Error ? error.message : '官方 API 连接启动失败', 'error') }
  })
  document.querySelectorAll<HTMLButtonElement>('[data-login-start]').forEach((button) => button.addEventListener('click', async () => {
    const platform = button.dataset.loginStart!
    try {
      const existing = state.login[platform]
      const transport = button.dataset.transport ?? 'browser'
      const stale = !existing?.login_id || ['not_found', 'error', 'closed'].includes(existing.status) || (existing.transport && existing.transport !== transport)
      state.login[platform] = stale
        ? await api.loginStart(platform, transport)
        : await api.loginStatus(platform, existing.login_id)
      setNotice(`${platformLabels[platform]} 登录窗口已打开，请在浏览器中完成登录。`, 'success')
      render()
    } catch (error) { setNotice(error instanceof Error ? error.message : '登录窗口启动失败', 'error') }
  }))
  document.querySelectorAll<HTMLButtonElement>('[data-login-connect]').forEach((button) => button.addEventListener('click', async () => {
    const platform = button.dataset.loginConnect!
    const login = state.login[platform]
    if (!login) return
    try { state.login[platform] = await api.loginConnect(platform, login.login_id); setNotice(`${platformLabels[platform]} 已开始连接消息监听。`, 'success'); render() } catch (error) { setNotice(error instanceof Error ? error.message : '消息监听启动失败', 'error') }
  }))
  document.querySelectorAll<HTMLButtonElement>('[data-login-close]').forEach((button) => button.addEventListener('click', async () => {
    const platform = button.dataset.loginClose!
    const login = state.login[platform]
    if (!login) return
    try {
      await api.loginClose(platform, login.login_id)
      state.login[platform] = undefined
      setNotice(`${platformLabels[platform]} 登录会话已关闭，登录态仍保存在本地浏览器 Profile。`, 'info')
      render()
    } catch (error) { setNotice(error instanceof Error ? error.message : '登录会话关闭失败', 'error') }
  }))
  document.querySelector<HTMLButtonElement>('[data-refresh-knowledge]')?.addEventListener('click', async () => { state.knowledge = (await api.knowledge()).items; render() })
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

const oauthResult = new URLSearchParams(window.location.search).get('qianniu_oauth')
if (oauthResult) window.history.replaceState({}, document.title, window.location.pathname)
await loadOverview()
if (oauthResult === 'success') {
  try {
    state.login.qianniu = await api.qianniuApiConnect()
    state.qianniuOpenApi = await api.qianniuOpenApiStatus()
    setNotice('千牛 OAuth 授权成功，官方 API 消息监听已启动。', 'success')
  } catch (error) {
    setNotice(error instanceof Error ? error.message : 'OAuth 成功，但官方 API 连接启动失败', 'error')
  }
}
startLoginPolling()
render()
