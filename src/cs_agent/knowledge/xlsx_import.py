"""Knowledge compiler for non-standard Excel customer-service sources.

Unlike a naive text-mover, this compiler distinguishes *what a row actually is*:

- Global rules (tone/format, bottom-line order, amount authority, blacklisted
  phrases) become ``always_on`` policies/style/prohibitions that never rely on
  BM25 luck and are never emitted as customer text.
- Scenario playbooks become ``contextual`` ``rule`` units bound to a canonical
  ``intent``: they instruct the model/state machine how to negotiate, not what to
  paste verbatim.
- Fixed customer wording becomes ``template`` units with ``slot_fill`` (or
  ``paraphrase`` for science explainers), carrying ``template_mode``, slot
  occurrence maps and risk flags.
- Authoring / operating meta-notes ("执行流程①~⑦", "使用方式") become
  ``reference_only`` ``procedure`` units excluded from runtime retrieval.

Source keys are stable per source row (not per full text hash), so editing a row
in Excel updates the same knowledge unit's version instead of creating duplicates.
"""

from __future__ import annotations

import hashlib
import re
from collections import Counter
from datetime import UTC, datetime
from typing import Any, BinaryIO

import openpyxl

from cs_agent.schemas import KnowledgeKind, KnowledgeUnit, SourceRef

_VARIABLE_PATTERN = re.compile(r"XX(?:市|县|元|路|线)?|\{\{[^}]+\}\}")
_LADDER_PATTERN = re.compile(r"(\d+(?:\.\d+)?)(?:\s*→\s*(\d+(?:\.\d+)?))+")


def _parse_ladder(text: str) -> list[int]:
    numbers = re.findall(r"\d+(?:\.\d+)?", text)
    if "→" not in text or len(numbers) < 3:
        return []
    values = [int(float(item)) for item in numbers]
    # Filter out non-ladder leading numbers when a range appears nearby; keep
    # the contiguous ascending chain starting at the smallest value.
    start = values.index(min(values))
    chain: list[int] = []
    for value in values[start:]:
        if not chain or value >= chain[-1]:
            chain.append(value)
    return chain if len(chain) >= 3 else []


def _parse_amount_bands(content: str) -> tuple[list[dict[str, Any]], dict[str, list[int]]]:
    bands: list[dict[str, Any]] = []
    intent_bands: dict[str, list[int]] = {}
    mapping = {
        "划痕": ("damage_minor", "小划痕/掉漆"),
        "配件": ("missing_parts", "配件缺失"),
        "起皮": ("surface_peeling", "局部起皮"),
        "凹坑": ("damage_severe", "凹坑/材质不符"),
        "材质": ("material_dispute", "材质不符"),
        "严重": ("severe_dispute", "严重纠纷"),
    }
    for segment in re.split(r"[；;]", content):
        segment = segment.strip()
        if not segment:
            continue
        match = re.search(r"(\d+)\s*[-~～至到]\s*(\d+)\s*元", segment)
        ceiling = re.search(r"最高\s*(\d+)\s*元", segment)
        label = re.split(r"\s+\d+", segment, maxsplit=1)[0].strip()
        if match:
            lo, hi = int(match.group(1)), int(match.group(2))
            bands.append({"label": label or segment, "min": lo, "max": hi})
            for key, (intent, _label) in mapping.items():
                if key in segment:
                    intent_bands[intent] = [lo, hi]
                    if key == "材质":
                        intent_bands["damage_severe"] = [lo, hi]
        elif ceiling:
            value = int(ceiling.group(1))
            bands.append({"label": label or segment, "max": value})
            intent_bands["severe_dispute"] = [value, value]
    return bands, intent_bands


