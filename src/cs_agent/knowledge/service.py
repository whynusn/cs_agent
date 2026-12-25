"""Knowledge import and conversational change proposal services."""

from __future__ import annotations

import logging
import re
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.core.logging import log_event
from cs_agent.schemas import KnowledgeChangeRequest, KnowledgeChangeResponse, KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)


def seed_reply_style_knowledge(store: SQLiteStore) -> None:
    """Install the reviewed reply style from the current multi-draft feedback."""
    now = datetime.now(UTC)
    units = [
        KnowledgeUnit(
            knowledge_id="kn_builtin_workmanship_reply_v1", tenant_id="default", domain="customer_service",
            kind="template", title="做工不精细-直接安抚补偿",
            trigger="做工不精细 做工粗糙 面子工程 表面处理 出厂瑕疵",
            content="实在是很不好意思亲亲，出厂的时候确实没有做好，是我们的问题。您放心，这个不影响使用的，这边给您申请补偿XX元，您看可以吗？",
            notes="人工确认的优质回复风格：短句、口语化、先道歉并承担责任，再给出不影响使用和补偿方案。仅在图片或上下文足以确认属于轻微外观问题时使用。",
            variables=["XX元"],
            constraints=["补偿金额必须替换为真实授权金额", "图片或文字只描述做工/表面不精细且未显示结构损坏时，可按轻微外观问题使用‘不影响使用’", "先区分聊天截图和商品细节图；聊天截图中没有商品细节时，可请客户补充商品细节照片", "不要索要客户再次发送聊天截图", "不要扩写成书面化解释"],
            risk_flags=["requires_verified_slot"], status="published", source_key="builtin:workmanship-reply-v1", created_at=now,
            application_mode="contextual", template_mode="slot_fill", intent="damage_minor",
            layer="builtin_fallback", priority=25,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_reply_empathy_v1", tenant_id="default", domain="customer_service",
            kind="style_guide", title="售后回复要先安抚并承担责任",
            trigger="售后问题 质量 做工 破损 瑕疵 划痕 掉漆 客户不满",
            content="客户反馈商品问题时，先使用自然的道歉和称呼表达关怀，再明确说明这是商家需要负责的问题；避免只复述问题或直接下处理结论。",
            notes="来源：人工复盘截图。目标是让回复有人情味，但不虚构事实。",
            constraints=["不得使用冷冰冰的内部术语", "不得出现‘这个问题我们认’‘我们收到了’‘面子工程’等内部口吻", "不得把未核实的责任或结果说成已确认"],
            risk_flags=[], status="published", source_key="builtin:reply-empathy-v1", created_at=now,
            application_mode="always_on", intent="general", layer="builtin_fallback", priority=40,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_reply_structure_v1", tenant_id="default", domain="customer_service",
            kind="template", title="售后问题的同理心回复结构",
            trigger="售后问题 客户投诉 商品问题",
            content="实在是很不好意思亲亲，{问题确认或责任说明}，这是我们的问题。{仅在事实已确认时填写影响或处理结论}，这边可以为您申请补偿{已授权金额}元，您看这样处理可以吗？",
            notes="推荐结构：道歉/称呼 → 责任说明 → 已核实的影响或结论 → 具体补偿或处理动作 → 征询客户确认。变量必须由人工或系统事实填充。",
            variables=["问题确认或责任说明", "已授权金额"],
            constraints=["补偿金额必须替换为真实授权金额", "未确认是否影响使用时不得承诺不影响使用", "未执行的动作只能说申请或核实后处理"],
            risk_flags=["requires_verified_slot", "action_evidence_required"], status="published", source_key="builtin:reply-structure-v1", created_at=now,
            application_mode="contextual", template_mode="slot_fill", intent="compensation_negotiation",
            layer="builtin_fallback", priority=20,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_reply_prohibitions_v1", tenant_id="default", domain="customer_service",
            kind="prohibition", title="避免机械和无依据的售后话术",
            trigger="回复草稿 多版本 客服话术",
            content="禁止只说‘这个不影响使用’‘给您处理一下’等缺少事实、责任和下一步的空泛表达；禁止为了显得客气而承诺已补偿、已安排或确定不影响使用。每个回复版本可以改变语气，但事实、变量和风险边界必须一致。",
            notes="用于多版本生成的共同约束。",
            constraints=["不同版本只改变表达，不改变事实", "不要输出内部处理说明"],
            risk_flags=[], status="published", source_key="builtin:reply-prohibitions-v1", created_at=now,
            application_mode="always_on", intent="general", layer="platform_guardrail", priority=95,
        ),
    ]
    for unit in units:
        store.add_knowledge(unit)


