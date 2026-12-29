//! Deterministic linear-time retrieval: Chinese bigram BM25 plus soft topic,
//! canonical intent, title/trigger, synonym and priority weighting.

use std::collections::{HashMap, HashSet};

use crate::knowledge::intents::{detect_intents, intent_keywords};
use crate::knowledge::model::KnowledgeUnit;

const TOPIC_TERMS: &[(&str, &[&str])] = &[
    (
        "quality",
        &[
            "质量",
            "破损",
            "损坏",
            "划痕",
            "掉漆",
            "磕碰",
            "瑕疵",
            "变形",
            "材质",
            "异味",
            "甲醛",
            "环保",
            "做工",
            "不精细",
            "开胶",
            "掉色",
            "色差",
            "线头",
            "粗糙",
            "尺寸",
            "尺码",
            "规格",
            "型号",
            "面料",
            "做工不精细",
            "凹坑",
            "凹陷",
            "起皮",
            "开裂",
            "裂开",
            "裂缝",
            "贴皮",
            "板材",
            "结疤",
            "气味",
            "味道",
            "木方",
            "偷工减料",
            "usb",
            "USB",
            "充电",
            "接口",
        ],
    ),
    (
        "logistics",
        &[
            "物流",
            "发货",
            "到货",
            "中转",
            "快递",
            "配送",
            "时效",
            "排单",
            "送装",
            "签收",
            "运单",
            "单号",
            "催单",
            "未收到",
            "没收到",
            "货到哪里",
            "送到",
            "到哪了",
            "卸车",
            "走车",
            "超期",
            "逾期",
            "还没发",
        ],
    ),
    (
        "missing_parts",
        &[
            "少件",
            "缺件",
            "配件",
            "五金",
            "螺丝",
            "漏发",
            "少发",
            "缺配件",
            "说明书",
            "螺母",
            "铰链",
        ],
    ),
    (
        "return_refund",
        &["退货", "退款", "退换", "拒收", "售后退", "换货", "退换货"],
    ),
    (
        "compensation",
        &[
            "补偿",
            "赔付",
            "金额",
            "补偿金",
            "赔偿",
            "补偿方案",
            "太少",
            "加点",
        ],
    ),
    (
        "installation",
        &["安装", "组装", "装不上", "上门安装", "安装师傅", "固定"],
    ),
    (
        "invoice",
        &["发票", "开票", "专票", "普票", "税号", "报销凭证"],
    ),
    (
        "gift",
        &[
            "赠品",
            "赠送",
            "赠品没",
            "赠品少",
            "没送",
            "少送",
            "小样",
            "礼品",
        ],
    ),
];

const SYNONYMS: &[(&str, &[&str])] = &[
    ("质量", &["破损", "损坏", "瑕疵", "划痕", "掉漆", "变形"]),
    ("坏", &["破损", "损坏", "磕碰"]),
    ("少", &["少件", "缺件", "漏发", "配件"]),
    ("快递", &["物流", "发货", "到货", "签收"]),
    ("尺寸", &["尺码", "规格", "码数"]),
    ("色差", &["颜色", "掉色", "染色"]),
    ("做工", &["瑕疵", "不精细", "粗糙", "线头"]),
    ("材质", &["面料", "实木", "板材"]),
    ("安装", &["组装", "装不上", "说明书"]),
    ("发票", &["开票", "报销凭证"]),
    ("赠品", &["赠送", "礼品", "小样"]),
    ("换货", &["退换", "退货", "退款"]),
    ("赔偿", &["补偿", "赔付"]),
];

#[derive(Debug, Clone, Default)]
struct PreparedUnit {
    counts: HashMap<String, usize>,
    title_bigrams: HashSet<String>,
    trigger_bigrams: HashSet<String>,
    topics: HashSet<String>,
}

fn flush_ascii(run: &mut String, out: &mut Vec<String>) {
    if !run.is_empty() {
        out.push(std::mem::take(run));
    }
}

fn flush_cjk(run: &mut Vec<char>, out: &mut Vec<String>) {
    if run.len() >= 2 {
        for window in run.windows(2) {
            out.push(window.iter().collect());
        }
    }
    run.clear();
}