def _risk_flags_for_template(content: str, scene: str) -> list[str]:
    flags: list[str] = []
    if "XX" in content or "{{" in content:
        flags.append("requires_verified_slot")
    # Action claims that assert an action is done/started or will be dispatched.
    if any(
        token in content
        for token in (
            "联系物流查询", "马上给您补发", "给您补发", "帮您补发", "已经帮您申请",
            "帮您申请到", "已联系", "已经申请", "补发单号出来",
        )
    ):
        flags.append("action_evidence_required")
    # High-liability absolute claims on platform complaints or material identity.
    if any(token in content for token in ("甲醛超标", "页面描述和实物是一致的", "完全无味")):
        flags.append("high_risk_claim")
    return flags


def _slot_map(content: str) -> list[dict[str, Any]]:
    slots: list[dict[str, Any]] = []
    counters: dict[str, int] = {}
    for match in _VARIABLE_PATTERN.finditer(content):
        token = match.group(0)
        counters[token] = counters.get(token, 0) + 1
        occurrence = counters[token]
        if token == "XX元":
            meaning = "已授权补偿金额（由客服填写真实数字）"
            key = "compensation_amount"
        elif token == "XX市":
            meanings = {
                1: "当前中转站点城市（按真实路线节点，未经核实不填精确位置）",
                2: "下一站到达城市（按真实路线节点填写）",
                3: "再下一站中转城市（按真实路线节点填写）",
            }
            meaning = meanings.get(occurrence, f"路线中转城市第{occurrence}处")
            key = f"route_city_{occurrence}"
        elif token == "XX县":
            meaning = "目的县域卸车站点（按真实物流线路填写）"
            key = "destination_county"
        else:
            meaning = f"待核实占位槽位 {token}"
            key = f"slot_{occurrence}"
        slots.append({"token": token, "occurrence": occurrence, "meaning": meaning, "param_key": key})
    return slots


def _split_step_content(content: str) -> tuple[str, str]:
    """Split ``<internal tactic> 亲亲 <customer text>`` into instruction + template."""

    index = content.find("亲亲")
    if index <= 0:
        return "", content.strip()
    instruction = content[:index].strip(" ，,。：:")
    template = content[index:].strip()
    return instruction, template


def _scene_intent(block: str, scene: str, trigger: str, content: str) -> str:
    text = f"{scene} {trigger} {content}"
    explicit = {
        "产品与身份": "product_identity",
        "话术格式": "general",
        "底线原则": "compensation_negotiation",
        "补偿金额权限": "compensation_negotiation",
        "黑名单话术": "general",
        "物流时效": "logistics_delay",
        "轻度运输破损": "damage_minor",
        "重度运输破损": "damage_severe",
        "材质争议（高危）": "material_dispute",
        "材质争议": "material_dispute",
        "实木天然特性": "natural_traits",
        "运费 / 送装费": "shipping_fee",
        "运费/送装费": "shipping_fee",
        "客户情绪激动": "emotion_complaint",
        "配件 / 五金": "missing_parts",
        "配件/五金": "missing_parts",
        "超期订单 / 逾期发货": "logistics_delay",
        "超期订单/逾期发货": "logistics_delay",
        "方案梯度": "compensation_negotiation",
        "物流时效-标准版": "logistics_delay",
        "物流时效-催单版": "logistics_delay",
        "物流时效-中转版": "logistics_delay",
        "轻度破损-修复安抚": "damage_minor",
        "重度破损-双方案": "damage_severe",
        "材质争议-温和让步": "material_dispute",
        "材质争议-底线版": "material_dispute",
        "天然特性-结疤色差": "natural_traits",
        "天然特性-气味": "natural_traits",
        "运费送装-报价": "shipping_fee",
        "运费送装-村镇超区": "shipping_fee",
        "配件五金-补发": "missing_parts",
        "客户情绪-兜底": "emotion_complaint",
        "产品功能-USB充电": "product_function",
        "产品结构-内部木方": "product_structure",
        "不私自承诺补偿金额": "compensation_negotiation",
        "不承诺平台规则以外服务": "general",
        "不编造物流位置和发货信息": "logistics_delay",
        "不使用易被判虚假宣传的话术": "material_dispute",
        "不与客户对线吵架": "emotion_complaint",
        "不提前抛出退货": "return_refund",
        "第一步：小额试探": "compensation_negotiation",
        "第二步：加档补偿": "compensation_negotiation",
        "第三步：给到上限": "compensation_negotiation",
        "第四步：兜底退货（最后方案）": "return_refund",
        "谈判节奏": "return_refund",
        "金额分档参考": "compensation_negotiation",
        "运输磕碰科普": "damage_minor",
        "板材工艺科普": "material_dispute",
        "实木特性科普": "natural_traits",
        "气味科普": "natural_traits",
        "一有问题就说退货（严禁）": "return_refund",
    }
    if scene in explicit:
        return explicit[scene]
    for prefix, intent in (
        ("物流时效", "logistics_delay"),
        ("轻度破损", "damage_minor"),
        ("重度破损", "damage_severe"),
        ("材质争议", "material_dispute"),
        ("天然特性", "natural_traits"),
        ("运费", "shipping_fee"),
        ("配件", "missing_parts"),
        ("客户情绪", "emotion_complaint"),
    ):
        if scene.startswith(prefix):
            return intent
    if "物流" in text or "发货" in text or "送到" in text:
        return "logistics_delay"
    if "划痕" in text or "破损" in text or "掉漆" in text:
        return "damage_minor"
    if "配件" in text or "五金" in text:
        return "missing_parts"
    if "材质" in text:
        return "material_dispute"
    return "general"


