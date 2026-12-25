"""Fast hybrid-style retrieval for customer-service knowledge.

The runtime keeps retrieval local and deterministic: a BM25-like sparse score is
combined with intent routing and topic mismatch suppression. A dense retriever
can be added later without changing the decision service contract.
"""

from __future__ import annotations

import math
import re
from collections import Counter

from cs_agent.schemas import KnowledgeUnit

_TOPIC_TERMS: dict[str, tuple[str, ...]] = {
    "quality": (
        "质量", "破损", "损坏", "划痕", "掉漆", "磕碰", "瑕疵", "变形", "材质", "异味",
        "甲醛", "环保", "做工", "不精细", "开胶", "掉色", "色差", "线头", "粗糙",
        "尺寸", "尺码", "规格", "型号", "面料", "做工不精细",
    ),
    "logistics": (
        "物流", "发货", "到货", "中转", "快递", "配送", "时效", "排单", "送装",
        "签收", "运单", "单号", "催单", "未收到", "没收到",
    ),
    "missing_parts": ("少件", "缺件", "配件", "五金", "螺丝", "漏发", "少发", "缺配件", "说明书"),
    "return_refund": ("退货", "退款", "退换", "拒收", "售后退", "换货", "退换货"),
    "compensation": ("补偿", "赔付", "金额", "补偿金", "赔偿", "补偿方案"),
    "installation": ("安装", "组装", "装不上", "上门安装", "安装师傅", "固定"),
    "invoice": ("发票", "开票", "专票", "普票", "税号", "报销凭证"),
    "gift": ("赠品", "赠送", "赠品没", "赠品少", "没送", "少送", "小样", "礼品"),
}
_SYNONYMS: dict[str, tuple[str, ...]] = {
    "质量": ("破损", "损坏", "瑕疵", "划痕", "掉漆", "变形"),
    "坏": ("破损", "损坏", "磕碰"),
    "少": ("少件", "缺件", "漏发", "配件"),
    "快递": ("物流", "发货", "到货", "签收"),
    "尺寸": ("尺码", "规格", "码数"),
    "色差": ("颜色", "掉色", "染色"),
    "做工": ("瑕疵", "不精细", "粗糙", "线头"),
    "材质": ("面料", "实木", "板材"),
    "安装": ("组装", "装不上", "说明书"),
    "发票": ("开票", "报销凭证"),
    "赠品": ("赠送", "礼品", "小样"),
    "换货": ("退换", "退货", "退款"),
    "赔偿": ("补偿", "赔付"),
}


def _tokens(text: str) -> list[str]:
    """Extract Chinese character n-grams and alphanumeric terms."""

    normalized = text.lower()
    tokens = re.findall(r"[a-z0-9_]+|[\u4e00-\u9fff]", normalized)
    chinese_runs = re.findall(r"[\u4e00-\u9fff]+", normalized)
    for run in chinese_runs:
        tokens.extend(run[index : index + 2] for index in range(max(0, len(run) - 1)))
    return tokens


def detect_topic(text: str) -> str | None:
    """Route a query to one business intent before retrieving evidence."""

    scores = {
        topic: sum(text.count(term) * (1 + len(term) // 2) for term in terms)
        for topic, terms in _TOPIC_TERMS.items()
    }
    best_topic, best_score = max(scores.items(), key=lambda item: item[1])
    return best_topic if best_score else None


def _unit_topics(unit: KnowledgeUnit) -> set[str]:
    """Prefer title/trigger intent to avoid content words contaminating routing."""

    title_trigger = f"{unit.title} {unit.trigger}"
    if unit.kind == "template" and any(term in title_trigger for term in ("物流", "运输", "中转", "发货")):
        return {"logistics"}
    primary = {topic for topic, terms in _TOPIC_TERMS.items() if any(term in title_trigger for term in terms)}
    if primary:
        return primary
    content = f"{unit.content} {unit.notes}"
    return {topic for topic, terms in _TOPIC_TERMS.items() if any(term in content for term in terms)}


def _expanded_query_tokens(query: str) -> list[str]:
    tokens = _tokens(query)
    expanded = list(tokens)
    for token in tokens:
        expanded.extend(_SYNONYMS.get(token, ()))
    return expanded


def score_unit(query: str, unit: KnowledgeUnit, corpus: list[KnowledgeUnit] | None = None) -> float:
    """Score one unit with BM25-style lexical relevance and field boosts."""

    documents = corpus or [unit]
    query_tokens = _expanded_query_tokens(query)
    if not query_tokens:
        return 0.0
    fields = [f"{item.title} {item.trigger} {item.content} {item.notes}" for item in documents]
    tokenized = [_tokens(field) for field in fields]
    query_counts = Counter(query_tokens)
    document = _tokens(f"{unit.title} {unit.trigger} {unit.content} {unit.notes}")
    if not document:
        return 0.0
    avgdl = sum(len(tokens) for tokens in tokenized) / max(len(tokenized), 1)
    doc_freq = Counter(token for tokens in tokenized for token in set(tokens))
    k1, b = 1.35, 0.72
    score = 0.0
    for token, query_count in query_counts.items():
        tf = document.count(token)
        if not tf:
            continue
        df = doc_freq[token]
        idf = math.log(1 + (len(tokenized) - df + 0.5) / (df + 0.5))
        norm = tf + k1 * (1 - b + b * len(document) / max(avgdl, 1))
        score += idf * (tf * (k1 + 1) / norm) * min(query_count, 2)
    title_overlap = len(set(_tokens(unit.title)) & set(query_tokens))
    trigger_overlap = len(set(_tokens(unit.trigger)) & set(query_tokens))
    score += title_overlap * 1.8 + trigger_overlap * 2.2
    if "high_risk_claim" in unit.risk_flags:
        score -= 0.2
    return score


def retrieve(query: str, units: list[KnowledgeUnit], limit: int = 8) -> list[KnowledgeUnit]:
    """Route by intent, then return BM25-style sparse candidates."""

    active = [unit for unit in units if unit.status != "archived"]
    topic = detect_topic(query)
    filtered: list[KnowledgeUnit] = []
    for unit in active:
        topics = _unit_topics(unit)
        if topic and not topics and unit.kind not in {"procedure", "prohibition", "style_guide"}:
            continue
        if topic and topics and topic not in topics:
            continue
        filtered.append(unit)
    if not filtered:
        filtered = active
    known = [unit for unit in filtered if unit.kind != "unknown"]
    if known:
        filtered = known
    scored = [(score_unit(query, unit, filtered), unit) for unit in filtered]
    scored.sort(key=lambda item: (item[0], item[1].version), reverse=True)
    return [unit for score, unit in scored[:limit] if score > 0]