pub fn tokens(text: &str) -> Vec<String> {
    let normalized = text.to_lowercase();
    let mut out = Vec::new();
    let mut ascii_run = String::new();
    let mut cjk_run: Vec<char> = Vec::new();
    for ch in normalized.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_run, &mut out);
            ascii_run.push(ch);
        } else if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            flush_ascii(&mut ascii_run, &mut out);
            cjk_run.push(ch);
        } else {
            flush_ascii(&mut ascii_run, &mut out);
            flush_cjk(&mut cjk_run, &mut out);
        }
    }
    flush_ascii(&mut ascii_run, &mut out);
    flush_cjk(&mut cjk_run, &mut out);
    out
}

fn phrases(text: &str) -> Vec<String> {
    text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '/' | '、' | '，' | ',' | '；' | ';' | '。' | '.' | ':' | '：' | '-' | '—'
            )
    })
    .map(str::trim)
    .filter(|part| part.chars().count() >= 2)
    .map(str::to_string)
    .collect()
}

fn topic_scores(text: &str) -> Vec<(String, f64)> {
    let lowered = text.to_lowercase();
    let mut scores = Vec::new();
    for (topic, terms) in TOPIC_TERMS {
        let mut total = 0.0;
        for term in *terms {
            let lowered_term = term.to_lowercase();
            let count = lowered.matches(&lowered_term).count();
            if count > 0 {
                total += count as f64 * (1.0 + (term.chars().count() / 2) as f64);
            }
        }
        if total > 0.0 {
            scores.push(((*topic).to_string(), total));
        }
    }
    scores
}

pub fn detect_topics(text: &str, max_topics: usize) -> Vec<(String, f64)> {
    let mut ranked = topic_scores(text);
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate(max_topics);
    ranked
}

pub fn detect_topic(text: &str) -> Option<String> {
    detect_topics(text, 2)
        .into_iter()
        .next()
        .map(|(topic, _)| topic)
}

fn terms_topic_hit(text: &str, terms: &[&str]) -> bool {
    terms.iter().any(|term| text.contains(term))
}

fn unit_topics(unit: &KnowledgeUnit) -> HashSet<String> {
    let mut topics = HashSet::new();
    match unit.intent.as_str() {
        "logistics_delay" | "shipping_fee" => {
            topics.insert("logistics".to_string());
            return topics;
        }
        "damage_minor" | "damage_severe" | "material_dispute" | "natural_traits"
        | "product_structure" => {
            topics.insert("quality".to_string());
            return topics;
        }
        "missing_parts" => {
            topics.insert("missing_parts".to_string());
            return topics;
        }
        "product_function"
        | "compensation_negotiation"
        | "return_refund"
        | "emotion_complaint"
        | "product_identity" => return topics,
        _ => {}
    }
    let title_trigger = format!("{} {}", unit.title, unit.trigger);
    for (topic, terms) in TOPIC_TERMS {
        if terms_topic_hit(&title_trigger, terms) {
            topics.insert((*topic).to_string());
        }
    }
    if !topics.is_empty() {
        return topics;
    }
    let content = format!("{} {}", unit.content, unit.notes);
    for (topic, terms) in TOPIC_TERMS {
        if terms_topic_hit(&content, terms) {
            topics.insert((*topic).to_string());
        }
    }
    topics
}

fn prepared(unit: &KnowledgeUnit) -> PreparedUnit {
    let field_text = format!(
        "{} {} {} {}",
        unit.title, unit.trigger, unit.content, unit.notes
    );
    let intent_kw = intent_keywords(&unit.intent)
        .iter()
        .take(8)
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    let full_text = format!("{field_text} {intent_kw}");
    let mut counts = HashMap::new();
    for token in tokens(&full_text) {
        *counts.entry(token).or_insert(0) += 1;
    }
    let title_bigrams = tokens(&unit.title)
        .into_iter()
        .filter(|token| token.chars().count() > 1)
        .collect();
    let trigger_bigrams = tokens(&unit.trigger).into_iter().collect();
    PreparedUnit {
        counts,
        title_bigrams,
        trigger_bigrams,
        topics: unit_topics(unit),
    }
}

fn expanded_query_tokens(query: &str) -> HashMap<String, usize> {
    let raw = tokens(query);
    let mut expanded = HashMap::new();
    for token in &raw {
        *expanded.entry(token.clone()).or_insert(0) += 1;
    }
    let unique: HashSet<&String> = raw.iter().collect();
    for token in unique {
        if let Some((_, synonyms)) = SYNONYMS.iter().find(|(key, _)| *key == token.as_str()) {
            for synonym in *synonyms {
                for extra in tokens(synonym) {
                    *expanded.entry(extra).or_insert(0) += 1;
                }
            }
        }
    }
    expanded
}