def _compile_row(
    values: list[str],
    *,
    row_number: int,
    sheet_title: str,
    file_name: str,
    tenant_id: str,
    shop_ids: list[str],
    product_ids: list[str],
) -> KnowledgeUnit:
    sequence, block, scene, trigger, content, notes = values
    title = scene or f"来源记录 {sequence}"
    location = f"{sheet_title}!A{row_number}:F{row_number}"
    source_text = " | ".join(values)
    # Stable per source row so editing a cell versions the same knowledge item.
    source_key = hashlib.sha256(
        f"xlsx-row\n{tenant_id}\n{file_name}\n{location}".encode()
    ).hexdigest()
    source = SourceRef(file_name=file_name, location=location, source_text=source_text)
    now = datetime.now(UTC)

    def build(
        kind: KnowledgeKind,
        *,
        app_mode: str,
        tpl_mode: str = "none",
        intent: str = "general",
        layer: str,
        priority: int,
        compiled_content: str | None = None,
        compiled_trigger: str | None = None,
        constraints: list[str] | None = None,
        risk_flags: list[str] | None = None,
        params: dict[str, Any] | None = None,
        notes_text: str | None = None,
    ) -> KnowledgeUnit:
        final_content = content if compiled_content is None else compiled_content
        merged_params = dict(params or {})
        merged_params.setdefault("source_seq", int(sequence))
        if tpl_mode != "none":
            slots = _slot_map(final_content)
            if slots:
                merged_params["slot_map"] = slots
        merged_constraints = list(constraints or [])
        if notes and not merged_constraints:
            merged_constraints.append(notes)
        variables = sorted(set(_VARIABLE_PATTERN.findall(final_content)))
        return KnowledgeUnit(
            knowledge_id=f"kn_{source_key[:16]}",
            tenant_id=tenant_id,
            domain="customer_service",
            shop_ids=list(shop_ids),
            product_ids=list(product_ids),
            kind=kind,
            title=title,
            trigger=trigger if compiled_trigger is None else compiled_trigger,
            content=final_content,
            notes=notes if notes_text is None else notes_text,
            conditions=[trigger] if trigger and trigger not in {"全场景", "全场景咨询"} else [],
            constraints=merged_constraints,
            variables=variables,
            risk_flags=list(risk_flags or []),
            status="draft",
            source=source,
            source_key=source_key,
            version=1,
            created_at=now,
            application_mode=app_mode,  # type: ignore[arg-type]
            template_mode=tpl_mode,  # type: ignore[arg-type]
            intent=intent,
            layer=layer,
            priority=priority,
            params=merged_params,
        )

    intent = _scene_intent(block, scene, trigger, content)

    # 1. Pure authoring / usage meta-notes: never injected into runtime.
    if block in {"执行流程", "使用方式"} or scene.startswith(("①", "②", "③", "④", "⑤", "⑥", "⑦")):
        return build(
            "procedure",
            app_mode="reference_only",
            layer="reference",
            priority=10,
            intent="",
            constraints=[],
            notes_text=f"元说明（仅管理与审核参考，不直接注入运行时）：{notes}" if notes else "仅管理与审核参考，不直接注入运行时。",
        )

    # 2. Base global rules.
    if block == "基础规则":
        if scene == "话术格式" or "话术格式" in scene:
            return build(
                "style_guide",
                app_mode="always_on",
                layer="style",
                priority=90,
                intent="general",
                compiled_content="全局回复风格：口语化、像真实客服聊天；句子之间用空格隔开；单条控制在200字以内；可适当使用 🙏 🥺 😔 😊 表情；不用书面长句、生硬官方腔或一堆标点。",
                constraints=["句子之间用空格断句", "单条不超过200字", "不用生硬官方腔"],
                params={"max_chars": 200, "separator": " ", "emojis": ["🙏", "🥺", "😔", "😊"]},
            )
        if "底线" in scene:
            return build(
                "policy",
                app_mode="always_on",
                layer="shop_policy",
                priority=85,
                intent="compensation_negotiation",
                compiled_content="售后协商底线：先科普解释说明情况 → 再协商补偿（按授权档位分档递进）→ 只有补偿加到上限、客户仍完全不接受时才可提退货兜底；常规对话严禁主动提退货（客户主动提出退货的除外）。",
                constraints=["退货是最后兜底", "前面步骤不许主动提退货", "先科普再补偿"],
                params={"forbid_early_return": True, "return_unlock_condition": "compensation_exhausted"},
            )
        if "补偿金额" in scene or "金额权限" in scene:
            ladder = _parse_ladder(content) or [25, 50, 100, 200, 300, 500, 600]
            return build(
                "parameter",
                app_mode="always_on",
                layer="shop_policy",
                priority=95,
                intent="compensation_negotiation",
                compiled_content="金额权限边界：AI 只生成客户话术，金额统一写 XX元 占位，由客服填入真实授权金额；补偿参考阶梯为 " + "→".join(str(v) for v in ladder) + " 元，AI 不私自填入具体金额、不自行跳档。",
                constraints=["AI不私自承诺具体金额", "话术金额统一保留XX元占位", "金额由客服按档位把控"],
                risk_flags=["requires_verified_slot"],
                params={"ladder": ladder, "amount_placeholder": "XX元", "ai_may_fill_amount": False},
            )
        if "黑名单" in scene:
            return build(
                "prohibition",
                app_mode="always_on",
                layer="platform_guardrail",
                priority=100,
                intent="general",
                compiled_content="黑名单话术：任何场景禁止对客户说“发货前给您确认过实拍的”；需要说明款式时改用“按您当时选的款式给您安排”。",
                constraints=["任何场景都不许说黑名单原句"],
                params={
                    "forbidden_phrases": ["发货前给您确认过实拍的"],
                    "preferred_alternative": "按您当时选的款式给您安排",
                },
            )
        if "产品" in scene or "主营" in content:
            product_trigger = (
                "主营 产品 发货地 南康 厂家 品牌 身份 卖什么 实木床 床垫 床头柜"
                if "产品" in scene
                else (trigger or "主营 产品 发货地 南康 厂家 身份")
            )
            return build(
                "fact",
                app_mode="contextual",
                layer="shop_policy",
                priority=70,
                intent="product_identity",
                compiled_trigger=product_trigger,
                params={"business_facts": True},
            )

    # 3. Scenario playbook rules (internal instructions to AI, never customer text).
    if block == "售后规则":
        if "方案梯度" in scene:
            return build(
                "policy",
                app_mode="always_on",
                layer="shop_policy",
                priority=80,
                intent="compensation_negotiation",
                compiled_content="方案梯度：补偿按小额试探 → 逐步加档 → 到上限说明最终额度递进；退货版是极端兜底，常规回复不出现，同一轮只发一版给客户。",
                constraints=["同一轮只发一版", "不并列抛退货"],
                params={"forbid_early_return": True},
            )
        scene_params: dict[str, dict[str, Any]] = {
            "logistics_delay": {"eta_hint": "2天左右到（不写精确位置）", "forbid_precise_location": True, "intent_hint": "物流时效"},
            "damage_minor": {"offer_repair": True, "forbid_return": True, "amount_band": [25, 50]},
            "damage_severe": {"offer_repair": False, "forbid_early_return": True, "amount_band": [200, 500]},
            "material_dispute": {"offer_repair": False, "forbid_early_return": True, "amount_band": [200, 500]},
            "natural_traits": {"forbid_absolute_odor_claim": True, "forbid_early_return": True},
            "shipping_fee": {"requires_address_first": True},
            "emotion_complaint": {"final_offer_only": True, "never_offer_return": True},
            "missing_parts": {"reship_first": True, "forbid_return": True, "amount_band": [30, 50]},
        }
        if "超期" in scene or "逾期" in scene:
            params = {
                "eta_hint": "无明确发货时间时用“排单中”表述",
                "forbid_precise_location": True,
                "forbid_eta_fabrication": True,
                "intent_hint": "物流时效",
            }
        else:
            params = dict(scene_params.get(intent, {}))
        constraints = [notes] if notes else []
        return build(
            "rule",
            app_mode="contextual",
            layer="shop_scenario",
            priority=65,
            intent=intent,
            compiled_content=f"场景处理策略（内部给AI的执行指引，不要原样发给客户）：{content}",
            constraints=constraints,
            risk_flags=[],
            params=params,
            notes_text=f"原表备注：{notes}" if notes else "场景内部执行指引，客户话术请选用对应 template。",
        )

    # 4. Customer-facing fixed/semi-fixed templates.
    if block == "话术库":
        extra_params: dict[str, Any] = {"role": "offer"}
        variant = ""
        min_step: int | None = None
        if scene.endswith("-催单版"):
            variant = "urge"
        elif scene.endswith("-中转版"):
            variant = "in_transit"
        elif scene.endswith("-标准版"):
            variant = "standard"
        elif "底线版" in scene or "客户情绪-兜底" in scene:
            min_step = 3
            extra_params["is_final_offer"] = True
        if "气味" in scene:
            variant = "odor"
        elif "结疤色差" in scene:
            variant = "knot_color"
        elif "报价" in scene:
            variant = "quote"
        elif "超区" in scene:
            variant = "remote_area"
        if variant:
            extra_params["variant"] = variant
        if min_step is not None:
            extra_params["min_step"] = min_step
        if intent == "logistics_delay":
            extra_params["template_variant_hint"] = {
                "standard": "客户首次问货到哪/多久到且有路线节点时优先",
                "urge": "客户连续催单、问怎么还没到优先",
                "in_transit": "客户追问现在在哪个城市、需要不透露精确中转城市时优先",
            }.get(variant, "")
        return build(
            "template",
            app_mode="contextual",
            tpl_mode="slot_fill",
            intent=intent,
            layer="shop_template",
            priority=62,
            risk_flags=_risk_flags_for_template(content, scene),
            params=extra_params,
        )

    # 5. Compensation state-machine parameters and step templates.
    if block == "补偿流程":
        if "第一步" in scene or "第二步" in scene or "第三步" in scene or "第四步" in scene:
            instruction, template_text = _split_step_content(content)
            step_match = re.search(r"第([一二三四])步", scene)
            step = {"一": 1, "二": 2, "三": 3, "四": 4}.get(step_match.group(1) if step_match else "一", 1)
            params: dict[str, Any] = {"step": step, "action_instruction": instruction, "amount_placeholder": "XX元"}
            bands = {1: (25, 50), 2: (100, 200), 3: (300, 600)}
            if step in bands:
                params["band_min"], params["band_max"] = bands[step]
            if step == 3:
                params["is_final_offer"] = True
            if step == 4:
                params["return_fallback_only"] = True
                params["requires_return_unlock"] = True
                return build(
                    "template",
                    app_mode="contextual",
                    tpl_mode="slot_fill",
                    intent="return_refund",
                    layer="shop_template",
                    priority=55,
                    compiled_content=template_text,
                    compiled_trigger="补偿到上限客户仍不接受 退货兜底",
                    risk_flags=[],
                    params=params,
                    notes_text=f"退货兜底专用模板：{notes or '仅在补偿加到上限且客户完全不接受时使用'}",
                )
            return build(
                "template",
                app_mode="contextual",
                tpl_mode="slot_fill",
                intent="compensation_negotiation",
                layer="shop_template",
                priority=60,
                compiled_content=template_text,
                compiled_trigger=f"补偿第{step}步 " + trigger,
                risk_flags=_risk_flags_for_template(template_text, scene),
                params=params,
                notes_text=f"内部策略：{instruction}；{notes}" if instruction else notes,
            )
        if "金额分档" in scene:
            bands, intent_bands = _parse_amount_bands(content)
            return build(
                "parameter",
                app_mode="always_on",
                layer="shop_policy",
                priority=85,
                intent="compensation_negotiation",
                compiled_content="金额分档参考（给客服与AI定档参考，话术金额仍写XX元）：" + content,
                constraints=["具体金额由客服确定，话术保留XX元占位"],
                risk_flags=["requires_verified_slot"],
                params={"amount_bands": bands, "intent_bands": intent_bands},
            )
        # 谈判节奏 or generic compensation policy
        return build(
            "policy",
            app_mode="contextual",
            layer="shop_policy",
            priority=64,
            intent="return_refund" if "退货" in trigger else "compensation_negotiation",
            compiled_content=f"补偿协商策略（内部指引）：{content}",
            constraints=[notes] if notes else [],
            params={"customer_may_request_return": True},
        )

    # 6. Science explainers: allow paraphrasing facts, never treat as verbatim offers.
    if block == "科普话术":
        variant = "odor" if ("气味" in scene or "味道" in trigger) else ("knot_color" if "结疤" in scene else "")
        params = {"role": "science"}
        if variant:
            params["variant"] = variant
        return build(
            "template",
            app_mode="contextual",
            tpl_mode="paraphrase",
            intent=intent,
            layer="shop_template",
            priority=61,
            risk_flags=_risk_flags_for_template(content, scene),
            params=params,
        )

    # 7. Prohibitions and blacklists: global guardrails, never customer drafts.
    if block == "禁止行为" or "禁止" in scene or "不说" in scene:
        forbidden_phrases: list[str] = []
        for match in re.findall(r"[“\"]([^”\"]{4,40})[”\"]", f"{scene} {content} {notes}"):
            if "确认过实拍" in match or "发货前" in match:
                forbidden_phrases.append(match)
        params: dict[str, Any] = {}
        if forbidden_phrases:
            params["forbidden_phrases"] = forbidden_phrases
            params["preferred_alternative"] = "按您当时选的款式给您安排"
            compiled = f"黑名单话术：严禁说“{forbidden_phrases[0]}”，替代说法：“{params['preferred_alternative']}”。"
            priority = 99
        elif "金额" in scene:
            compiled = "金额禁令：话术金额统一写 XX元，由客服填入真实数字；AI 不自行加码、不替客服定具体金额。"
            params = {"amount_placeholder": "XX元", "forbid_amount_fabrication": True}
            priority = 92
        elif "退货" in scene or "退货" in content:
            compiled = "退货禁令：常规沟通不主动出现退货/退款方案（客户自己明确提出退货的除外）；退货只在补偿加到上限且实在没办法时兜底。"
            params = {"forbid_proactive_return": True, "allow_return_if_customer_asks": True}
            priority = 93
        elif "物流" in scene or "物流" in content:
            compiled = "物流信息禁令：只能按物流方真实节点转述，不编造已发货、运单号或精确物流位置。"
            params = {"forbid_logistics_fabrication": True}
            priority = 95
        elif "虚假宣传" in scene or "绝对化" in content:
            compiled = "宣传禁令：不使用绝对化描述、不夸大材质或环保效果，避免平台判责话术。"
            params = {"forbid_false_claim": True}
            priority = 95
        elif "对线" in scene or "吵架" in content or "回怼" in content or "回怼" in notes:
            compiled = "情绪禁令：不与客户对线吵架、不阴阳怪气、不回怼，保持话术稳定。"
            params = {"forbid_abusive_tone": True}
            priority = 92
        else:
            compiled = f"禁止行为约束：{content}" + (f"（{notes}）" if notes else "")
            params = {"forbid_extra_service": True}
            priority = 90
        return build(
            "prohibition",
            app_mode="always_on",
            layer="platform_guardrail" if priority >= 95 else "shop_policy",
            priority=priority,
            intent="general",
            compiled_content=compiled,
            risk_flags=[],
            params=params,
        )

    # 8. Generic fallback for unknown blocks/scenes (other workbooks).
    inferred_kind: KnowledgeKind = "template" if ("话术" in block or "话术" in scene) else "rule"
    is_customer_text = inferred_kind == "template" and "亲亲" in content and len(content) >= 15
    if is_customer_text:
        return build(
            "template",
            app_mode="contextual",
            tpl_mode="slot_fill",
            intent=intent,
            layer="shop_template",
            priority=55,
            risk_flags=_risk_flags_for_template(content, scene),
        )
    return build(
        "rule" if block != "基础规则" else "policy",
        app_mode="contextual",
        intent=intent,
        layer="shop_rule",
        priority=50,
        compiled_content=f"{content}" + (f"（注意：{notes}）" if notes else ""),
        risk_flags=["needs_clarification"] if not trigger else [],
        notes_text="按通用规则编译；若为内部指引请审核确认类型。",
    )


