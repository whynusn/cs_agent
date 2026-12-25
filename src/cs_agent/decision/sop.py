"""Deterministic SOP compensation state machine (session-persisted).

Owns negotiation progression (科普 → 小额试探 → 加档 → 上限 → 退货兜底) and the
permission boundary that the LLM writes ``XX元`` while the human operator owns
actual amounts. Customer-initiated return requests are never legally blocked;
proactive return offers are locked until compensation reaches its ceiling and
the customer still rejects.
"""

from __future__ import annotations

import contextlib
from dataclasses import dataclass, field
from typing import Any

from cs_agent.knowledge.intents import detect_intents

DEFAULT_LADDER = [25, 50, 100, 200, 300, 500, 600]

# Scenario starting bands on the ladder (lower bound lookup).
_SCENARIO_BANDS: dict[str, list[int]] = {
    "damage_minor": [25, 50],
    "missing_parts": [30, 50],
    "damage_severe": [200, 500],
    "material_dispute": [200, 500],
    "natural_traits": [25, 50],
    "emotion_complaint": [100, 200],
    "compensation_negotiation": [25, 50],
}

_NEGOTIABLE_INTENTS = frozenset(_SCENARIO_BANDS)
_REJECT_TOKENS = (
    "太少", "不行", "不同意", "不接受", "再加", "加点", "便宜点", "这点钱",
    "不够", "太少了吧", "还是少", "不愿意", "不想留", "凭什么只",
)
_ACCEPT_TOKENS = ("可以", "行吧", "同意", "好的", "好吧", "就这样", "成交", "能接受")


@dataclass(slots=True)
class SOPDirective:
    """Deterministic instruction bundle passed to prompt and guardrails."""

    intent: str = "general"
    scenario_intent: str = ""
    secondary_intents: list[str] = field(default_factory=list)
    step: int = 1
    ladder: list[int] = field(default_factory=lambda: list(DEFAULT_LADDER))
    ladder_index: int = 0
    band: list[int] = field(default_factory=lambda: [25, 50])
    rejections: int = 0
    at_ceiling: bool = False
    return_unlocked: bool = False
    customer_asked_return: bool = False
    customer_rejected_offer: bool = False
    max_chars: int = 200
    forbidden_phrases: list[str] = field(default_factory=list)
    preferred_alternative: str = ""
    forbid_amount_fabrication: bool = True
    instructions: list[str] = field(default_factory=list)
    state: dict[str, Any] = field(default_factory=dict)

    def as_prompt_dict(self) -> dict[str, Any]:
        return {
            "当前场景意图": self.scenario_intent or self.intent,
            "本轮处理意图": self.intent,
            "补偿谈判阶段": self.step,
            "当前参考金额区间元": self.band,
            "参考阶梯元": self.ladder,
            "是否已到补偿上限": self.at_ceiling,
            "是否允许主动提退货": self.return_unlocked and not self.customer_asked_return or self.customer_asked_return,
            "金额书写规则": "金额一律写 XX元，由客服填入真实授权金额" if self.forbid_amount_fabrication else "按事实填写金额",
            "禁止话术": self.forbidden_phrases[:8],
            "本轮确定性策略": self.instructions,
        }


def _band_for_intent(intent: str, intent_bands: dict[str, list[int]] | None) -> list[int]:
    if intent_bands and isinstance(intent_bands.get(intent), list) and len(intent_bands[intent]) == 2:
        return [int(v) for v in intent_bands[intent]]
    return list(_SCENARIO_BANDS.get(intent, [25, 50]))


def _closest_ladder_index(ladder: list[int], value: int) -> int:
    best_index = 0
    best_gap = abs(ladder[0] - value)
    for idx, amount in enumerate(ladder):
        gap = abs(amount - value)
        if gap < best_gap:
            best_index, best_gap = idx, gap
    return best_index


def _ladder_to_step(ladder_index: int, ladder: list[int]) -> tuple[int, bool]:
    """Map ladder position to Excel's 4 compensation stages + ceiling flag."""

    last_index = max(len(ladder) - 1, 0)
    ceiling_index = last_index
    for idx, amount in enumerate(ladder):
        if amount >= 300:
            ceiling_index = idx
            break
    if ladder_index >= ceiling_index:
        at_top = ladder_index >= last_index or (ladder[ladder_index] >= 500)
        return (3, at_top)
    if ladder_index <= 1 and (len(ladder) < 3 or ladder[ladder_index] <= 50):
        return (1, False)
    return (2, False)