def seed_service_sop_knowledge(store: SQLiteStore) -> None:
    """Install general, non-fabricated service SOPs for common customer intents.

    These are conversation guardrails, not shop-specific policy commitments:
    every operational promise must be backed by a verified order/logistics fact
    or an authorized manual decision.  Shops can override them with published
    knowledge units carrying a higher version or distinct source_key.
    """

    now = datetime.now(UTC)
    common = {
        "tenant_id": "default",
        "domain": "customer_service",
        "status": "published",
        "created_at": now,
        "application_mode": "contextual",
        "layer": "builtin_fallback",
        "priority": 30,
    }
    units = [
        KnowledgeUnit(
            knowledge_id="kn_builtin_sop_logistics_delay_v1",
            kind="procedure",
            title="物流催单与时效说明",
            trigger="催单 发货时间 物流时效 什么时候发货 什么时候到 中转停滞 没收到",
            content="先核实会话中真实的订单与物流快照（发货状态、承运商、运单节点），仅引用已确认的节点；若快照缺失或已过期，说明需要核实后再回复，不承诺具体送达日期或已安排加急。",
            notes="通用 SOP：不得把历史对话中的旧时效当成当前承诺；需要加急、拦截或补发时转人工核实。",
            constraints=["不得承诺未确认的发货或送达时间", "不得声称已联系快递或已加急", "物流快照超过 TTL 时提示人工复核"],
            risk_flags=["requires_verified_slot", "action_evidence_required"],
            source_key="builtin:sop-logistics-delay-v1",
            **common,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_sop_return_refund_v1",
            kind="procedure",
            title="退货退款与换货处理流程",
            trigger="退货 退款 换货 退换货 不想要了 拒收 售后退",
            content="先确认客户诉求是退货、退款还是换货，并核对订单状态与售后规则适用范围；未核实的运费承担、退款到账时间和上门取件安排不得承诺，需由人工按店铺授权规则确认后回复。",
            notes="通用 SOP：涉及金额、运费、取件与到账时效时必须走人工授权或已发布店铺规则。",
            constraints=["不得承诺未授权的退款金额或运费承担", "不得声称已发起退货或已退款", "不得索要订单号，系统内部关联"],
            risk_flags=["requires_verified_slot", "action_evidence_required"],
            source_key="builtin:sop-return-refund-v1",
            **common,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_sop_invoice_v1",
            kind="procedure",
            title="发票开具咨询",
            trigger="发票 开票 专票 普票 税号 报销凭证 电子发票",
            content="说明发票类型、抬头与税号需按店铺实际开票规则核对，告知客户以订单页面可申请的入口或人工核实结果为准；不要承诺具体开具日期、不要索取未在平台留存的敏感信息。",
            notes="通用 SOP：税号、抬头和开票时效因主体与店铺而异，必须由店铺已发布规则或人工确认。",
            constraints=["不得承诺具体开票日期", "不得在对话中收集未经授权的身份证或完整税号", "不得声称已开具发票"],
            risk_flags=["requires_verified_slot", "action_evidence_required"],
            source_key="builtin:sop-invoice-v1",
            **common,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_sop_gift_v1",
            kind="procedure",
            title="赠品漏发与补发核实",
            trigger="赠品 赠送 没送 少送 小样 礼品 赠品没收到",
            content="先核对活动规则与订单明细中是否包含该赠品及发放条件，再按已确认结果说明；未核实前不承诺补发，也不把活动赠品与商品漏发混为一谈。",
            notes="通用 SOP：赠品是否随单、是否满足门槛、是否分批发货均需事实支撑。",
            constraints=["不得承诺未核实的补发", "不得把赠品等同于主商品漏发", "未执行补发不得说已安排"],
            risk_flags=["action_evidence_required"],
            source_key="builtin:sop-gift-v1",
            **common,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_sop_installation_v1",
            kind="procedure",
            title="安装与组装指导",
            trigger="安装 组装 装不上 上门安装 安装师傅 说明书 固定螺丝",
            content="先确认客户是缺少步骤、缺少配件还是预约上门服务；可按已发布说明书内容提供通用步骤提示，涉及上门师傅排期、收费与改装安全时必须以人工确认为准，不提供超出说明的安全承诺。",
            notes="通用 SOP：涉及电路、承重、燃气等安装风险时建议停止自行操作并转人工。",
            constraints=["不得承诺免费上门或具体上门时间", "不得指导客户进行存在安全隐患的改装", "缺少配件时先走少件核实流程"],
            risk_flags=["action_evidence_required"],
            source_key="builtin:sop-installation-v1",
            **common,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_sop_missing_parts_v1",
            kind="procedure",
            title="配件少发与漏发核实",
            trigger="少件 缺件 配件 五金 螺丝 漏发 少发 说明书",
            content="请客户说明缺少的配件名称和数量，并核对订单清单及发货记录；核实后再按授权方案处理补发，未核实前不得认定责任或承诺补发时效。",
            notes="通用 SOP：与赠品、物流未签收场景区分处理。",
            constraints=["不得未核实即承诺补发", "不得要求客户额外提供订单号", "补发未执行不得称已安排"],
            risk_flags=["action_evidence_required"],
            source_key="builtin:sop-missing-parts-v1",
            **common,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_sop_color_size_v1",
            kind="policy",
            title="色差与尺寸规格咨询",
            trigger="色差 颜色不一样 尺寸 尺码 规格 型号 面料 材质",
            content="先核对商品页标注的规格、尺寸表与材质说明；如涉及明显色差或尺寸不符，需结合客户图片与订单事实判断，不把未核实的显示差异直接定性为质量问题，也不代替客户选择尺码。",
            notes="通用 SOP：屏幕显示、拍摄光线与批次差异不能作为绝对承诺依据。",
            constraints=["不得承诺未核实的‘与图片完全一致’", "不得在未看图时判断商品是否存在质量缺陷", "尺码建议只引用商品页规格"],
            risk_flags=[],
            source_key="builtin:sop-color-size-v1",
            **common,
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_sop_compensation_v1",
            kind="policy",
            title="补偿金额授权边界",
            trigger="补偿 赔付 金额 优惠券 赔偿 补偿方案",
            content="补偿只能在店铺已发布授权范围或人工填写的真实金额内表达；草稿中保留授权占位时必须标记需人工确认，不得把拟申请金额说成已补偿或已到账。",
            notes="通用 SOP：与做工瑕疵回复模板配套使用，防止多版本生成时擅自改金额。",
            constraints=["所有金额必须由授权事实替换", "不得声称已打款或已发放优惠券", "不同版本草稿的事实和金额必须一致"],
            risk_flags=["requires_verified_slot", "action_evidence_required"],
            source_key="builtin:sop-compensation-v1",
            **common,
        ),
    ]
    for unit in units:
        store.add_knowledge(unit)


