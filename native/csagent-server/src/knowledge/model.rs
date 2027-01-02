use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum KnowledgeError {
    #[error("failed to read knowledge pack {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid knowledge pack JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceRef {
    pub file_name: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub source_text: String,
}

fn default_tenant() -> String {
    "default".to_string()
}

fn default_domain() -> String {
    "customer_service".to_string()
}

fn default_status() -> String {
    "draft".to_string()
}

fn default_version() -> u32 {
    1
}

fn default_application_mode() -> String {
    "contextual".to_string()
}

fn default_template_mode() -> String {
    "none".to_string()
}

fn default_layer() -> String {
    "shop_rule".to_string()
}

fn default_priority() -> i32 {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KnowledgeUnit {
    pub knowledge_id: String,
    #[serde(default = "default_tenant")]
    pub tenant_id: String,
    #[serde(default = "default_domain")]
    pub domain: String,
    #[serde(default)]
    pub shop_ids: Vec<String>,
    #[serde(default)]
    pub product_ids: Vec<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub trigger: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub conditions: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub variables: Vec<String>,
    #[serde(default)]
    pub risk_flags: Vec<String>,
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default)]
    pub source: Option<SourceRef>,
    #[serde(default)]
    pub source_key: Option<String>,
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default = "default_application_mode")]
    pub application_mode: String,
    #[serde(default = "default_template_mode")]
    pub template_mode: String,
    #[serde(default)]
    pub intent: String,
    #[serde(default = "default_layer")]
    pub layer: String,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default)]
    pub params: Map<String, Value>,
}

impl KnowledgeUnit {
    /// Content identity used for versioning: status and bookkeeping fields do
    /// not create a new content version.
    pub fn content_fingerprint(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(object) = value.as_object_mut() {
            for key in [
                "knowledge_id",
                "version",
                "status",
                "created_at",
                "source_key",
            ] {
                object.remove(key);
            }
        }
        value
    }

    pub fn content_equals(&self, other: &KnowledgeUnit) -> bool {
        self.content_fingerprint() == other.content_fingerprint()
    }

    pub fn is_published(&self) -> bool {
        self.status == "published"
    }

    pub fn is_contextual(&self) -> bool {
        self.application_mode == "contextual"
    }

    pub fn is_always_on(&self) -> bool {
        self.application_mode == "always_on"
    }

    pub fn requires_return_unlock(&self) -> bool {
        self.param_bool("requires_return_unlock").unwrap_or(false)
    }

    pub fn param_bool(&self, key: &str) -> Option<bool> {
        self.params.get(key).and_then(Value::as_bool)
    }

    pub fn param_i64(&self, key: &str) -> Option<i64> {
        self.params.get(key).and_then(Value::as_i64)
    }

    pub fn param_str(&self, key: &str) -> Option<&str> {
        self.params.get(key).and_then(Value::as_str)
    }

    pub fn param_i64_list(&self, key: &str) -> Option<Vec<i64>> {
        let values = self.params.get(key)?.as_array()?;
        let mut result = Vec::with_capacity(values.len());
        for value in values {
            result.push(value.as_i64()?);
        }
        Some(result)
    }

    pub fn param_str_list(&self, key: &str) -> Vec<String> {
        self.params
            .get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn param_intent_bands(&self, key: &str) -> Option<BTreeMap<String, [i64; 2]>> {
        let object = self.params.get(key)?.as_object()?;
        let mut result = BTreeMap::new();
        for (intent, raw) in object {
            let pair = raw.as_array()?;
            if pair.len() != 2 {
                continue;
            }
            let lo = pair[0].as_i64()?;
            let hi = pair[1].as_i64()?;
            result.insert(intent.clone(), [lo, hi]);
        }
        Some(result)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KnowledgePack {
    #[serde(default)]
    pub pack_version: String,
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub units: Vec<KnowledgeUnit>,
}

impl KnowledgePack {
    pub fn from_json_str(raw: &str) -> Result<Self, KnowledgeError> {
        Ok(serde_json::from_str(raw)?)
    }

    pub fn from_units(
        pack_version: String,
        generated_at: Option<String>,
        source: Option<String>,
        units: Vec<KnowledgeUnit>,
    ) -> Self {
        Self {
            pack_version,
            generated_at,
            source,
            units,
        }
    }

    pub fn load(path: &Path) -> Result<Self, KnowledgeError> {
        let raw = fs::read_to_string(path).map_err(|source| KnowledgeError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::from_json_str(&raw)
    }

    pub fn visible_units(
        &self,
        tenant_id: &str,
        shop_id: Option<&str>,
        product_ids: &[String],
    ) -> Vec<KnowledgeUnit> {
        self.units
            .iter()
            .filter(|unit| unit.tenant_id == tenant_id)
            .filter(|unit| unit.is_published())
            .filter(|unit| {
                shop_id.is_none_or(|shop| {
                    unit.shop_ids.is_empty() || unit.shop_ids.iter().any(|s| s == shop)
                })
            })
            .filter(|unit| {
                unit.product_ids.is_empty()
                    || product_ids
                        .iter()
                        .any(|product| unit.product_ids.contains(product))
            })
            .cloned()
            .collect()
    }

    pub fn published_units(&self) -> Vec<KnowledgeUnit> {
        self.units
            .iter()
            .filter(|unit| unit.is_published())
            .cloned()
            .collect()
    }
}
