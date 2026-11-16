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
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_reply_empathy_v1", tenant_id="default", domain="customer_service",
            kind="style_guide", title="售后回复要先安抚并承担责任",
            trigger="售后问题 质量 做工 破损 瑕疵 划痕 掉漆 客户不满",
            content="客户反馈商品问题时，先使用自然的道歉和称呼表达关怀，再明确说明这是商家需要负责的问题；避免只复述问题或直接下处理结论。",
            notes="来源：人工复盘截图。目标是让回复有人情味，但不虚构事实。",
            constraints=["不得使用冷冰冰的内部术语", "不得出现‘这个问题我们认’‘我们收到了’‘面子工程’等内部口吻", "不得把未核实的责任或结果说成已确认"],
            risk_flags=[], status="published", source_key="builtin:reply-empathy-v1", created_at=now,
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
        ),
        KnowledgeUnit(
            knowledge_id="kn_builtin_reply_prohibitions_v1", tenant_id="default", domain="customer_service",
            kind="prohibition", title="避免机械和无依据的售后话术",
            trigger="回复草稿 多版本 客服话术",
            content="禁止只说‘这个不影响使用’‘给您处理一下’等缺少事实、责任和下一步的空泛表达；禁止为了显得客气而承诺已补偿、已安排或确定不影响使用。每个回复版本可以改变语气，但事实、变量和风险边界必须一致。",
            notes="用于多版本生成的共同约束。",
            constraints=["不同版本只改变表达，不改变事实", "不要输出内部处理说明"],
            risk_flags=["high_risk_claim"], status="published", source_key="builtin:reply-prohibitions-v1", created_at=now,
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
            published = unit.model_copy(update={"status": "published", "version": unit.version + 1})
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