def import_workbook(
    file_obj: BinaryIO,
    file_name: str,
    tenant_id: str = "default",
    *,
    shop_id: str | None = None,
    shop_ids: list[str] | None = None,
    product_ids: list[str] | None = None,
) -> list[KnowledgeUnit]:
    """Compile non-empty rows in an Excel sheet into typed, layered knowledge units."""

    resolved_shops = list(dict.fromkeys([*(shop_ids or []), *([shop_id] if shop_id else [])]))
    resolved_products = list(dict.fromkeys(product_ids or []))
    workbook = openpyxl.load_workbook(file_obj, data_only=True, read_only=True)
    units: list[KnowledgeUnit] = []
    for sheet in workbook.worksheets:
        header_row = None
        for row_number, row in enumerate(sheet.iter_rows(values_only=True), start=1):
            values = [str(value).strip() if value is not None else "" for value in row[:6]]
            if len(values) < 6:
                values.extend([""] * (6 - len(values)))
            if values[:2] == ["序号", "板块"]:
                header_row = row_number
                continue
            if header_row is None or not values[0].isdigit():
                continue
            units.append(
                _compile_row(
                    values[:6],
                    row_number=row_number,
                    sheet_title=sheet.title,
                    file_name=file_name,
                    tenant_id=tenant_id,
                    shop_ids=resolved_shops,
                    product_ids=resolved_products,
                )
            )
    return units


def summarize_units(units: list[KnowledgeUnit]) -> tuple[dict[str, int], int]:
    """Return kind counts and the number of runtime units needing review/clarification."""

    counts = Counter(unit.kind for unit in units)
    clarification_count = sum(
        1
        for unit in units
        if unit.application_mode != "reference_only"
        and (unit.kind == "unknown" or "high_risk_claim" in unit.risk_flags or "needs_clarification" in unit.risk_flags)
    )
    return dict(counts), clarification_count
