"""Linear-time deterministic retrieval for customer-service knowledge.

Combines BM25-style lexical relevance over Chinese bigrams (no noisy single
characters) with multi-topic soft weighting, canonical intent boosts and explicit
priority. Never hard-filters away a mismatched topic, never falls back to dumping
all active rules when filtering yields nothing, and only searches published
``contextual`` units by default.
"""

from __future__ import annotations

import math
import re
from collections import Counter

from cs_agent.knowledge.intents import INTENT_KEYWORDS, detect_intents
from cs_agent.schemas import KnowledgeUnit

_TOPIC_TERMS: dict[str, tuple[str, ...]] = {
    "quality": (
        "质量", "破损", "损坏", "划痕", "掉漆", "磕碰", "瑕疵", "变形", "材质", "异味",
        "甲醛", "环保", "做工", "不精细", "开胶", "掉色", "色差", "线头", "粗糙",
        "尺寸", "尺码", "规格", "型号", "面料", "做工不精细", "凹坑", "凹陷",
        "起皮", "开裂", "裂开", "裂缝", "贴皮", "板材", "结疤", "气味", "味道",
        "木方", "偷工减料", "usb", "USB", "充电", "接口",
    ),
    "logistics": (
        "物流", "发货", "到货", "中转", "快递", "配送", "时效", "排单", "送装",
        "签收", "运单", "单号", "催单", "未收到", "没收到", "货到哪里", "送到",
        "到哪了", "卸车", "走车", "超期", "逾期", "还没发",
    ),
    "missing_parts": ("少件", "缺件", "配件", "五金", "螺丝", "漏发", "少发", "缺配件", "说明书", "螺母", "铰链"),
    "return_refund": ("退货", "退款", "退换", "拒收", "售后退", "换货", "退换货"),
    "compensation": ("补偿", "赔付", "金额", "补偿金", "赔偿", "补偿方案", "太少", "加点"),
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

# Bounded cache keyed by unit identity + version so repeated decisions on a
# stable published pool never re-tokenize the whole corpus quadratically.
_TOKEN_CACHE: dict[tuple[str, int, str], tuple[Counter[str], set[str], set[str], set[str]]] = {}
_TOKEN_CACHE_MAX = 4096


def _tokens(text: str) -> list[str]:
    """Extract Chinese bigrams (never single-char noise) and alphanumeric terms."""

    normalized = (text or "").lower()
    tokens = re.findall(r"[a-z0-9_]+", normalized)
    for run in re.findall(r"[\u4e00-\u9fff]+", normalized):
        if len(run) == 1:
            continue
        tokens.extend(run[index : index + 2] for index in range(len(run) - 1))
    return tokens


def _phrases(text: str) -> list[str]:
    return [part.strip() for part in re.split(r"[\s/、，,；;。.:：\-—]+", text or "") if len(part.strip()) >= 2]


def _topic_scores(text: str) -> dict[str, float]:
    lowered = (text or "").lower()
    scores: dict[str, float] = {}
    for topic, terms in _TOPIC_TERMS.items():
        total = 0.0
        for term in terms:
            count = lowered.count(term.lower())
            if count:
                total += count * (1 + len(term) // 2)
        if total > 0:
            scores[topic] = total
    return scores


def detect_topic(text: str) -> str | None:
    """Return the single dominant coarse topic (kept for compatibility)."""

    scores = _topic_scores(text)
    if not scores:
        return None
    return max(scores.items(), key=lambda item: item[1])[0]


def detect_topics(text: str, *, max_topics: int = 2) -> list[tuple[str, float]]:
    """Return up to ``max_topics`` active topics with their scores (soft routing)."""

    scores = _topic_scores(text)
    ranked = sorted(scores.items(), key=lambda item: item[1], reverse=True)
    return ranked[:max_topics]


def _unit_topics(unit: KnowledgeUnit) -> set[str]:
    """Infer coarse topics from unit title/trigger/intent, falling back to content."""

    if unit.intent in {"logistics_delay"}:
        return {"logistics"}
    if unit.intent in {"shipping_fee"}:
        return {"logistics"}
    if unit.intent in {"damage_minor", "damage_severe", "material_dispute", "natural_traits", "product_structure"}:
        return {"quality"}
    if unit.intent in {"missing_parts"}:
        return {"missing_parts"}
    if unit.intent in {"product_function"}:
        return set()
    if unit.intent in {"compensation_negotiation", "return_refund", "emotion_complaint", "product_identity"}:
        # Competing cross-cutting intents should not be boxed into a single topic.
        return set()
    title_trigger = f"{unit.title} {unit.trigger}"
    primary = {topic for topic, terms in _TOPIC_TERMS.items() if any(term in title_trigger for term in terms)}
    if primary:
        return primary
    content = f"{unit.content} {unit.notes}"
    return {topic for topic, terms in _TOPIC_TERMS.items() if any(term in content for term in terms)}


def _prepared(unit: KnowledgeUnit) -> tuple[Counter[str], set[str], set[str], set[str]]:
    field_text = f"{unit.title} {unit.trigger} {unit.content} {unit.notes}"
    intent_kw = " ".join(INTENT_KEYWORDS.get(unit.intent, ())[:8])
    field_text_full = f"{field_text} {intent_kw}"
    key = (unit.knowledge_id, unit.version, str(hash(field_text_full)))
    cached = _TOKEN_CACHE.get(key)
    if cached is not None:
        return cached
    tokens = _tokens(field_text_full)
    counts = Counter(tokens)
    title_bigrams = {t for t in _tokens(unit.title) if len(t) > 1}
    trigger_bigrams = set(_tokens(unit.trigger))
    topics = _unit_topics(unit)
    value = (counts, title_bigrams, trigger_bigrams, topics)
    if len(_TOKEN_CACHE) >= _TOKEN_CACHE_MAX:
        _TOKEN_CACHE.clear()
    _TOKEN_CACHE[key] = value
    return value


def _expanded_query_tokens(query: str) -> Counter[str]:
    tokens = _tokens(query)
    expanded = Counter(tokens)
    for token in set(tokens):
        for synonym in _SYNONYMS.get(token, ()):
            expanded.update(_tokens(synonym))
    return expanded


def _bm25_scores(
    query_tokens: Counter[str], docs: list[tuple[KnowledgeUnit, Counter[str]]], avgdl: float
) -> dict[str, float]:
    n_docs = max(len(docs), 1)
    doc_freq: Counter[str] = Counter()
    for _, counts in docs:
        doc_freq.update(counts.keys())
    k1, b = 1.35, 0.72
    scores: dict[str, float] = {}
    for unit, counts in docs:
        length = max(sum(counts.values()), 1)
        score = 0.0
        for token, q_count in query_tokens.items():
            tf = counts.get(token, 0)
            if not tf:
                continue
            df = doc_freq.get(token, 0)
            idf = math.log(1 + (n_docs - df + 0.5) / (df + 0.5))
            norm = tf + k1 * (1 - b + b * length / max(avgdl, 1))
            score += idf * (tf * (k1 + 1) / norm) * min(q_count, 2)
        scores[unit.knowledge_id] = score
    return scores


def _raw_relevance(
    query: str,
    unit: KnowledgeUnit,
    query_tokens: Counter[str],
    prepared: tuple[Counter[str], set[str], set[str], set[str]],
    query_intents: list[tuple[str, float]],
    query_topics: list[tuple[str, float]],
    bm25: float,
) -> float:
    _, title_tokens, trigger_tokens, unit_topics = prepared
    score = bm25
    # Bigram / word overlap on title and trigger (no single-character hits).
    title_hits = len(title_tokens & set(query_tokens))
    trigger_hits = len({t for t in trigger_tokens if len(t) > 1} & set(query_tokens))
    score += title_hits * 1.6 + trigger_hits * 2.0

    # Full trigger phrase match is a very strong signal of exact scenario fit.
    q_norm = query.lower()
    for phrase in _phrases(unit.trigger)[:12]:
        if len(phrase) >= 2 and phrase.lower() in q_norm:
            score += 3.5

    # Canonical intent alignment: top intent strong, runner-up moderate.
    intent_matched = False
    if unit.intent and query_intents:
        max_i_score = max(s for _, s in query_intents) or 1.0
        for rank, (q_intent, i_score) in enumerate(query_intents[:4]):
            if q_intent == unit.intent:
                relative = i_score / max_i_score
                score += (7.0 - rank * 1.6) * relative
                intent_matched = True
                break

    # Soft multi-topic weighting (never hard exclude).
    if query_topics and unit_topics:
        if any(topic in unit_topics for topic, _ in query_topics):
            score *= 1.2
        else:
            score *= 0.6

    # Priority and severity refinements only amplify units that have genuine
    # lexical or intent relevance — never let priority alone pass min_score.
    has_relevance = score > 0 or intent_matched
    if has_relevance:
        severe_query = any(term in query for term in ("凹坑", "起皮", "开裂", "裂开", "断裂", "严重"))
        if severe_query and unit.intent == "damage_minor":
            score *= 0.55
        elif severe_query and unit.intent == "damage_severe":
            score += 4.0
        if "high_risk_claim" in unit.risk_flags:
            score -= 0.2
        # Explicit priority breaks ties and lets published shop rules beat builtin fallback.
        score += max(min(unit.priority, 120), 0) * 0.03
    return score


def score_unit(query: str, unit: KnowledgeUnit, corpus: list[KnowledgeUnit] | None = None) -> float:
    """Score one unit (public helper kept for compatibility)."""

    documents = corpus or [unit]
    prepared_docs = [(item, _prepared(item)[0]) for item in documents]
    query_tokens = _expanded_query_tokens(query)
    if not query_tokens:
        return 0.0
    avgdl = sum(sum(c.values()) for _, c in prepared_docs) / max(len(prepared_docs), 1)
    bm25_map = _bm25_scores(query_tokens, prepared_docs, avgdl)
    return _raw_relevance(
        query,
        unit,
        query_tokens,
        _prepared(unit),
        detect_intents(query),
        detect_topics(query),
        bm25_map.get(unit.knowledge_id, 0.0),
    )


def retrieve(
    query: str,
    units: list[KnowledgeUnit],
    limit: int = 8,
    *,
    include_drafts: bool = False,
    allow_return: bool = False,
    intent: str | None = None,
    min_score: float = 2.0,
) -> list[KnowledgeUnit]:
    """Retrieve relevant published contextual knowledge with linear-time scoring."""

    active = [
        unit
        for unit in units
        if (include_drafts or unit.status == "published")
        and unit.status != "archived"
        and unit.application_mode == "contextual"
        and (allow_return or not unit.params.get("requires_return_unlock"))
    ]
    known = [unit for unit in active if unit.kind != "unknown"]
    if known:
        active = known
    if not active or limit <= 0:
        return []

    effective_query = query or ""
    query_tokens = _expanded_query_tokens(effective_query)
    query_intents = detect_intents(effective_query)
    if intent and intent != "general":
        # Explicit caller intent leads query intents.
        boosted_score = max([s for _, s in query_intents] or [10.0]) * 1.5 + 5.0
        query_intents = [(intent, boosted_score)] + [(i, s) for i, s in query_intents if i != intent]
    query_topics = detect_topics(effective_query)

    # Prepare all docs once: O(N) tokenization (cached by knowledge_id+version).
    prepared_pairs = [(unit, _prepared(unit)) for unit in active]
    avgdl = sum(max(sum(counter.values()), 1) for _, (counter, _, _, _) in prepared_pairs) / len(prepared_pairs)
    bm25_inputs = [(unit, counter) for unit, (counter, _, _, _) in prepared_pairs]
    bm25_map = _bm25_scores(query_tokens, bm25_inputs, avgdl) if query_tokens else {}

    scored: list[tuple[float, KnowledgeUnit]] = []
    for unit, prep in prepared_pairs:
        score = _raw_relevance(
            effective_query,
            unit,
            query_tokens,
            prep,
            query_intents,
            query_topics,
            bm25_map.get(unit.knowledge_id, 0.0),
        )
        if score >= min_score:
            scored.append((score, unit))
    scored.sort(key=lambda item: (round(item[0], 6), item[1].priority, item[1].version), reverse=True)
    return [unit for _, unit in scored[:limit]]


def select_always_on(
    units: list[KnowledgeUnit],
    *,
    max_items: int = 24,
    shop_id: str | None = None,
    product_ids: list[str] | None = None,
) -> list[KnowledgeUnit]:
    """Return deduplicated global ``always_on`` rules sorted by priority."""

    wanted_products = set(product_ids or [])
    result: list[KnowledgeUnit] = []
    seen_fp: set[tuple[str, str]] = set()
    for unit in sorted(units, key=lambda u: (-u.priority, u.knowledge_id)):
        if unit.status != "published" or unit.application_mode != "always_on":
            continue
        if shop_id and unit.shop_ids and shop_id not in unit.shop_ids:
            continue
        if unit.product_ids and (not wanted_products or not wanted_products.intersection(unit.product_ids)):
            continue
        phrases = tuple(sorted(str(p) for p in unit.params.get("forbidden_phrases", []) if p))
        fp = (unit.kind, "|".join(phrases) or unit.content.strip())
        if fp in seen_fp:
            continue
        seen_fp.add(fp)
        result.append(unit)
        if len(result) >= max_items:
            break
    return result


def retrieve_by_intent(
    units: list[KnowledgeUnit],
    intent: str,
    *,
    kind: str | None = None,
    limit: int = 8,
    include_return_fallback: bool = False,
) -> list[KnowledgeUnit]:
    """Fetch published contextual units by exact canonical intent."""

    items = [
        unit
        for unit in units
        if unit.status == "published"
        and unit.application_mode == "contextual"
        and unit.intent == intent
        and (kind is None or unit.kind == kind)
        and (include_return_fallback or not unit.params.get("requires_return_unlock"))
    ]
    items.sort(key=lambda u: (u.priority, u.version), reverse=True)
    return items[:limit]