class KnowledgeService:
    """Manage imported knowledge and simple conversational ChangeSets."""

    def __init__(self, store: SQLiteStore) -> None:
        self.store = store

    def handle_change(self, request: KnowledgeChangeRequest) -> KnowledgeChangeResponse:
        """Interpret a small deterministic command set until an LLM provider is attached."""

        instruction = request.instruction.strip()
        if any(token in instruction for token in ("确认发布", "发布这条", "确认更新")):
            knowledge_id = self._find_id(instruction)
            if knowledge_id is None:
                return KnowledgeChangeResponse(
                    operation="publish",
                    status="needs_clarification",
                    message="请提供要发布的 knowledge_id，或在对话中引用上一条变更预览。",
                    questions=["要发布哪一条知识变更？"],
                )
            unit = self.store.get_knowledge(knowledge_id)
            if unit is None:
                return KnowledgeChangeResponse(operation="publish", status="not_found", message="找不到要发布的知识。")
            published = unit.model_copy(update={"status": "published"})
            self.store.add_knowledge(published)
            return KnowledgeChangeResponse(
                operation="publish",
                status="applied",
                message="知识已发布到当前快照。",
                knowledge_ids=[knowledge_id],
            )

        if any(token in instruction for token in ("新增", "添加", "补充")):
            unit = KnowledgeUnit(
                knowledge_id=f"kn_{uuid4().hex[:16]}",
                tenant_id=request.tenant_id,
                domain="customer_service",
                kind="unknown",
                title=instruction[:80],
                trigger="",
                content=instruction,
                notes="由统一交互入口创建，需澄清后发布。",
                risk_flags=["needs_clarification"],
                created_at=datetime.now(UTC),
            )
            unit = self.store.add_knowledge(unit)
            log_event(
                LOGGER,
                logging.INFO,
                "knowledge.changeset.drafted",
                knowledge_id=unit.knowledge_id,
                tenant_id=request.tenant_id,
            )
            return KnowledgeChangeResponse(
                operation="create",
                status="preview",
                message="已生成知识草稿。请补充适用范围、触发条件和例外，然后回复“确认发布 <knowledge_id>”。",
                change_set_id=f"cs_{uuid4().hex[:16]}",
                knowledge_ids=[unit.knowledge_id],
                questions=["适用于哪些店铺、商品、渠道或时间范围？", "是否有例外或禁止表达？"],
                diff={"created": unit.model_dump(mode="json")},
            )

        if any(token in instruction for token in ("现在", "什么规则", "如何处理", "怎么处理")):
            return KnowledgeChangeResponse(
                operation="query",
                status="preview",
                message="查询请求已接收；请将当前问题提交到 /v1/context/decision 获取带证据的决策上下文。",
            )

        return KnowledgeChangeResponse(
            operation="clarify",
            status="needs_clarification",
            message="请说明这是查询、增加、修改、废弃还是发布知识。",
            questions=["你希望系统查询知识，还是生成一条知识变更？"],
        )

    @staticmethod
    def _find_id(instruction: str) -> str | None:
        """Extract a stable knowledge ID from a conversational confirmation."""

        match = re.search(r"kn_[0-9a-f]{16}", instruction)
        return match.group(0) if match else None
