use crate::{
    AttemptId, CorrelationId, EvidenceLink, KnowledgeId, KnowledgeKind, OperationId, RevisionId,
    SnapshotId, TraceId, ViewSpecId,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum DetailLevel {
    L0,
    #[default]
    L1,
    L2,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "selector", content = "snapshot", rename_all = "snake_case")]
pub enum SnapshotSelector {
    #[default]
    Latest,
    At(SnapshotId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    pub max_tokens_estimate: u32,
    pub max_bytes: u64,
    pub max_items: u32,
    pub max_relations: u32,
    pub max_evidence_bytes: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_tokens_estimate: 4_000,
            max_bytes: 256_000,
            max_items: 20,
            max_relations: 50,
            max_evidence_bytes: 16_384,
        }
    }
}

impl Budget {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_tokens_estimate == 0
            || self.max_bytes == 0
            || self.max_items == 0
            || self.max_evidence_bytes == 0
        {
            return Err("token, byte, item and evidence budgets must be positive".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDetail {
    pub knowledge: DetailLevel,
    pub evidence: DetailLevel,
    pub trace: DetailLevel,
    pub view: DetailLevel,
}

impl Default for OutputDetail {
    fn default() -> Self {
        Self {
            knowledge: DetailLevel::L1,
            evidence: DetailLevel::L1,
            trace: DetailLevel::L0,
            view: DetailLevel::L0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuerySpec {
    pub text: String,
    pub snapshot: SnapshotSelector,
    pub as_of_recorded: Option<DateTime<Utc>>,
    pub valid_at: Option<DateTime<Utc>>,
    pub relation_allowlist: Vec<String>,
    pub max_depth: u16,
    pub budget: Budget,
    pub detail: OutputDetail,
    pub cursor: Option<String>,
}

impl QuerySpec {
    pub fn for_text(text: impl Into<String>, max_items: u32) -> Self {
        Self {
            text: text.into(),
            snapshot: SnapshotSelector::Latest,
            as_of_recorded: None,
            valid_at: None,
            relation_allowlist: vec![],
            max_depth: 0,
            budget: Budget {
                max_items,
                ..Budget::default()
            },
            detail: OutputDetail::default(),
            cursor: None,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        self.budget.validate()?;
        if self.text.trim().is_empty() {
            return Err("query text is required for the initial text capability".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationEnvelope {
    pub operation_id: OperationId,
    pub attempt_id: AttemptId,
    pub correlation_id: CorrelationId,
    pub parent_operation_id: Option<OperationId>,
    pub idempotency_key: Option<String>,
    pub capability: String,
    pub schema_version: String,
}

impl OperationEnvelope {
    pub fn new(capability: impl Into<String>) -> Self {
        Self {
            operation_id: OperationId::new(),
            attempt_id: AttemptId::new(),
            correlation_id: CorrelationId::new(),
            parent_operation_id: None,
            idempotency_key: None,
            capability: capability.into(),
            schema_version: "gswiki.v1".into(),
        }
    }

    pub fn retry(&self) -> Self {
        let mut next = self.clone();
        next.attempt_id = AttemptId::new();
        next
    }

    pub fn child(&self, capability: impl Into<String>) -> Self {
        Self {
            operation_id: OperationId::new(),
            attempt_id: AttemptId::new(),
            correlation_id: self.correlation_id.clone(),
            parent_operation_id: Some(self.operation_id.clone()),
            idempotency_key: None,
            capability: capability.into(),
            schema_version: self.schema_version.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeItem {
    pub knowledge_id: KnowledgeId,
    pub revision_id: RevisionId,
    pub kind: KnowledgeKind,
    pub title: String,
    pub summary: String,
    /// Support status of this claim: `unsupported`, `single_source`,
    /// `corroborated` or `well_corroborated`.
    ///
    /// A search result that cannot say how well it is supported invites the
    /// reader to treat single-witness testimony as verified fact, which is the
    /// exact failure the integrity layer exists to prevent. Absent when
    /// integrity has not been computed yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grounding: Option<String>,
    /// Composite 0..1 usability score, see `integrity::ClaimIntegrity`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usability: Option<f64>,
    /// Raw weighted reciprocal-rank fusion relevance, before ranker/dimension adjustments.
    ///
    /// This is a ranking signal, not a probability. `None` means the result came from
    /// an older retained chain that did not record retrieval provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relevance: Option<f64>,
    /// Raw RRF contributed only by direct retrieval routes (exact/fts5/vector).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_relevance: Option<f64>,
    /// Distinct retrieval routes that contributed to the raw RRF relevance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub match_routes: Vec<String>,
    /// Knowledge domains this object belongs to, primary first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    /// Current recall lifecycle for a scoped historical decision; absent for legacy search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall_status: Option<String>,
    /// What a caller should do with this result, derived from its own trust signals.
    ///
    /// The slice reports facts; an agent still has to decide whether it may assert one.
    /// Returning that decision turns a number like "0.55" into an action, so two
    /// callers cannot read the same evidence differently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceCoverage {
    pub returned: u32,
    pub omitted: u64,
    pub complete: bool,
    pub truncation_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeSlice {
    pub slice_id: String,
    pub operation_id: OperationId,
    pub snapshot_id: SnapshotId,
    pub items: Vec<KnowledgeItem>,
    pub selected_relations: Vec<KnowledgeId>,
    pub coverage: SliceCoverage,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceSet {
    pub operation_id: OperationId,
    pub snapshot_id: SnapshotId,
    pub links: Vec<EvidenceLink>,
    pub omitted: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageSummary {
    pub stage: String,
    pub sequence: u32,
    pub input_count: u64,
    pub output_count: u64,
    pub rejected_count: u64,
    pub artifact_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceSummary {
    pub trace_id: TraceId,
    pub operation_id: OperationId,
    pub snapshot_id: SnapshotId,
    pub status: String,
    pub stages: Vec<StageSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraState {
    pub position_milli: [i32; 3],
    pub target_milli: [i32; 3],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewSpec {
    pub id: ViewSpecId,
    pub snapshot_id: SnapshotId,
    pub scene_revision: String,
    pub focus: Vec<KnowledgeId>,
    pub camera: Option<CameraState>,
    pub trace_id: Option<TraceId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_do_not_create_causal_branches() {
        let root = OperationEnvelope::new("search");
        let retry = root.retry();
        assert_eq!(retry.operation_id, root.operation_id);
        assert_ne!(retry.attempt_id, root.attempt_id);
        let child = root.child("expand");
        assert_eq!(child.parent_operation_id, Some(root.operation_id));
        assert_eq!(child.correlation_id, root.correlation_id);
    }

    #[test]
    fn pinned_snapshot_serializes_as_a_tagged_value() {
        let selector = SnapshotSelector::At(SnapshotId::new());
        let json = serde_json::to_string(&selector).unwrap();
        let decoded: SnapshotSelector = serde_json::from_str(&json).unwrap();
        assert_eq!(selector, decoded);
    }

    #[test]
    fn default_view_contract_has_no_splat_payload() {
        let view = ViewSpec {
            id: ViewSpecId::new(),
            snapshot_id: SnapshotId::new(),
            scene_revision: "scene-test".into(),
            focus: vec![],
            camera: None,
            trace_id: None,
        };
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("splat"));
        assert!(!json.contains("covariance"));
    }
}
