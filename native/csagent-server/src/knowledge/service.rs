use csagent_proto::{new_id, now_rfc3339};
use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::infra::{SqliteStore, StoreError};
use crate::knowledge::{KnowledgePack, KnowledgeUnit};

#[derive(Debug, Error)]
pub enum KnowledgeServiceError {
    #[error("knowledge not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("version conflict: {0}")]
    VersionConflict(String),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

impl KnowledgeServiceError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::NotFound(_) => 404,
            Self::Conflict(_) | Self::VersionConflict(_) => 409,
            Self::Validation(_) | Self::Store(_) => 400,
        }
    }
}

const BASE_VERSION_KEY: &str = "base_pack_version";
const BASE_SOURCE_KEY: &str = "base_pack_source";
const BASE_GENERATED_KEY: &str = "base_pack_generated_at";

#[derive(Clone)]
pub struct KnowledgeService {
    store: SqliteStore,
    base_version: String,
    base_source: Option<String>,
}

impl KnowledgeService {
    pub fn new(
        store: SqliteStore,
        base_pack: &KnowledgePack,
    ) -> Result<Self, KnowledgeServiceError> {
        store.seed_knowledge_units(&base_pack.units)?;
        let base_version = match store.get_meta(BASE_VERSION_KEY)? {
            Some(value) => value,
            None => {
                store.set_meta(BASE_VERSION_KEY, &base_pack.pack_version)?;
                base_pack.pack_version.clone()
            }
        };
        let base_source = match store.get_meta(BASE_SOURCE_KEY)? {
            Some(value) => Some(value),
            None => {
                if let Some(source) = &base_pack.source {
                    store.set_meta(BASE_SOURCE_KEY, source)?;
                }
                base_pack.source.clone()
            }
        };
        if store.get_meta(BASE_GENERATED_KEY)?.is_none() {
            if let Some(generated) = &base_pack.generated_at {
                store.set_meta(BASE_GENERATED_KEY, generated)?;
            }
        }
        if store.get_meta("pack_revision")?.is_none() {
            store.set_meta("pack_revision", "0")?;
        }
        Ok(Self {
            store,
            base_version,
            base_source,
        })
    }

    pub fn store(&self) -> &SqliteStore {
        &self.store
    }