def build_sop_directive(
    message: str,
    history: list[Any],
    always_on_units: list[Any],
    prior_state: dict[str, Any] | None,
    *,
    shop_template_step: int | None = None,
) -> SOPDirective:
    """Compute the deterministic negotiation directive for this turn."""

    prior = prior_state if isinstance(prior_state, dict) else {}
    ladder = list(DEFAULT_LADDER)
    intent_bands: dict[str, list[int]] | None = None
    max_chars = 200
    forbidden_phrases: list[str] = []
    preferred_alternative = ""
    forbid_amount = True

    for unit in always_on_units:
        params = getattr(unit, "params", {}) or {}
        if isinstance(params.get("ladder"), list) and len(params["ladder"]) >= 2:
            with contextlib.suppress(ValueError):
                ladder = [int(v) for v in params["ladder"] if isinstance(v, (int, float))][:20]
        if params.get("intent_bands"):
            intent_bands = params["intent_bands"]
        if params.get("max_chars"):
            with contextlib.suppress(TypeError, ValueError):
                max_chars = max(40, min(int(params["max_chars"]), 2000))
        for phrase in params.get("forbidden_phrases") or []:
            if isinstance(phrase, str) and phrase and phrase not in forbidden_phrases:
                forbidden_phrases.append(phrase)
        if params.get("preferred_alternative"):
            preferred_alternative = str(params["preferred_alternative"])
        if params.get("forbid_amount_fabrication") is True or params.get("ai_may_fill_amount") is False:
            forbid_amount = True

    text = (message or "").strip()
    ranked = detect_intents(text)
    top_intent = ranked[0][0] if ranked else "general"
    prior_intent = str(prior.get("scenario_intent") or prior.get("intent") or "")

    reject_tokens_hit = any(token in text for token in _REJECT_TOKENS)
    # Very short negative follow-ups ("不行", "太少了") inherit the active scenario.
    is_short_followup = len(text) <= 16 and (reject_tokens_hit or text in {"不行", "不要", "算了", "嗯", "哦"})
    compensation_followup = (
        top_intent == "compensation_negotiation"
        or (is_short_followup and prior_intent in _NEGOTIABLE_INTENTS)
        or (reject_tokens_hit and prior_intent in _NEGOTIABLE_INTENTS and len(text) <= 30)
    )
    if compensation_followup and prior_intent in _NEGOTIABLE_INTENTS:
        scenario_intent = prior_intent
        primary_intent = "compensation_negotiation" if top_intent == "compensation_negotiation" else prior_intent
    else:
        scenario_intent = top_intent
        primary_intent = top_intent
    # General conversational acknowledgements with prior compensation context stay in flow.
    if primary_intent == "general" and any(t in text for t in _ACCEPT_TOKENS) and prior.get("step"):
        primary_intent = "general"

    customer_asked_return = any(token in text for token in ("退货", "退款", "换货", "退掉"))
    customer_rejected_offer = bool(
        reject_tokens_hit
        and (
            prior.get("step")
            or any("补偿" in str(getattr(item, "text", "") or "") for item in (history or [])[-12:])
        )
    )

    prior_index = int(prior.get("ladder_index") or 0) if prior else -1
    base_band = _band_for_intent(scenario_intent, intent_bands)

    if (
        primary_intent not in _NEGOTIABLE_INTENTS
        and scenario_intent not in _NEGOTIABLE_INTENTS
        and scenario_intent in {"logistics_delay", "shipping_fee", "product_function", "product_structure", "product_identity"}
    ):
            return _build_non_negotiation(
                primary_intent=scenario_intent,
                secondary=[i for i, _ in ranked[1:3]],
                max_chars=max_chars,
                forbidden_phrases=forbidden_phrases,
                preferred_alternative=preferred_alternative,
                forbid_amount=forbid_amount,
                customer_asked_return=customer_asked_return,
            )

    # Reset or advance compensation tier deterministically.
    if not prior or prior_intent not in _NEGOTIABLE_INTENTS or (scenario_intent != prior_intent and not compensation_followup):
        ladder_index = _closest_ladder_index(ladder, base_band[0])
        rejections = 1 if customer_rejected_offer else 0
    else:
        ladder_index = max(prior_index, _closest_ladder_index(ladder, base_band[0]))
        rejections = int(prior.get("rejections") or 0)
        if customer_rejected_offer and not prior.get("_counted_this_turn"):
            rejections += 1
            # Advance one or two rungs on rejection, scaled by ladder length.
            ladder_index = min(len(ladder) - 1, ladder_index + 1)
            if rejections >= 2 and ladder_index < len(ladder) - 1:
                ladder_index = min(len(ladder) - 1, ladder_index + 1)
        elif prior.get("ladder_index") is None:
            ladder_index = _closest_ladder_index(ladder, base_band[0])

    step, at_top = _ladder_to_step(ladder_index, ladder)
    previous_return_unlocked = bool(prior.get("return_unlocked")) if prior_intent == scenario_intent else False
    at_ceiling = at_top and (step == 3)
    # Unlock return fallback only once max rung has already been offered and rejected again.
    return_unlocked = previous_return_unlocked or (
        (at_ceiling and customer_rejected_offer and prior.get("at_ceiling"))
        or (ladder_index >= len(ladder) - 1 and customer_rejected_offer and prior.get("at_ceiling"))
    )
    if ladder_index >= len(ladder) - 1 and customer_rejected_offer and prior_index >= len(ladder) - 1:
        at_ceiling = True
        return_unlocked = True

    current_band = base_band if step == 1 else (
        [_band_for_intent(scenario_intent, intent_bands)[0], ladder[ladder_index]]
        if step == 2
        else [min(300, ladder[ladder_index]), ladder[ladder_index]]
    )
    current_band = [max(1, current_band[0]), max(current_band[0], current_band[1])]

    instructions: list[str] = []
    if customer_asked_return:
        instructions.append(
            "客户主动提出退货/退款：先礼貌理解其诉求，按政策可用补偿或补发挽留一次；不得使用强硬阻拦口吻，也不得承诺未核实的运费或退款到账时效。"
        )
    if return_unlocked and not customer_asked_return:
        step = 4
        instructions.append(
            "补偿已到授权上限且客户仍不接受：本轮允许使用退货兜底方案（补偿到上限仍无法解决时才提）。"
        )
    elif customer_asked_return:
        instructions.append("优先回应客户的退货诉求，不用 XX元 占位回避核心问题。")
    else:
        stage_label = {1: "小额试探", 2: "加档补偿", 3: "给到上限并说明是最终额度"}.get(step, "小额试探")
        instructions.append(
            f"当前处于补偿阶段「{stage_label}」（参考区间 {current_band[0]}-{current_band[1]} 元）。话术金额必须写 XX元，不自行填写具体数字。"
        )
        instructions.append("本轮禁止主动向客户提出退货/退款方案（客户自己提出退货的除外）。")
    if at_ceiling and not return_unlocked:
        instructions.append("当前已是最高补偿额度，明确告知客户这是能做到的上限，不再继续加码。")

    state = {
        "scenario_intent": scenario_intent,
        "intent": primary_intent,
        "step": step,
        "ladder_index": ladder_index,
        "rejections": rejections,
        "at_ceiling": at_ceiling,
        "return_unlocked": return_unlocked,
        "band": current_band,
    }

    secondary = [i for i, _ in ranked[1:3] if i != scenario_intent]
    return SOPDirective(
        intent=primary_intent,
        scenario_intent=scenario_intent,
        secondary_intents=secondary,
        step=step,
        ladder=ladder,
        ladder_index=ladder_index,
        band=current_band,
        rejections=rejections,
        at_ceiling=at_ceiling,
        return_unlocked=return_unlocked,
        customer_asked_return=customer_asked_return,
        customer_rejected_offer=customer_rejected_offer,
        max_chars=max_chars,
        forbidden_phrases=forbidden_phrases,
        preferred_alternative=preferred_alternative,
        forbid_amount_fabrication=forbid_amount,
        instructions=instructions,
        state=state,
    )


def _build_non_negotiation(
    *,
    primary_intent: str,
    secondary: list[str],
    max_chars: int,
    forbidden_phrases: list[str],
    preferred_alternative: str,
    forbid_amount: bool,
    customer_asked_return: bool,
) -> SOPDirective:
    instructions = ["按对应场景规则回复客户问题，事实不确定时如实说明需核实，不编造物流位置或承诺。"]
    if not customer_asked_return:
        instructions.append("不要主动提及退货/退款方案。")
    return SOPDirective(
        intent=primary_intent,
        scenario_intent=primary_intent,
        secondary_intents=secondary,
        step=1,
        max_chars=max_chars,
        customer_asked_return=customer_asked_return,
        forbidden_phrases=forbidden_phrases,
        preferred_alternative=preferred_alternative,
        forbid_amount_fabrication=forbid_amount,
        instructions=instructions,
        state={
            "scenario_intent": primary_intent,
            "intent": primary_intent,
            "step": 1,
            "ladder_index": 0,
            "rejections": 0,
            "at_ceiling": False,
            "return_unlocked": False,
        },
    )
