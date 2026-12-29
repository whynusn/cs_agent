use crate::infra::SqliteStore;
use crate::workflow::ports::DecisionPublisher;
use crate::workflow::types::{DecisionRequest, DecisionResponse};

impl DecisionPublisher for SqliteStore {
    fn publish(
        &self,
        request: &DecisionRequest,
        response: &DecisionResponse,
    ) -> Result<(), String> {
        let request_json = serde_json::to_string(request).map_err(|error| error.to_string())?;
        let response_json = serde_json::to_string(response).map_err(|error| error.to_string())?;
        self.save_decision(
            &response.decision_id,
            request.conversation_id.as_deref(),
            request.shop_id.as_deref(),
            response.action.as_str(),
            &request_json,
            &response_json,
        )
        .map_err(|error| error.to_string())
    }
}
