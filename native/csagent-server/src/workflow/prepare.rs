use crate::knowledge::retrieval_query;
use crate::knowledge::{knowledge_evidence, retrieve, select_always_on, KnowledgePack};
use crate::rules::PolicyPack;
use crate::workflow::types::{DecisionRequest, PreparedContext};

pub fn prepare(pack: &KnowledgePack, request: &DecisionRequest) -> PreparedContext {
    let visible = pack.visible_units(
        &request.tenant_id,
        request.shop_id.as_deref(),
        &request.product_ids,
    );
    let always_on = select_always_on(
        &visible,
        24,
        request.shop_id.as_deref(),
        &request.product_ids,
    );
    let policy = PolicyPack::from_units(&visible);
    let query = retrieval_query(&request.message, &request.history, &request.facts);
    let candidates = retrieve(&query, &visible, 10, false, None, 2.0);
    let evidence = knowledge_evidence(&candidates);
    PreparedContext {
        request: request.clone(),
        pack_version: pack.pack_version.clone(),
        policy,
        always_on,
        candidates,
        evidence,
        query,
    }
}