fn bm25_scores(
    query_tokens: &HashMap<String, usize>,
    docs: &[(&KnowledgeUnit, &HashMap<String, usize>)],
    avgdl: f64,
) -> HashMap<String, f64> {
    let n_docs = docs.len().max(1) as f64;
    let mut doc_freq: HashMap<&str, usize> = HashMap::new();
    for (_, counts) in docs {
        for token in counts.keys() {
            *doc_freq.entry(token.as_str()).or_insert(0) += 1;
        }
    }
    let k1 = 1.35;
    let b = 0.72;
    let mut scores = HashMap::new();
    for (unit, counts) in docs {
        let length = counts.values().sum::<usize>().max(1) as f64;
        let mut score = 0.0;
        for (token, q_count) in query_tokens {
            let tf = *counts.get(token).unwrap_or(&0) as f64;
            if tf == 0.0 {
                continue;
            }
            let df = *doc_freq.get(token.as_str()).unwrap_or(&0) as f64;
            let idf = (1.0 + (n_docs - df + 0.5) / (df + 0.5)).ln();
            let norm = tf + k1 * (1.0 - b + b * length / avgdl.max(1.0));
            score += idf * (tf * (k1 + 1.0) / norm) * (*q_count).min(2) as f64;
        }
        scores.insert(unit.knowledge_id.clone(), score);
    }
    scores
}

