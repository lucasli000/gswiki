use crate::Result;
use chrono::{DateTime, Utc};
use gswiki_domain::{ArtifactRef, OperationId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    ObservableOnly,
    ProviderRaw,
    SelfReported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionKind {
    ModelRequest,
    ModelResponse,
    ToolCall,
    ToolResult,
    ClientCitation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionEvent {
    pub sequence: u64,
    pub kind: InteractionKind,
    pub observed_at: DateTime<Utc>,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionRecord {
    pub operation_id: OperationId,
    pub provider: String,
    pub model: String,
    pub capture_mode: CaptureMode,
    pub events: Vec<ExecutionEvent>,
}

impl ExecutionRecord {
    pub fn validate(&self) -> bool {
        self.events
            .iter()
            .enumerate()
            .all(|(index, event)| event.sequence == index as u64)
    }

    pub fn put(&self, artifacts: &crate::ArtifactStore) -> Result<ArtifactRef> {
        let bytes = serde_json::to_vec(self)?;
        artifacts.put(&bytes, "application/vnd.gswiki.execution+json")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let record: Self = serde_json::from_slice(bytes)?;
        if !record.validate() {
            return Err(crate::EngineError::InvalidData(
                "execution event sequence is not contiguous".into(),
            ));
        }
        Ok(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_sequence_is_checked() {
        let record = ExecutionRecord {
            operation_id: OperationId::new(),
            provider: "test".into(),
            model: "test-model".into(),
            capture_mode: CaptureMode::ObservableOnly,
            events: vec![ExecutionEvent {
                sequence: 2,
                kind: InteractionKind::ModelResponse,
                observed_at: Utc::now(),
                payload: serde_json::json!({"ok": true}),
            }],
        };
        assert!(!record.validate());
    }
}
