use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::knowledge::KnowledgeUnit;

fn default_policy_version() -> String {
    "derived-v1".to_string()
}

fn default_ladder() -> Vec<i64> {
    vec![25, 50, 100, 200, 300, 500, 600]
}

fn default_max_chars() -> usize {
    200
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolicyPack {
    #[serde(default = "default_policy_version")]
    pub version: String,
    #[serde(default = "default_ladder")]
    pub ladder: Vec<i64>,
    #[serde(default)]
    pub intent_bands: BTreeMap<String, [i64; 2]>,
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    #[serde(default)]
    pub forbidden_phrases: Vec<String>,
    #[serde(default)]
    pub preferred_alternative: String,
    #[serde(default = "default_true")]
    pub forbid_amount_fabrication: bool,
    #[serde(default = "default_true")]
    pub forbid_proactive_return: bool,
}

impl Default for PolicyPack {
    fn default() -> Self {
        Self {
            version: default_policy_version(),
            ladder: default_ladder(),
            intent_bands: BTreeMap::new(),
            max_chars: default_max_chars(),
            forbidden_phrases: Vec::new(),
            preferred_alternative: String::new(),
            forbid_amount_fabrication: true,
            forbid_proactive_return: true,
        }
    }
}

impl PolicyPack {
    pub fn from_units(units: &[KnowledgeUnit]) -> Self {
        let mut pack = Self::default();
        for unit in units {
            if let Some(ladder) = unit.param_i64_list("ladder") {
                if ladder.len() >= 2 {
                    pack.ladder = ladder;
                }
            }
            if let Some(bands) = unit.param_intent_bands("intent_bands") {
                pack.intent_bands.extend(bands);
            }
            if let Some(max_chars) = unit.param_i64("max_chars") {
                pack.max_chars = max_chars.clamp(40, 2000) as usize;
            }
            for phrase in unit.param_str_list("forbidden_phrases") {
                if !phrase.is_empty() && !pack.forbidden_phrases.contains(&phrase) {
                    pack.forbidden_phrases.push(phrase);
                }
            }
            if let Some(alternative) = unit.param_str("preferred_alternative") {
                if !alternative.is_empty() {
                    pack.preferred_alternative = alternative.to_string();
                }
            }
            if unit.param_bool("forbid_amount_fabrication") == Some(true)
                || unit.param_bool("ai_may_fill_amount") == Some(false)
            {
                pack.forbid_amount_fabrication = true;
            }
            if let Some(value) = unit.param_bool("forbid_proactive_return") {
                pack.forbid_proactive_return = value;
            }
        }
        pack
    }
}