#[allow(clippy::too_many_arguments)]
fn raw_relevance(
    query: &str,
    unit: &KnowledgeUnit,
    query_tokens: &HashMap<String, usize>,
    prepared: &PreparedUnit,
    query_intents: &[(String, f64)],
    query_topics: &[(String, f64)],
    bm25: f64,
) -> f64 {
    let mut score = bm25;
    let title_hits = prepared
        .title_bigrams
        .iter()
        .filter(|token| query_tokens.contains_key(token.as_str()))
        .count() as f64;
    let trigger_hits = prepared
        .trigger_bigrams
        .iter()
        .filter(|token| token.chars().count() > 1 && query_tokens.contains_key(token.as_str()))
        .count() as f64;
    score += title_hits * 1.6 + trigger_hits * 2.0;

    let query_normalized = query.to_lowercase();
    for phrase in phrases(&unit.trigger).into_iter().take(12) {
        if phrase.chars().count() >= 2 && query_normalized.contains(&phrase.to_lowercase()) {
            score += 3.5;
        }
    }

    let mut intent_matched = false;
    if !unit.intent.is_empty() && !query_intents.is_empty() {
        let max_i_score = query_intents
            .iter()
            .map(|(_, score)| *score)
            .fold(0.0_f64, f64::max)
            .max(1.0);
        for (rank, (q_intent, i_score)) in query_intents.iter().take(4).enumerate() {
            if *q_intent == unit.intent {
                let relative = i_score / max_i_score;
                score += (7.0 - rank as f64 * 1.6) * relative;
                intent_matched = true;
                break;
            }
        }
    }

    if !query_topics.is_empty() && !prepared.topics.is_empty() {
        if query_topics
            .iter()
            .any(|(topic, _)| prepared.topics.contains(topic))
        {
            score *= 1.2;
        } else {
            score *= 0.6;
        }
    }

    let has_relevance = score > 0.0 || intent_matched;
    if has_relevance {
        let severe_query = ["凹坑", "起皮", "开裂", "裂开", "断裂", "严重"]
            .iter()
            .any(|term| query.contains(term));
        if severe_query && unit.intent == "damage_minor" {
            score *= 0.55;
        } else if severe_query && unit.intent == "damage_severe" {
            score += 4.0;
        }
        if unit.risk_flags.iter().any(|flag| flag == "high_risk_claim") {
            score -= 0.2;
        }
        score += unit.priority.clamp(0, 120) as f64 * 0.03;
    }
    score
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

pub fn retrieve(
    query: &str,
    units: &[KnowledgeUnit],
    limit: usize,
    allow_return: bool,
    intent: Option<&str>,
    min_score: f64,
) -> Vec<KnowledgeUnit> {
    if limit == 0 {
        return Vec::new();
    }
    let mut active: Vec<&KnowledgeUnit> = units
        .iter()
        .filter(|unit| unit.is_published() && unit.status != "archived" && unit.is_contextual())
        .filter(|unit| allow_return || !unit.requires_return_unlock())
        .collect();
    let known: Vec<&KnowledgeUnit> = active
        .iter()
        .copied()
        .filter(|unit| unit.kind != "unknown")
        .collect();
    if !known.is_empty() {
        active = known;
    }
    if active.is_empty() {
        return Vec::new();
    }

    let effective_query = query;
    let query_tokens = expanded_query_tokens(effective_query);
    let mut query_intents = detect_intents(effective_query);
    if let Some(explicit) = intent.filter(|value| *value != "general") {
        let max_score = query_intents
            .iter()
            .map(|(_, score)| *score)
            .fold(0.0_f64, f64::max)
            .max(10.0);
        let boosted = max_score * 1.5 + 5.0;
        let mut merged = vec![(explicit.to_string(), boosted)];
        merged.extend(
            query_intents
                .into_iter()
                .filter(|(name, _)| name != explicit),
        );
        query_intents = merged;
    }
    let query_topics = detect_topics(effective_query, 2);

    let prepared_pairs: Vec<(&KnowledgeUnit, PreparedUnit)> =
        active.iter().map(|unit| (*unit, prepared(unit))).collect();
    let avgdl = prepared_pairs
        .iter()
        .map(|(_, prep)| prep.counts.values().sum::<usize>().max(1) as f64)
        .sum::<f64>()
        / prepared_pairs.len().max(1) as f64;
    let bm25_inputs: Vec<(&KnowledgeUnit, &HashMap<String, usize>)> = prepared_pairs
        .iter()
        .map(|(unit, prep)| (*unit, &prep.counts))
        .collect();
    let bm25_map = if query_tokens.is_empty() {
        HashMap::new()
    } else {
        bm25_scores(&query_tokens, &bm25_inputs, avgdl)
    };

    let mut scored: Vec<(f64, &KnowledgeUnit)> = Vec::new();
    for (unit, prep) in &prepared_pairs {
        let score = raw_relevance(
            effective_query,
            unit,
            &query_tokens,
            prep,
            &query_intents,
            &query_topics,
            *bm25_map.get(&unit.knowledge_id).unwrap_or(&0.0),
        );
        if score >= min_score {
            scored.push((score, *unit));
        }
    }
    scored.sort_by(|a, b| {
        round6(b.0)
            .partial_cmp(&round6(a.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.priority.cmp(&a.1.priority))
            .then_with(|| b.1.version.cmp(&a.1.version))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, unit)| unit.clone())
        .collect()
}

pub fn select_always_on(
    units: &[KnowledgeUnit],
    max_items: usize,
    shop_id: Option<&str>,
    product_ids: &[String],
) -> Vec<KnowledgeUnit> {
    let wanted_products: HashSet<&str> = product_ids.iter().map(String::as_str).collect();
    let mut ordered: Vec<&KnowledgeUnit> = units
        .iter()
        .filter(|unit| unit.is_published() && unit.is_always_on())
        .collect();
    ordered.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.knowledge_id.cmp(&b.knowledge_id))
    });
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for unit in ordered {
        if let Some(shop) = shop_id {
            if !unit.shop_ids.is_empty() && !unit.shop_ids.iter().any(|item| item == shop) {
                continue;
            }
        }
        if !unit.product_ids.is_empty()
            && (wanted_products.is_empty()
                || !unit
                    .product_ids
                    .iter()
                    .any(|item| wanted_products.contains(item.as_str())))
        {
            continue;
        }
        let mut phrases: Vec<String> = unit.param_str_list("forbidden_phrases");
        phrases.sort();
        let joined = phrases.join("|");
        let fingerprint = (
            unit.kind.clone(),
            if joined.is_empty() {
                unit.content.trim().to_string()
            } else {
                joined
            },
        );
        if !seen.insert(fingerprint) {
            continue;
        }
        result.push(unit.clone());
        if result.len() >= max_items {
            break;
        }
    }
    result
}

pub fn retrieve_by_intent(
    units: &[KnowledgeUnit],
    intent: &str,
    kind: Option<&str>,
    limit: usize,
    include_return_fallback: bool,
) -> Vec<KnowledgeUnit> {
    let mut items: Vec<KnowledgeUnit> = units
        .iter()
        .filter(|unit| unit.is_published() && unit.is_contextual() && unit.intent == intent)
        .filter(|unit| kind.is_none_or(|expected| unit.kind == expected))
        .filter(|unit| include_return_fallback || !unit.requires_return_unlock())
        .cloned()
        .collect();
    items.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.version.cmp(&a.version))
    });
    items.truncate(limit);
    items
}