    pub fn pack_revision(&self) -> Result<u64, KnowledgeServiceError> {
        Ok(self
            .store
            .get_meta("pack_revision")?
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0))
    }

    pub fn build_pack(&self) -> Result<KnowledgePack, KnowledgeServiceError> {
        let units = self.store.list_knowledge_units(Some("published"), None)?;
        let revision = self.pack_revision()?;
        let pack_version = if revision > 0 {
            format!("{}-r{revision}", self.base_version)
        } else {
            self.base_version.clone()
        };
        Ok(KnowledgePack::from_units(
            pack_version,
            Some(now_rfc3339()),
            self.base_source.clone(),
            units,
        ))
    }

    pub fn list_units(
        &self,
        status: Option<&str>,
        tenant_id: Option<&str>,
    ) -> Result<Vec<KnowledgeUnit>, KnowledgeServiceError> {
        Ok(self.store.list_knowledge_units(status, tenant_id)?)
    }

    pub fn get_unit(
        &self,
        knowledge_id: &str,
    ) -> Result<Option<KnowledgeUnit>, KnowledgeServiceError> {
        Ok(self.store.get_knowledge_unit(knowledge_id)?)
    }

    pub fn history(&self, knowledge_id: &str) -> Result<Vec<Value>, KnowledgeServiceError> {
        Ok(self.store.get_knowledge_history(knowledge_id)?)
    }

    pub fn list_proposals(
        &self,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Value>, KnowledgeServiceError> {
        Ok(self.store.list_knowledge_proposals(status, limit)?)
    }

    pub fn import_payload(
        &self,
        payload: &Value,
        auto_publish: bool,
    ) -> Result<Value, KnowledgeServiceError> {
        let source_file = payload
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("knowledge_pack.json")
            .to_string();
        let raw_units = if let Some(units) = payload.get("units").and_then(Value::as_array) {
            units.clone()
        } else if payload.is_array() {
            payload.as_array().cloned().unwrap_or_default()
        } else {
            return Err(KnowledgeServiceError::Validation(
                "payload must be a knowledge pack with units or an array of units".to_string(),
            ));
        };
        let mut units = Vec::with_capacity(raw_units.len());
        for raw in raw_units {
            let mut value = raw;
            if let Some(object) = value.as_object_mut() {
                if object
                    .get("knowledge_id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| id.trim().is_empty())
                {
                    object.insert(
                        "knowledge_id".to_string(),
                        Value::String(format!("kn_{}", uuid::Uuid::new_v4().simple())),
                    );
                }
            }
            let unit: KnowledgeUnit = serde_json::from_value(value).map_err(|error| {
                KnowledgeServiceError::Validation(format!("invalid knowledge unit: {error}"))
            })?;
            if unit.title.trim().is_empty() {
                return Err(KnowledgeServiceError::Validation(
                    "knowledge title is required".to_string(),
                ));
            }
            units.push(unit);
        }
        self.import_units(&units, auto_publish, &source_file)
    }

    pub fn import_units(
        &self,
        units: &[KnowledgeUnit],
        auto_publish: bool,
        source_file: &str,
    ) -> Result<Value, KnowledgeServiceError> {
        let mut knowledge_ids = Vec::new();
        let mut proposal_ids = Vec::new();
        let mut skipped_count = 0usize;
        let mut new_drafts = 0usize;
        let mut updated_count = 0usize;
        let mut published_count = 0usize;
        let mut kind_counts = Map::new();
        let mut clarification_count = 0usize;
        for unit in units {
            let kind_key = if unit.kind.trim().is_empty() {
                "unknown".to_string()
            } else {
                unit.kind.clone()
            };
            let count = kind_counts
                .get(&kind_key)
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            kind_counts.insert(kind_key.clone(), Value::Number(count.into()));
            if kind_key == "clarification" || unit.kind.contains("澄清") {
                clarification_count += 1;
            }
            let existing = match self.store.get_knowledge_unit(&unit.knowledge_id)? {
                Some(existing) => Some(existing),
                None => match unit.source_key.as_deref() {
                    Some(source_key) if !source_key.is_empty() => self
                        .store
                        .find_knowledge_by_source_key(&unit.tenant_id, source_key)?,
                    _ => None,
                },
            };
            match existing {
                None => {
                    let mut candidate = unit.clone();
                    candidate.status = if auto_publish {
                        "published".to_string()
                    } else {
                        "draft".to_string()
                    };
                    candidate.version = 1;
                    candidate.created_at = None;
                    let saved = self.store.save_knowledge_unit(&candidate)?;
                    knowledge_ids.push(saved.knowledge_id.clone());
                    if auto_publish {
                        published_count += 1;
                        self.store.bump_knowledge_revision()?;
                    } else {
                        new_drafts += 1;
                    }
                }
                Some(existing) if existing.status == "published" => {
                    if unit.content_equals(&existing) {
                        skipped_count += 1;
                        knowledge_ids.push(existing.knowledge_id.clone());
                        continue;
                    }
                    let mut proposed = unit.clone();
                    proposed.knowledge_id = existing.knowledge_id.clone();
                    proposed.status = "draft".to_string();
                    proposed.version = existing.version;
                    proposed.created_at = existing.created_at.clone();
                    proposed.source_key = existing.source_key.clone();
                    let proposal = self.create_proposal(&json!({
                        "operation": "update",
                        "base_knowledge_id": existing.knowledge_id,
                        "expected_version": existing.version,
                        "reason": "knowledge import content changed; approval required before publishing",
                        "proposed_payload": proposed,
                    }))?;
                    if let Some(id) = proposal.get("proposal_id").and_then(Value::as_str) {
                        proposal_ids.push(id.to_string());
                    }
                    knowledge_ids.push(existing.knowledge_id.clone());
                }
                Some(existing) => {
                    if !unit.content_equals(&existing) {
                        updated_count += 1;
                    }
                    let mut candidate = unit.clone();
                    candidate.knowledge_id = existing.knowledge_id.clone();
                    candidate.status = "draft".to_string();
                    candidate.version = existing.version;
                    candidate.created_at = existing.created_at.clone();
                    let saved = self.store.save_knowledge_unit(&candidate)?;
                    knowledge_ids.push(saved.knowledge_id.clone());
                    if auto_publish {
                        self.approve_imported(&saved.knowledge_id, "importer")?;
                        published_count += 1;
                    }
                }
            }
        }
        let total = knowledge_ids.len();
        Ok(json!({
            "source_file": source_file,
            "imported_count": total,
            "kind_counts": kind_counts,
            "clarification_count": clarification_count,
            "knowledge_ids": knowledge_ids,
            "skipped_count": skipped_count,
            "updated_count": new_drafts + updated_count,
            "published_count": published_count,
            "proposal_ids": proposal_ids,
        }))
    }

    #[allow(clippy::needless_late_init)]
    pub fn create_proposal(&self, request: &Value) -> Result<Value, KnowledgeServiceError> {
        let operation = request
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !matches!(operation.as_str(), "create" | "update" | "archive") {
            return Err(KnowledgeServiceError::Validation(
                "operation must be create, update or archive".to_string(),
            ));
        }
        let mut tenant_id = request
            .get("tenant_id")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_string();
        let mut base_id: Option<String> = None;
        let mut expected_version: Option<i64> = None;
        let proposed: KnowledgeUnit;
        if operation == "create" {
            let title = request
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if title.is_empty() {
                return Err(KnowledgeServiceError::Validation(
                    "title is required".to_string(),
                ));
            }
            let content = request
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if content.is_empty() {
                return Err(KnowledgeServiceError::Validation(
                    "content is required".to_string(),
                ));
            }
            let mut object = request.as_object().cloned().unwrap_or_default();
            object.insert(
                "knowledge_id".to_string(),
                Value::String(format!("kn_{}", uuid::Uuid::new_v4().simple())),
            );
            object.insert("tenant_id".to_string(), Value::String(tenant_id.clone()));
            object.insert("title".to_string(), Value::String(title));
            object.insert("content".to_string(), Value::String(content));
            object.insert("status".to_string(), Value::String("draft".to_string()));
            object.insert("version".to_string(), Value::Number(1.into()));
            object.remove("proposal_id");
            proposed = serde_json::from_value(Value::Object(object)).map_err(|error| {
                KnowledgeServiceError::Validation(format!("invalid knowledge unit: {error}"))
            })?;
        } else {
            let base_id_value = request
                .get("base_knowledge_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if base_id_value.is_empty() {
                return Err(KnowledgeServiceError::Validation(
                    "base_knowledge_id is required".to_string(),
                ));
            }
            let base = self
                .store
                .get_knowledge_unit(&base_id_value)?
                .ok_or_else(|| {
                    KnowledgeServiceError::NotFound("base knowledge not found".to_string())
                })?;
            tenant_id = base.tenant_id.clone();
            base_id = Some(base.knowledge_id.clone());
            if let Some(raw_expected) = request.get("expected_version").and_then(Value::as_i64) {
                if raw_expected != base.version as i64 {
                    return Err(KnowledgeServiceError::VersionConflict(
                        "knowledge version has changed".to_string(),
                    ));
                }
                expected_version = Some(raw_expected);
            }
            let mut merged = if let Some(payload) = request
                .get("proposed_payload")
                .filter(|value| value.is_object())
            {
                payload.clone()
            } else {
                serde_json::to_value(&base)
                    .map_err(|error| KnowledgeServiceError::Validation(error.to_string()))?
            };
            if let Some(object) = merged.as_object_mut() {
                if request
                    .get("proposed_payload")
                    .filter(|value| value.is_object())
                    .is_none()
                {
                    if let Some(request_object) = request.as_object() {
                        for (key, value) in request_object {
                            if matches!(
                                key.as_str(),
                                "operation"
                                    | "base_knowledge_id"
                                    | "expected_version"
                                    | "reason"
                                    | "evidence_event_ids"
                                    | "proposed_payload"
                            ) || value.is_null()
                            {
                                continue;
                            }
                            object.insert(key.clone(), value.clone());
                        }
                    }
                }
                object.insert(
                    "knowledge_id".to_string(),
                    Value::String(base.knowledge_id.clone()),
                );
                object.insert(
                    "tenant_id".to_string(),
                    Value::String(base.tenant_id.clone()),
                );
                if let Some(source_key) = &base.source_key {
                    object.insert("source_key".to_string(), Value::String(source_key.clone()));
                }
                if operation == "update" {
                    let title = if request
                        .get("proposed_payload")
                        .filter(|value| value.is_object())
                        .is_none()
                    {
                        request
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .unwrap_or(&base.title)
                            .to_string()
                    } else {
                        object
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .unwrap_or(&base.title)
                            .to_string()
                    };
                    object.insert("title".to_string(), Value::String(title));
                    object.insert("status".to_string(), Value::String("draft".to_string()));
                    object.insert("version".to_string(), Value::Number(base.version.into()));
                    if let Some(created_at) = &base.created_at {
                        object.insert("created_at".to_string(), Value::String(created_at.clone()));
                    }
                } else {
                    object.insert("status".to_string(), Value::String("archived".to_string()));
                }
            }
            proposed = serde_json::from_value(merged).map_err(|error| {
                KnowledgeServiceError::Validation(format!("invalid knowledge unit: {error}"))
            })?;
        }
        let proposal_id = new_id("knp");
        let created_at = now_rfc3339();
        let reason = request
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let evidence = request
            .get("evidence_event_ids")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let proposed_payload = serde_json::to_value(&proposed)
            .map_err(|error| KnowledgeServiceError::Validation(error.to_string()))?;
        self.store.insert_knowledge_proposal(
            &proposal_id,
            &tenant_id,
            &operation,
            "proposed",
            base_id.as_deref(),
            &proposed_payload,
            &reason,
            &evidence,
            expected_version,
            &created_at,
            None,
            None,
            None,
        )?;
        self.store.add_audit(
            "knowledge-workflow",
            "knowledge.proposal_created",
            "knowledge_proposal",
            &proposal_id,
            &json!({"operation": operation, "title": proposed.title}),
        )?;
        self.store
            .get_knowledge_proposal(&proposal_id)?
            .ok_or_else(|| KnowledgeServiceError::NotFound("proposal not found".to_string()))
    }

    #[allow(clippy::needless_late_init)]
    pub fn approve_proposal(
        &self,
        proposal_id: &str,
        decided_by: &str,
    ) -> Result<Value, KnowledgeServiceError> {
        let proposal = self
            .store
            .get_knowledge_proposal(proposal_id)?
            .ok_or_else(|| KnowledgeServiceError::NotFound("proposal not found".to_string()))?;
        if proposal.get("status").and_then(Value::as_str) != Some("proposed") {
            return Err(KnowledgeServiceError::Conflict(
                "proposal has already been decided".to_string(),
            ));
        }
        let operation = proposal
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut proposed_value = proposal
            .get("proposed_payload")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let saved: KnowledgeUnit;
        match operation {
            "create" => {
                if let Some(object) = proposed_value.as_object_mut() {
                    object.insert("status".to_string(), Value::String("published".to_string()));
                }
                let proposed: KnowledgeUnit = serde_json::from_value(proposed_value)
                    .map_err(|error| KnowledgeServiceError::Validation(error.to_string()))?;
                saved = self.store.save_knowledge_unit(&proposed)?;
            }
            "update" => {
                let base_id = proposal
                    .get("base_knowledge_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        KnowledgeServiceError::Validation(
                            "base_knowledge_id is required".to_string(),
                        )
                    })?;
                let base = self.store.get_knowledge_unit(base_id)?.ok_or_else(|| {
                    KnowledgeServiceError::NotFound("base knowledge not found".to_string())
                })?;
                if let Some(expected) = proposal.get("expected_version").and_then(Value::as_i64) {
                    if expected != base.version as i64 {
                        return Err(KnowledgeServiceError::VersionConflict(
                            "knowledge version has changed".to_string(),
                        ));
                    }
                }
                let mut proposed: KnowledgeUnit = serde_json::from_value(proposed_value.clone())
                    .map_err(|error| KnowledgeServiceError::Validation(error.to_string()))?;
                proposed.knowledge_id = base.knowledge_id.clone();
                proposed.source_key = base.source_key.clone();
                proposed.status = "published".to_string();
                proposed.created_at = base.created_at.clone();
                saved = self.store.save_knowledge_unit(&proposed)?;
            }
            "archive" => {
                let base_id = proposal
                    .get("base_knowledge_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        KnowledgeServiceError::Validation(
                            "base_knowledge_id is required".to_string(),
                        )
                    })?;
                let base = self.store.get_knowledge_unit(base_id)?.ok_or_else(|| {
                    KnowledgeServiceError::NotFound("base knowledge not found".to_string())
                })?;
                let mut archived = base.clone();
                archived.status = "archived".to_string();
                saved = self.store.save_knowledge_unit(&archived)?;
            }
            _ => {
                return Err(KnowledgeServiceError::Validation(
                    "unsupported proposal operation".to_string(),
                ));
            }
        }
        self.store.bump_knowledge_revision()?;
        let updated = self.store.update_knowledge_proposal_status(
            proposal_id,
            "approved",
            decided_by,
            Some(&saved.knowledge_id),
        )?;
        self.store.add_audit(
            decided_by,
            "knowledge.proposal_approved",
            "knowledge_proposal",
            proposal_id,
            &json!({"knowledge_id": saved.knowledge_id, "version": saved.version}),
        )?;
        updated.ok_or_else(|| KnowledgeServiceError::NotFound("proposal not found".to_string()))
    }

    pub fn reject_proposal(
        &self,
        proposal_id: &str,
        reason: &str,
        decided_by: &str,
    ) -> Result<Value, KnowledgeServiceError> {
        let proposal = self
            .store
            .get_knowledge_proposal(proposal_id)?
            .ok_or_else(|| KnowledgeServiceError::NotFound("proposal not found".to_string()))?;
        if proposal.get("status").and_then(Value::as_str) != Some("proposed") {
            return Err(KnowledgeServiceError::Conflict(
                "proposal has already been decided".to_string(),
            ));
        }
        let updated = self.store.update_knowledge_proposal_status(
            proposal_id,
            "rejected",
            decided_by,
            None,
        )?;
        self.store.add_audit(
            decided_by,
            "knowledge.proposal_rejected",
            "knowledge_proposal",
            proposal_id,
            &json!({"reason": reason}),
        )?;
        updated.ok_or_else(|| KnowledgeServiceError::NotFound("proposal not found".to_string()))
    }

    pub fn approve_imported(
        &self,
        knowledge_id: &str,
        decided_by: &str,
    ) -> Result<KnowledgeUnit, KnowledgeServiceError> {
        let unit = self
            .store
            .get_knowledge_unit(knowledge_id)?
            .ok_or_else(|| KnowledgeServiceError::NotFound("knowledge not found".to_string()))?;
        if unit.status == "published" {
            return Ok(unit);
        }
        let mut published = unit;
        published.status = "published".to_string();
        let saved = self.store.save_knowledge_unit(&published)?;
        self.store.bump_knowledge_revision()?;
        self.store.add_audit(
            decided_by,
            "knowledge.imported_approved",
            "knowledge_unit",
            &saved.knowledge_id,
            &json!({"version": saved.version}),
        )?;
        Ok(saved)
    }

    pub fn approve_batch(
        &self,
        knowledge_ids: &[String],
        source_file: Option<&str>,
        include_all_matching_drafts: bool,
    ) -> Result<Value, KnowledgeServiceError> {
        let mut target_ids: Vec<String> = Vec::new();
        for id in knowledge_ids {
            if !target_ids.iter().any(|existing| existing == id) {
                target_ids.push(id.clone());
            }
        }
        if include_all_matching_drafts {
            if let Some(source_file) = source_file {
                for unit in self.store.list_knowledge_units(Some("draft"), None)? {
                    let matches = unit
                        .source
                        .as_ref()
                        .is_some_and(|source| source.file_name == source_file);
                    if matches
                        && !target_ids
                            .iter()
                            .any(|existing| existing == &unit.knowledge_id)
                    {
                        target_ids.push(unit.knowledge_id.clone());
                    }
                }
            }
        }
        let mut approved = Vec::new();
        let mut skipped = Vec::new();
        for id in target_ids {
            match self.approve_imported(&id, "operator") {
                Ok(unit) => approved.push(unit.knowledge_id),
                Err(_) => skipped.push(id),
            }
        }
        Ok(json!({
            "approved_count": approved.len(),
            "approved_ids": approved,
            "skipped_ids": skipped,
        }))
    }
}
