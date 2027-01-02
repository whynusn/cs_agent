//! Deterministic query contextualization and bounded evidence projection.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::knowledge::model::KnowledgeUnit;
use crate::knowledge::retrieval::detect_topic;

const MAX_EVIDENCE_TEXT: usize = 2000;
const MAX_EVIDENCE_LIST_ITEMS: usize = 10;
const MAX_FACT_TEXT: usize = 500;
const MAX_ORDER_TITLES: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct HistoryTurn {
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub actor_type: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub occurred_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlotEvidence {
    pub token: String,
    pub occurrence: u32,
    pub meaning: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Evidence {
    pub knowledge_id: String,
    pub version: u32,
    pub title: String,
    pub kind: String,
    pub trigger: String,
    pub content: String,
    pub conditions: Vec<String>,
    pub constraints: Vec<String>,
    pub notes: String,
    pub variables: Vec<String>,
    pub risk_flags: Vec<String>,
    pub application_mode: String,
    pub template_mode: String,
    pub intent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot_map: Option<Vec<SlotEvidence>>,
}

fn bounded_text(value: &str, limit: usize) -> String {
    let trimmed = value.trim();
    if trimmed.chars().count() <= limit {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(limit).collect();
        out.push('…');
        out
    }
}

fn bounded_list(values: &[String], items: usize, chars: usize) -> Vec<String> {
    values
        .iter()
        .filter(|item| !item.trim().is_empty())
        .take(items)
        .map(|item| bounded_text(item, chars))
        .collect()
}

fn slot_evidence(unit: &KnowledgeUnit) -> Option<Vec<SlotEvidence>> {
    let raw = unit.params.get("slot_map")?.as_array()?;
    let slots: Vec<SlotEvidence> = raw
        .iter()
        .filter_map(|item| {
            let object = item.as_object()?;
            let token = object.get("token")?.as_str()?.to_string();
            let occurrence = object.get("occurrence")?.as_u64().unwrap_or(1) as u32;
            let meaning = object.get("meaning")?.as_str()?.to_string();
            Some(SlotEvidence {
                token: token.chars().take(20).collect(),
                occurrence,
                meaning: meaning.chars().take(120).collect(),
            })
        })
        .take(6)
        .collect();
    (!slots.is_empty()).then_some(slots)
}

pub fn knowledge_evidence(units: &[KnowledgeUnit]) -> Vec<Evidence> {
    units
        .iter()
        .map(|unit| Evidence {
            knowledge_id: bounded_text(&unit.knowledge_id, 200),
            version: unit.version,
            title: bounded_text(&unit.title, 300),
            kind: unit.kind.clone(),
            trigger: bounded_text(&unit.trigger, 500),
            content: bounded_text(&unit.content, MAX_EVIDENCE_TEXT),
            conditions: bounded_list(&unit.conditions, MAX_EVIDENCE_LIST_ITEMS, MAX_FACT_TEXT),
            constraints: bounded_list(&unit.constraints, MAX_EVIDENCE_LIST_ITEMS, MAX_FACT_TEXT),
            notes: bounded_text(&unit.notes, 1000),
            variables: bounded_list(&unit.variables, MAX_EVIDENCE_LIST_ITEMS, 200),
            risk_flags: bounded_list(&unit.risk_flags, MAX_EVIDENCE_LIST_ITEMS, 200),
            application_mode: unit.application_mode.clone(),
            template_mode: unit.template_mode.clone(),
            intent: unit.intent.clone(),
            slot_map: slot_evidence(unit),
        })
        .collect()
}

fn needs_history_context(message: &str) -> bool {
    let text = message.trim();
    if text.is_empty() || detect_topic(text).is_none() {
        return true;
    }
    if text.chars().count() <= 12 {
        return true;
    }
    ["那", "这个", "那个", "它", "上次", "还是", "呢"]
        .iter()
        .any(|cue| text.contains(cue))
}

pub fn retrieval_query(message: &str, history: &[HistoryTurn], facts: &[Value]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !message.trim().is_empty() {
        parts.push(message.trim().to_string());
    }
    let customer_texts: Vec<&str> = history
        .iter()
        .filter(|item| item.actor_type == "customer")
        .map(|item| item.text.trim())
        .filter(|text| !text.is_empty())
        .collect();
    if needs_history_context(message) {
        let start = customer_texts.len().saturating_sub(3);
        for text in customer_texts.iter().skip(start) {
            if !parts.iter().any(|part| part == *text) {
                parts.push((*text).to_string());
            }
        }
    }
    let mut titles: Vec<String> = Vec::new();
    for fact in facts {
        if fact.get("kind").and_then(Value::as_str) != Some("order") {
            continue;
        }
        let Some(items) = fact.get("items").and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let Some(title) = item.get("title").and_then(Value::as_str) else {
                continue;
            };
            let title = title.trim();
            if !title.is_empty() && !titles.iter().any(|existing| existing == title) {
                titles.push(title.to_string());
            }
        }
    }
    for title in titles.into_iter().take(MAX_ORDER_TITLES) {
        if !parts.iter().any(|part| part == &title) {
            parts.push(title);
        }
    }
    parts.join(" ")
}
