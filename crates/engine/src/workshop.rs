//! LLM-assisted knowledge mining and cleaning workshop.
//!
//! Models receive a bounded evidence packet and submit structured proposals. Similarity is only
//! a review hint: Canonical relations are created solely from validated, evidence-backed proposals.

use crate::{
    canonical::object_row, cosine_similarity, CanonicalEngine, CommandControl, CommandReceipt,
    EngineError, EvidenceChain, EvidenceService, OrganizationReport, OrganizerService, PruneMode,
    Result, SearchOutcome, SearchService, Store,
};
use chrono::Utc;
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, ContentHash, EvidenceId, KnowledgeId,
    KnowledgeItem, ObjectLifecycle, ParticipantTarget, QuerySpec, RelationPayload, RevisionId,
    RoleParticipant, ValidInterval,
};
use rusqlite::{params, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkshopKind {
    Relation,
    Merge,
    Prune,
    Summary,
}

impl WorkshopKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Relation => "relation",
            Self::Merge => "merge",
            Self::Prune => "prune",
            Self::Summary => "summary",
        }
    }

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "relation" => Ok(Self::Relation),
            "merge" => Ok(Self::Merge),
            "prune" => Ok(Self::Prune),
            "summary" => Ok(Self::Summary),
            _ => Err(EngineError::InvalidData(format!(
                "unknown workshop kind {value}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Proposed,
    NeedsEvidence,
    Rejected,
    Applied,
}

impl ProposalStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::NeedsEvidence => "needs_evidence",
            Self::Rejected => "rejected",
            Self::Applied => "applied",
        }
    }

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "proposed" => Ok(Self::Proposed),
            "needs_evidence" => Ok(Self::NeedsEvidence),
            "rejected" => Ok(Self::Rejected),
            "applied" => Ok(Self::Applied),
            _ => Err(EngineError::InvalidData(format!(
                "unknown proposal status {value}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatasetSplit {
    Train,
    Validation,
    Test,
}

impl DatasetSplit {
    fn as_str(self) -> &'static str {
        match self {
            Self::Train => "train",
            Self::Validation => "validation",
            Self::Test => "test",
        }
    }

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "train" => Ok(Self::Train),
            "validation" => Ok(Self::Validation),
            "test" => Ok(Self::Test),
            _ => Err(EngineError::InvalidData(format!(
                "unknown dataset split {value}"
            ))),
        }
    }

    fn for_value(value: &str) -> Self {
        let hash = ContentHash::from_bytes(value.as_bytes());
        let hex = hash
            .as_str()
            .strip_prefix("sha256:")
            .unwrap_or(hash.as_str());
        let bucket = u8::from_str_radix(&hex[..2], 16).unwrap_or(0) % 100;
        match bucket {
            0..=69 => Self::Train,
            70..=84 => Self::Validation,
            _ => Self::Test,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityAssessment {
    pub score: f64,
    pub gate: ProposalStatus,
    pub evidence_count: u32,
    pub independent_sources: u32,
    pub target_valid: bool,
    pub duplicate_detected: bool,
    /// Model confidence is reported separately and never contributes to the quality score.
    pub model_confidence: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelEvaluation {
    pub model: String,
    pub dataset_split: DatasetSplit,
    pub total: u64,
    pub proposed: u64,
    pub needs_evidence: u64,
    pub rejected: u64,
    pub applied: u64,
    pub mean_quality: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationProposal {
    pub subject_id: KnowledgeId,
    pub object_id: KnowledgeId,
    pub predicate_id: String,
    pub rationale: String,
    pub confidence: f64,
    #[serde(default)]
    pub evidence_ids: Vec<EvidenceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CleaningAction {
    Merge {
        survivor: KnowledgeId,
        merged: KnowledgeId,
        expected_revision: RevisionId,
    },
    Prune {
        knowledge_id: KnowledgeId,
        expected_revision: RevisionId,
        mode: PruneMode,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CleaningProposal {
    pub action: CleaningAction,
    pub rationale: String,
    pub confidence: f64,
    #[serde(default)]
    pub evidence_ids: Vec<EvidenceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryProposal {
    pub knowledge_id: KnowledgeId,
    pub expected_revision: RevisionId,
    pub summary: String,
    pub rationale: String,
    pub confidence: f64,
    #[serde(default)]
    pub evidence_ids: Vec<EvidenceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryDraft {
    pub knowledge_id: KnowledgeId,
    pub expected_revision: RevisionId,
    pub current_summary: String,
    pub draft: String,
    pub method: String,
    pub status: String,
    pub evidence_ids: Vec<EvidenceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalBatchInput {
    pub model: String,
    pub actor: String,
    #[serde(default)]
    pub relations: Vec<RelationProposal>,
    #[serde(default)]
    pub cleaning: Vec<CleaningProposal>,
    #[serde(default)]
    pub summaries: Vec<SummaryProposal>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub proposal_id: String,
    pub kind: WorkshopKind,
    pub dataset_split: DatasetSplit,
    pub fingerprint: String,
    pub model: String,
    pub actor: String,
    pub payload: Value,
    pub evidence_ids: Vec<EvidenceId>,
    pub status: ProposalStatus,
    pub validation_errors: Vec<String>,
    pub quality: QualityAssessment,
    pub result: Option<Value>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalBatchOutcome {
    pub items: Vec<ProposalRecord>,
    pub duplicates: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MiningNode {
    pub item: KnowledgeItem,
    pub dataset_split: DatasetSplit,
    pub evidence: Vec<EvidenceChain>,
    pub summary_draft: Option<SummaryDraft>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairHint {
    pub subject_id: KnowledgeId,
    pub object_id: KnowledgeId,
    pub shared_terms: Vec<String>,
    pub semantic_score: Option<f64>,
    pub review_priority: f64,
    pub priority_reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MiningContext {
    pub operation: SearchOutcome,
    pub nodes: Vec<MiningNode>,
    pub pair_hints: Vec<PairHint>,
    pub diagnostics: OrganizationReport,
    pub evaluation_mode: bool,
    pub data_policy: Value,
    pub evaluations: Vec<ModelEvaluation>,
    pub proposal_contract: Value,
}

#[derive(Debug)]
pub struct WorkshopService<'a> {
    store: &'a mut Store,
}

impl<'a> WorkshopService<'a> {
    pub fn new(store: &'a mut Store) -> Self {
        Self { store }
    }

    /// Build a bounded, evidence-rich packet for an LLM. No Canonical writes occur here.
    /// Test-split nodes are hidden unless evaluation_mode is explicitly requested.
    pub fn mine(
        &mut self,
        query: &str,
        limit: u32,
        evaluation_mode: bool,
    ) -> Result<MiningContext> {
        let mut spec = QuerySpec::for_text(query, limit.clamp(1, 24));
        spec.max_depth = 1;
        let mut operation = SearchService::new(&mut *self.store).search(spec)?;
        let original_count = operation.slice.items.len();
        operation.slice.items.retain(|item| {
            evaluation_mode
                || DatasetSplit::for_value(item.knowledge_id.as_str()) != DatasetSplit::Test
        });
        let hidden = original_count - operation.slice.items.len();
        if hidden > 0 {
            operation.slice.coverage.returned = operation.slice.items.len() as u32;
            operation.slice.coverage.omitted += hidden as u64;
            operation.slice.coverage.complete = false;
            operation.slice.coverage.truncation_reason =
                Some("test split hidden to reduce evaluation leakage".into());
        }
        let diagnostics = OrganizerService::new(self.store).diagnose(20)?;
        let mut nodes = Vec::new();
        for item in &operation.slice.items {
            let evidence =
                EvidenceService::new(self.store).resolve(&item.knowledge_id, &item.revision_id)?;
            let summary_draft = if item.summary.trim().chars().count() < 8 {
                Some(self.summary_draft(&item.knowledge_id)?)
            } else {
                None
            };
            nodes.push(MiningNode {
                item: item.clone(),
                dataset_split: DatasetSplit::for_value(item.knowledge_id.as_str()),
                evidence,
                summary_draft,
            });
        }
        let pair_hints = self.pair_hints(&operation.slice.items)?;
        let evaluations = self.evaluations(evaluation_mode)?;
        Ok(MiningContext {
            operation,
            nodes,
            pair_hints,
            diagnostics,
            evaluation_mode,
            data_policy: json!({
                "pipeline": ["raw_samples", "candidate_pool", "deduplication", "quality_gate", "dataset_split", "canonical_publish", "recall_feedback", "recleaning"],
                "quality_independent_of_model_confidence": true,
                "quality_inputs": ["evidence_coverage", "independent_sources", "target_validity", "duplicate_detection"],
                "split_ratio": {"train": 0.70, "validation": 0.15, "test": 0.15},
                "leakage_guard": if evaluation_mode {
                    "test data exposed for explicit evaluation; do not tune prompts or thresholds on this response"
                } else {
                    "test-split nodes and metrics are hidden in default mining mode"
                },
                "active_learning": "pair hints near the semantic decision boundary receive higher review priority",
                "forgetting": "merge/prune preserve immutable revisions and redirect or lifecycle lineage"
            }),
            evaluations,
            proposal_contract: json!({
                "next_tools": ["knowledge_propose", "knowledge_review", "knowledge_apply"],
                "relation": {
                    "subject_id": "existing kno_ id",
                    "object_id": "existing kno_ id",
                    "predicate_id": "explicit relation predicate, not inferred by GS Wiki",
                    "rationale": "evidence-grounded explanation",
                    "confidence": "0..1; model self-confidence only, not a quality score",
                    "evidence_ids": ["existing evi_ id; at least one required"]
                },
                "cleaning": {
                    "merge": "requires exact head revision and same-meaning confirmation on apply",
                    "prune": "requires exact head revision and explicit confirmation on apply"
                },
                "summary": {
                    "knowledge_id": "existing concept or topic id",
                    "expected_revision": "current head revision",
                    "summary": "grounded 8..=500 character summary; do not add unsupported facts",
                    "rationale": "summarization and evidence choice",
                    "confidence": "0..1; model self-confidence only",
                    "evidence_ids": ["existing evi_ id; at least one required"]
                },
                "rule": "Pair hints are review candidates only. Never treat semantic similarity as a Canonical Relation."
            }),
        })
    }

    /// Generate a deterministic extractive draft without calling a model or mutating Canonical data.
    pub fn summary_draft(&mut self, knowledge_id: &KnowledgeId) -> Result<SummaryDraft> {
        let object = CanonicalEngine::new(&mut *self.store).load(knowledge_id)?;
        let revision = object.head_revision.clone().ok_or_else(|| {
            EngineError::InvalidState("summary target has no head revision".into())
        })?;
        let current_summary = canonical_summary(&object.payload).to_owned();
        let chains = EvidenceService::new(self.store).resolve(knowledge_id, &revision)?;
        let evidence_ids = chains
            .iter()
            .flat_map(|chain| {
                chain
                    .evidence
                    .iter()
                    .map(|record| record.evidence_id.clone())
            })
            .collect::<Vec<_>>();
        let evidence_text = chains
            .iter()
            .flat_map(|chain| chain.evidence.iter())
            .map(|record| record.excerpt.as_str())
            .collect::<Vec<_>>()
            .join("。");
        let source = if current_summary.trim().is_empty() {
            evidence_text
        } else if evidence_text.trim().is_empty() {
            current_summary.clone()
        } else {
            format!("{current_summary}。{evidence_text}")
        };
        let draft = extractive_summary(&source, 240);
        Ok(SummaryDraft {
            knowledge_id: knowledge_id.clone(),
            expected_revision: revision,
            current_summary,
            status: if draft.chars().count() >= 8 {
                "ready".into()
            } else {
                "insufficient_text".into()
            },
            draft,
            method: "deterministic_extractive_v1".into(),
            evidence_ids: normalized_evidence(&evidence_ids),
        })
    }

    pub fn evaluations(&self, include_test: bool) -> Result<Vec<ModelEvaluation>> {
        let mut statement = self.store.connection().prepare(
            "SELECT model,dataset_split,status,COUNT(*),
                    AVG(CAST(json_extract(validation_json,'$.quality.score') AS REAL))
             FROM canonical_workshop_proposal
             WHERE ?1 OR dataset_split<>'test'
             GROUP BY model,dataset_split,status
             ORDER BY model,dataset_split,status",
        )?;
        let rows = statement.query_map([include_test], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, f64>(4)?,
            ))
        })?;
        let mut grouped: BTreeMap<(String, String), ModelEvaluation> = BTreeMap::new();
        for row in rows {
            let (model, split, status, count, mean_quality) = row?;
            let count = count.max(0) as u64;
            let entry = grouped
                .entry((model.clone(), split.clone()))
                .or_insert_with(|| ModelEvaluation {
                    model,
                    dataset_split: DatasetSplit::from_str(&split).unwrap_or(DatasetSplit::Train),
                    total: 0,
                    proposed: 0,
                    needs_evidence: 0,
                    rejected: 0,
                    applied: 0,
                    mean_quality: 0.0,
                });
            entry.total += count;
            entry.mean_quality = if entry.total == 0 {
                0.0
            } else {
                ((entry.mean_quality * (entry.total - count) as f64) + mean_quality * count as f64)
                    / entry.total as f64
            };
            match ProposalStatus::from_str(&status)? {
                ProposalStatus::Proposed => entry.proposed += count,
                ProposalStatus::NeedsEvidence => entry.needs_evidence += count,
                ProposalStatus::Rejected => entry.rejected += count,
                ProposalStatus::Applied => entry.applied += count,
            }
        }
        Ok(grouped.into_values().collect())
    }

    pub fn propose(&mut self, input: ProposalBatchInput) -> Result<ProposalBatchOutcome> {
        if input.model.trim().is_empty()
            || input.model.chars().count() > 120
            || input.actor.trim().is_empty()
            || input.actor.chars().count() > 120
        {
            return Err(EngineError::InvalidData(
                "model and actor must contain 1..=120 characters".into(),
            ));
        }
        if input.relations.len() + input.cleaning.len() + input.summaries.len() > 100 {
            return Err(EngineError::InvalidData(
                "a proposal batch is limited to 100 items".into(),
            ));
        }
        let mut items = Vec::new();
        let mut duplicates = 0;
        for proposal in &input.relations {
            let payload = serde_json::to_value(proposal)?;
            let evidence = normalized_evidence(&proposal.evidence_ids);
            let (errors, needs_evidence) = self.validate_relation(proposal)?;
            let quality =
                self.assess_quality(&evidence, &errors, needs_evidence, proposal.confidence)?;
            if let Some(record) = self.persist_proposal(
                WorkshopKind::Relation,
                &payload,
                &evidence,
                quality,
                errors,
                &input,
            )? {
                items.push(record);
            } else {
                duplicates += 1;
            }
        }
        for proposal in &input.cleaning {
            let payload = serde_json::to_value(proposal)?;
            let evidence = normalized_evidence(&proposal.evidence_ids);
            let kind = match proposal.action {
                CleaningAction::Merge { .. } => WorkshopKind::Merge,
                CleaningAction::Prune { .. } => WorkshopKind::Prune,
            };
            let (errors, needs_evidence) = self.validate_cleaning(proposal)?;
            let quality =
                self.assess_quality(&evidence, &errors, needs_evidence, proposal.confidence)?;
            if let Some(record) =
                self.persist_proposal(kind, &payload, &evidence, quality, errors, &input)?
            {
                items.push(record);
            } else {
                duplicates += 1;
            }
        }
        for proposal in &input.summaries {
            let payload = serde_json::to_value(proposal)?;
            let evidence = normalized_evidence(&proposal.evidence_ids);
            let (errors, needs_evidence) = self.validate_summary(proposal)?;
            let quality =
                self.assess_quality(&evidence, &errors, needs_evidence, proposal.confidence)?;
            if let Some(record) = self.persist_proposal(
                WorkshopKind::Summary,
                &payload,
                &evidence,
                quality,
                errors,
                &input,
            )? {
                items.push(record);
            } else {
                duplicates += 1;
            }
        }
        Ok(ProposalBatchOutcome { items, duplicates })
    }

    pub fn list(
        &self,
        status: Option<ProposalStatus>,
        kind: Option<WorkshopKind>,
        limit: u32,
    ) -> Result<Vec<ProposalRecord>> {
        let status = status.map(ProposalStatus::as_str);
        let kind = kind.map(WorkshopKind::as_str);
        let mut statement = self.store.connection().prepare(
            "SELECT proposal_id,kind,dataset_split,fingerprint,model,actor,payload_json,evidence_json,
                    status,validation_json,result_json,created_at,updated_at
             FROM canonical_workshop_proposal
             WHERE (?1 IS NULL OR status=?1) AND (?2 IS NULL OR kind=?2)
             ORDER BY created_at DESC,proposal_id LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![status, kind, limit.clamp(1, 100)],
            proposal_from_row,
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn get(&self, proposal_id: &str) -> Result<ProposalRecord> {
        self.store
            .connection()
            .query_row(
                "SELECT proposal_id,kind,dataset_split,fingerprint,model,actor,payload_json,evidence_json,
                        status,validation_json,result_json,created_at,updated_at
                 FROM canonical_workshop_proposal WHERE proposal_id=?1",
                [proposal_id],
                proposal_from_row,
            )
            .optional()?
            .ok_or_else(|| EngineError::NotFound(format!("workshop proposal {proposal_id}")))
    }

    /// Apply a validated proposal. Merge/prune and relation creation all require confirmation.
    /// A stable Canonical id and idempotency key make retries safe after a partial failure.
    pub fn apply(&mut self, proposal_id: &str, confirmed: bool) -> Result<ProposalRecord> {
        if !confirmed {
            return Err(EngineError::InvalidData(
                "applying a workshop proposal requires confirmed=true".into(),
            ));
        }
        let record = self.get(proposal_id)?;
        if record.status == ProposalStatus::Applied {
            return Ok(record);
        }
        if record.status != ProposalStatus::Proposed {
            return Err(EngineError::InvalidState(format!(
                "proposal is {}, not proposed",
                record.status.as_str()
            )));
        }
        // The Canonical commands own their own transactions. Record the intent first so a
        // crash between "Canonical committed" and "proposal marked applied" is
        // recoverable: the reconciler finishes it from the idempotency receipt instead of
        // allowing reject() to mark a written change as rejected.
        begin_apply_intent(self.store, proposal_id)?;
        let receipt = match record.kind {
            WorkshopKind::Relation => {
                let proposal: RelationProposal = serde_json::from_value(record.payload.clone())?;
                let (errors, needs_evidence) = self.validate_relation(&proposal)?;
                if !errors.is_empty() || needs_evidence {
                    return Err(EngineError::InvalidState(
                        "relation validation changed; review the proposal again".into(),
                    ));
                }
                self.apply_relation(&record, &proposal)?
            }
            WorkshopKind::Merge | WorkshopKind::Prune => {
                let proposal: CleaningProposal = serde_json::from_value(record.payload.clone())?;
                let (errors, needs_evidence) = self.validate_cleaning(&proposal)?;
                if !errors.is_empty() || needs_evidence {
                    return Err(EngineError::InvalidState(
                        "cleaning validation changed; review the proposal again".into(),
                    ));
                }
                self.apply_cleaning(&record, &proposal)?
            }
            WorkshopKind::Summary => {
                let proposal: SummaryProposal = serde_json::from_value(record.payload.clone())?;
                let (errors, needs_evidence) = self.validate_summary(&proposal)?;
                if !errors.is_empty() || needs_evidence {
                    return Err(EngineError::InvalidState(
                        "summary validation changed; review the proposal again".into(),
                    ));
                }
                self.apply_summary(&record, &proposal)?
            }
        };
        let result = serde_json::to_value(receipt)?;
        finish_apply(self.store, proposal_id, &result)?;
        self.get(proposal_id)
    }

    pub fn reject(&mut self, proposal_id: &str, reason: &str) -> Result<ProposalRecord> {
        if reason.trim().is_empty() {
            return Err(EngineError::InvalidData(
                "rejection reason is required".into(),
            ));
        }
        // An apply may be between its Canonical commit and its status update. Rejecting
        // that window is what creates an audited "rejected" proposal whose change is
        // already live, so refuse until the reconciler has settled it.
        let inflight: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM command_intent
             WHERE command_id=?1 AND kind='workshop.apply' AND state='pending'",
            [proposal_id],
            |row| row.get(0),
        )?;
        if inflight > 0 {
            return Err(EngineError::InvalidState(
                "proposal apply is in flight; retry after it settles".into(),
            ));
        }
        let record = self.get(proposal_id)?;
        if record.status == ProposalStatus::Applied {
            return Err(EngineError::InvalidState(
                "applied proposals cannot be rejected".into(),
            ));
        }
        self.store.connection().execute(
            "UPDATE canonical_workshop_proposal SET status='rejected',result_json=?2,updated_at=?3
             WHERE proposal_id=?1",
            params![
                proposal_id,
                serde_json::to_string(&json!({"reason": reason}))?,
                Utc::now().to_rfc3339()
            ],
        )?;
        self.get(proposal_id)
    }

    fn persist_proposal(
        &self,
        kind: WorkshopKind,
        payload: &Value,
        evidence: &[EvidenceId],
        quality: QualityAssessment,
        errors: Vec<String>,
        batch: &ProposalBatchInput,
    ) -> Result<Option<ProposalRecord>> {
        let fingerprint = fingerprint(kind, payload, evidence)?;
        let dataset_split = DatasetSplit::for_value(fingerprint.as_str());
        let proposal_id = format!("prp_{}", Uuid::new_v4().simple());
        let now = Utc::now().to_rfc3339();
        let validation = json!({"errors": errors, "quality": quality});
        let changed = self.store.connection().execute(
            "INSERT INTO canonical_workshop_proposal(
                proposal_id,kind,dataset_split,fingerprint,model,actor,payload_json,evidence_json,
                status,validation_json,result_json,created_at,updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,NULL,?11,?11)
             ON CONFLICT(fingerprint) DO NOTHING",
            params![
                proposal_id,
                kind.as_str(),
                dataset_split.as_str(),
                fingerprint.as_str(),
                batch.model,
                batch.actor,
                serde_json::to_string(payload)?,
                serde_json::to_string(evidence)?,
                quality.gate.as_str(),
                serde_json::to_string(&validation)?,
                now
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.get(&proposal_id).map(Some)
    }

    fn assess_quality(
        &self,
        evidence: &[EvidenceId],
        errors: &[String],
        needs_evidence: bool,
        model_confidence: f64,
    ) -> Result<QualityAssessment> {
        let mut sources = BTreeSet::new();
        for id in evidence {
            let source: Option<String> = self
                .store
                .connection()
                .query_row(
                    "SELECT cs.source_id FROM canonical_evidence ce
                     JOIN canonical_source_revision csr ON csr.source_revision_id=ce.source_revision_id
                     JOIN canonical_source cs ON cs.source_id=csr.source_id
                     WHERE ce.evidence_id=?1",
                    [id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(source) = source {
                sources.insert(source);
            }
        }
        let evidence_count = normalized_evidence(evidence).len() as u32;
        let independent_sources = sources.len() as u32;
        let target_valid = errors.is_empty();
        let duplicate_detected = errors
            .iter()
            .any(|error| error.contains("equivalent active relation"));
        let gate = proposal_status(errors, needs_evidence);
        let evidence_factor = if evidence_count > 0 { 1.0 } else { 0.0 };
        let independence_factor = match independent_sources {
            0 => 0.0,
            1 => 0.65,
            _ => 1.0,
        };
        let score = (0.45_f64 * evidence_factor
            + 0.25_f64 * independence_factor
            + 0.30_f64 * if target_valid { 1.0 } else { 0.0 })
        .clamp(0.0, 1.0);
        Ok(QualityAssessment {
            score,
            gate,
            evidence_count,
            independent_sources,
            target_valid,
            duplicate_detected,
            model_confidence,
        })
    }

    fn validate_relation(&self, proposal: &RelationProposal) -> Result<(Vec<String>, bool)> {
        let mut errors = validate_common(&proposal.rationale, proposal.confidence);
        if proposal.predicate_id.trim().is_empty()
            || proposal.predicate_id.chars().count() > 80
            || proposal.predicate_id.chars().any(char::is_control)
        {
            errors.push("predicate_id must contain 1..=80 printable characters".into());
        }
        if proposal.subject_id == proposal.object_id {
            errors.push("relation subject and object must differ".into());
        }
        for id in [&proposal.subject_id, &proposal.object_id] {
            match object_row(self.store.connection(), id)? {
                Some(row) if row.state == ObjectLifecycle::Active => {}
                Some(_) => errors.push(format!("{id} is not active")),
                None => errors.push(format!("{id} does not exist")),
            }
        }
        let missing_evidence = self.missing_evidence(&proposal.evidence_ids)?;
        for id in &missing_evidence {
            errors.push(format!("evidence {id} does not exist"));
        }
        if errors.is_empty() && self.duplicate_relation(proposal)?.is_some() {
            errors.push("an equivalent active relation already exists".into());
        }
        Ok((errors, proposal.evidence_ids.is_empty()))
    }

    fn validate_cleaning(&self, proposal: &CleaningProposal) -> Result<(Vec<String>, bool)> {
        let mut errors = validate_common(&proposal.rationale, proposal.confidence);
        match &proposal.action {
            CleaningAction::Merge {
                survivor,
                merged,
                expected_revision,
            } => {
                if survivor == merged {
                    errors.push("merge survivor and source must differ".into());
                }
                let survivor_row = object_row(self.store.connection(), survivor)?;
                let merged_row = object_row(self.store.connection(), merged)?;
                match (survivor_row, merged_row) {
                    (Some(left), Some(right)) => {
                        if left.state != ObjectLifecycle::Active
                            || right.state != ObjectLifecycle::Active
                        {
                            errors.push("merge requires two active objects".into());
                        }
                        if left.kind != right.kind {
                            errors.push("merge requires objects of the same kind".into());
                        }
                        if right.head_revision.as_ref() != Some(expected_revision) {
                            errors.push("merge expected_revision is stale".into());
                        }
                    }
                    _ => errors.push("merge target does not exist".into()),
                }
            }
            CleaningAction::Prune {
                knowledge_id,
                expected_revision,
                ..
            } => match object_row(self.store.connection(), knowledge_id)? {
                Some(row)
                    if row.state == ObjectLifecycle::Active
                        && row.head_revision.as_ref() == Some(expected_revision) => {}
                Some(_) => {
                    errors.push("prune target is inactive or expected_revision is stale".into())
                }
                None => errors.push("prune target does not exist".into()),
            },
        }
        for id in self.missing_evidence(&proposal.evidence_ids)? {
            errors.push(format!("evidence {id} does not exist"));
        }
        Ok((errors, proposal.evidence_ids.is_empty()))
    }

    fn validate_summary(&self, proposal: &SummaryProposal) -> Result<(Vec<String>, bool)> {
        let mut errors = validate_common(&proposal.rationale, proposal.confidence);
        let summary_length = proposal.summary.trim().chars().count();
        if !(8..=500).contains(&summary_length) {
            errors.push("summary must contain 8..=500 characters".into());
        }
        match object_row(self.store.connection(), &proposal.knowledge_id)? {
            Some(row)
                if row.state == ObjectLifecycle::Active
                    && row.head_revision.as_ref() == Some(&proposal.expected_revision) =>
            {
                if !matches!(
                    row.kind,
                    gswiki_domain::KnowledgeKind::Concept | gswiki_domain::KnowledgeKind::Topic
                ) {
                    errors.push("summary proposals require a concept or topic".into());
                }
                let payload_json: String = self.store.connection().query_row(
                    "SELECT payload_json FROM knowledge_revision WHERE revision_id=?1",
                    [proposal.expected_revision.as_str()],
                    |row| row.get(0),
                )?;
                let payload: CanonicalPayload = serde_json::from_str(&payload_json)?;
                if canonical_summary(&payload).trim() == proposal.summary.trim() {
                    errors.push("summary is unchanged from the current revision".into());
                }
            }
            Some(_) => {
                errors.push("summary target is inactive or expected_revision is stale".into())
            }
            None => errors.push("summary target does not exist".into()),
        }
        for id in self.missing_evidence(&proposal.evidence_ids)? {
            errors.push(format!("evidence {id} does not exist"));
        }
        if !proposal.evidence_ids.is_empty() {
            let mut linked = 0_u32;
            for id in &proposal.evidence_ids {
                let count: i64 = self.store.connection().query_row(
                    "SELECT COUNT(*) FROM canonical_evidence_link WHERE evidence_id=?1 AND subject_id=?2",
                    params![id.as_str(), proposal.knowledge_id.as_str()],
                    |row| row.get(0),
                )?;
                linked += count.max(0) as u32;
            }
            if linked == 0 {
                errors
                    .push("summary requires evidence linked to the target knowledge object".into());
            }
        }
        Ok((errors, proposal.evidence_ids.is_empty()))
    }

    fn missing_evidence(&self, ids: &[EvidenceId]) -> Result<Vec<EvidenceId>> {
        let mut missing = Vec::new();
        for id in ids {
            let exists: Option<String> = self
                .store
                .connection()
                .query_row(
                    "SELECT evidence_id FROM canonical_evidence WHERE evidence_id=?1",
                    [id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                missing.push(id.clone());
            }
        }
        Ok(missing)
    }

    fn duplicate_relation(&self, proposal: &RelationProposal) -> Result<Option<KnowledgeId>> {
        let id: Option<String> = self
            .store
            .connection()
            .query_row(
                "SELECT ko.knowledge_id FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision
                 JOIN relation_participant ps ON ps.revision_id=kr.revision_id
                    AND ps.role_id='subject' AND ps.target_id=?2
                 JOIN relation_participant po ON po.revision_id=kr.revision_id
                    AND po.role_id='object' AND po.target_id=?3
                 WHERE ko.state='active'
                    AND json_extract(kr.payload_json,'$.value.relation.predicate_id')=?1
                 LIMIT 1",
                params![
                    proposal.predicate_id.trim(),
                    proposal.subject_id.as_str(),
                    proposal.object_id.as_str()
                ],
                |row| row.get(0),
            )
            .optional()?;
        id.map(|value| KnowledgeId::from_value(value).map_err(EngineError::InvalidData))
            .transpose()
    }

    fn apply_relation(
        &mut self,
        record: &ProposalRecord,
        proposal: &RelationProposal,
    ) -> Result<CommandReceipt> {
        let relation_id = deterministic_relation_id(&record.fingerprint)?;
        let payload = CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Relation,
            claim_text: None,
            relation: Some(RelationPayload {
                predicate_id: proposal.predicate_id.trim().to_owned(),
                participants: vec![
                    RoleParticipant {
                        role_id: "subject".into(),
                        ordinal: 0,
                        target: ParticipantTarget::Knowledge {
                            id: proposal.subject_id.clone(),
                            basis_revision: None,
                        },
                    },
                    RoleParticipant {
                        role_id: "object".into(),
                        ordinal: 0,
                        target: ParticipantTarget::Knowledge {
                            id: proposal.object_id.clone(),
                            basis_revision: None,
                        },
                    },
                ],
                strength: None,
                distribution: None,
            }),
            valid: ValidInterval::unknown(),
        });
        let receipt = CanonicalEngine::new(&mut *self.store).publish(
            relation_id.clone(),
            payload,
            None,
            workshop_control(record),
        )?;
        let revision = receipt.head_revisions.first().ok_or_else(|| {
            EngineError::InvalidState("relation receipt has no head revision".into())
        })?;
        for evidence_id in normalized_evidence(&proposal.evidence_ids) {
            self.store.connection().execute(
                "INSERT INTO canonical_evidence_link(evidence_id,subject_id,subject_revision,effect)
                 VALUES (?1,?2,?3,'supports')
                 ON CONFLICT(evidence_id,subject_revision,effect) DO NOTHING",
                params![
                    evidence_id.as_str(),
                    relation_id.as_str(),
                    revision.revision_id.as_str()
                ],
            )?;
        }
        Ok(receipt)
    }

    fn apply_cleaning(
        &mut self,
        record: &ProposalRecord,
        proposal: &CleaningProposal,
    ) -> Result<CommandReceipt> {
        let mut control = workshop_control(record);
        match &proposal.action {
            CleaningAction::Merge {
                survivor,
                merged,
                expected_revision,
            } => {
                control.confirmed_same_meaning = true;
                CanonicalEngine::new(&mut *self.store).merge(
                    survivor.clone(),
                    merged.clone(),
                    expected_revision.clone(),
                    control,
                )
            }
            CleaningAction::Prune {
                knowledge_id,
                expected_revision,
                mode,
            } => CanonicalEngine::new(&mut *self.store).prune(
                knowledge_id.clone(),
                expected_revision.clone(),
                *mode,
                control,
            ),
        }
    }

    fn apply_summary(
        &mut self,
        record: &ProposalRecord,
        proposal: &SummaryProposal,
    ) -> Result<CommandReceipt> {
        let object = CanonicalEngine::new(&mut *self.store).load(&proposal.knowledge_id)?;
        let payload = match object.payload {
            CanonicalPayload::Concept { name, aliases, .. } => CanonicalPayload::Concept {
                name,
                aliases,
                summary: proposal.summary.trim().to_owned(),
            },
            CanonicalPayload::Topic { name, .. } => CanonicalPayload::Topic {
                name,
                description: proposal.summary.trim().to_owned(),
            },
            CanonicalPayload::Assertion(_) => {
                return Err(EngineError::InvalidData(
                    "summary proposals require a concept or topic".into(),
                ))
            }
        };
        let receipt = CanonicalEngine::new(&mut *self.store).publish(
            proposal.knowledge_id.clone(),
            payload,
            Some(proposal.expected_revision.clone()),
            workshop_control(record),
        )?;
        let revision = receipt.head_revisions.first().ok_or_else(|| {
            EngineError::InvalidState("summary receipt has no head revision".into())
        })?;
        for evidence_id in normalized_evidence(&proposal.evidence_ids) {
            self.store.connection().execute(
                "INSERT INTO canonical_evidence_link(evidence_id,subject_id,subject_revision,effect)
                 VALUES (?1,?2,?3,'supports')
                 ON CONFLICT(evidence_id,subject_revision,effect) DO NOTHING",
                params![
                    evidence_id.as_str(),
                    proposal.knowledge_id.as_str(),
                    revision.revision_id.as_str()
                ],
            )?;
        }
        Ok(receipt)
    }

    fn pair_hints(&self, items: &[KnowledgeItem]) -> Result<Vec<PairHint>> {
        let tokens: BTreeMap<String, BTreeSet<String>> = items
            .iter()
            .map(|item| {
                (
                    item.knowledge_id.to_string(),
                    token_set(&format!("{} {}", item.title, item.summary)),
                )
            })
            .collect();
        let embeddings = self.embeddings(items)?;
        let mut hints = Vec::new();
        for (index, left) in items.iter().enumerate() {
            for right in items.iter().skip(index + 1) {
                if left.kind == gswiki_domain::KnowledgeKind::Assertion
                    && right.kind == gswiki_domain::KnowledgeKind::Assertion
                {
                    continue;
                }
                let shared: Vec<String> = tokens
                    .get(left.knowledge_id.as_str())
                    .into_iter()
                    .flat_map(|left_tokens| {
                        tokens
                            .get(right.knowledge_id.as_str())
                            .into_iter()
                            .flat_map(move |right_tokens| left_tokens.intersection(right_tokens))
                    })
                    .take(6)
                    .cloned()
                    .collect();
                let semantic_score = match (
                    embeddings.get(left.knowledge_id.as_str()),
                    embeddings.get(right.knowledge_id.as_str()),
                ) {
                    (Some(left), Some(right)) => Some(cosine_similarity(left, right)),
                    _ => None,
                };
                if !shared.is_empty() || semantic_score.is_some_and(|score| score >= 0.55) {
                    let (review_priority, priority_reason) = match semantic_score {
                        Some(score) => (
                            1.0 - (score - 0.55).abs().clamp(0.0, 1.0),
                            "semantic_boundary_uncertainty",
                        ),
                        None => (
                            0.5 + shared.len() as f64 * 0.05,
                            "shared_terms_without_vector_evidence",
                        ),
                    };
                    hints.push(PairHint {
                        subject_id: left.knowledge_id.clone(),
                        object_id: right.knowledge_id.clone(),
                        shared_terms: shared,
                        semantic_score,
                        review_priority,
                        priority_reason: priority_reason.into(),
                    });
                }
            }
        }
        hints.sort_by(|left, right| {
            right
                .review_priority
                .total_cmp(&left.review_priority)
                .then_with(|| {
                    right
                        .semantic_score
                        .unwrap_or(0.0)
                        .total_cmp(&left.semantic_score.unwrap_or(0.0))
                })
                .then_with(|| right.shared_terms.len().cmp(&left.shared_terms.len()))
                .then_with(|| left.subject_id.cmp(&right.subject_id))
                .then_with(|| left.object_id.cmp(&right.object_id))
        });
        hints.truncate(40);
        Ok(hints)
    }

    fn embeddings(&self, items: &[KnowledgeItem]) -> Result<BTreeMap<String, Vec<f32>>> {
        let mut result = BTreeMap::new();
        for item in items {
            let blob: Option<Vec<u8>> = self
                .store
                .connection()
                .query_row(
                    "SELECT embedding FROM canonical_search_vector WHERE knowledge_id=?1",
                    [item.knowledge_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(blob) = blob {
                if blob.len().is_multiple_of(4) {
                    result.insert(
                        item.knowledge_id.to_string(),
                        blob.chunks_exact(4)
                            .map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap_or([0; 4])))
                            .collect(),
                    );
                }
            }
        }
        Ok(result)
    }
}

fn proposal_status(errors: &[String], needs_evidence: bool) -> ProposalStatus {
    if !errors.is_empty() {
        ProposalStatus::Rejected
    } else if needs_evidence {
        ProposalStatus::NeedsEvidence
    } else {
        ProposalStatus::Proposed
    }
}

fn validate_common(rationale: &str, confidence: f64) -> Vec<String> {
    let mut errors = Vec::new();
    if rationale.trim().is_empty() || rationale.chars().count() > 1_200 {
        errors.push("rationale must contain 1..=1200 characters".into());
    }
    if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
        errors.push("confidence must be finite and within 0..=1".into());
    }
    errors
}

fn normalized_evidence(ids: &[EvidenceId]) -> Vec<EvidenceId> {
    let mut ids = ids.to_vec();
    ids.sort();
    ids.dedup();
    ids
}

fn fingerprint(
    kind: WorkshopKind,
    payload: &Value,
    evidence: &[EvidenceId],
) -> Result<ContentHash> {
    Ok(ContentHash::from_bytes(&serde_json::to_vec(&json!({
        "kind": kind,
        "payload": payload,
        "evidence_ids": evidence
    }))?))
}

fn deterministic_relation_id(fingerprint: &str) -> Result<KnowledgeId> {
    let hex = fingerprint.strip_prefix("sha256:").unwrap_or(fingerprint);
    if hex.len() < 24 {
        return Err(EngineError::InvalidData(
            "invalid proposal fingerprint".into(),
        ));
    }
    KnowledgeId::from_value(format!("kno_wrk_{}", &hex[..24])).map_err(EngineError::InvalidData)
}

/// Mark an apply as in flight. A previous failed attempt may be retried; an applied one
/// keeps its terminal state (the caller returns the stored record before reaching here).
fn begin_apply_intent(store: &Store, proposal_id: &str) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    store.connection().execute(
        "INSERT INTO command_intent(command_id,kind,state,created_at,updated_at)
         VALUES (?1,'workshop.apply','pending',?2,?2)
         ON CONFLICT(command_id) DO UPDATE SET
            state='pending', updated_at=excluded.updated_at
         WHERE command_intent.state IN ('pending','failed')",
        params![proposal_id, now],
    )?;
    Ok(())
}

/// Persist the canonical receipt and the proposal status in one transaction. The intent
/// row is part of the same transaction, so either all three are visible or none is.
fn finish_apply(store: &mut Store, proposal_id: &str, result: &serde_json::Value) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let encoded = serde_json::to_string(result)?;
    let transaction = store.connection_mut().transaction()?;
    transaction.execute(
        "UPDATE canonical_workshop_proposal SET status='applied',result_json=?2,updated_at=?3
         WHERE proposal_id=?1",
        params![proposal_id, encoded, now],
    )?;
    transaction.execute(
        "UPDATE command_intent SET state='applied',detail_json=?2,updated_at=?3
         WHERE command_id=?1 AND kind='workshop.apply'",
        params![proposal_id, encoded, now],
    )?;
    transaction.commit()?;
    Ok(())
}

/// Finish or fail intents left pending by a crash.
///
/// The Canonical command already carries an idempotency key, so a receipt is proof that
/// the change committed. If it exists the proposal is marked applied; otherwise the
/// intent is failed and the proposal simply stays proposed for a retry.
pub fn reconcile_commands(store: &mut Store) -> Result<u64> {
    let pending: Vec<String> = {
        let mut statement = store.connection().prepare(
            "SELECT command_id FROM command_intent
             WHERE kind='workshop.apply' AND state='pending'",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut reconciled = 0_u64;
    for proposal_id in pending {
        let key = format!("workshop:{proposal_id}");
        let receipt: Option<String> = store
            .connection()
            .query_row(
                "SELECT result_json FROM cleaning_changeset WHERE idempotency_key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        let now = Utc::now().to_rfc3339();
        match receipt {
            Some(result) => {
                let transaction = store.connection_mut().transaction()?;
                transaction.execute(
                    "UPDATE canonical_workshop_proposal
                     SET status='applied',result_json=?2,updated_at=?3
                     WHERE proposal_id=?1 AND status='proposed'",
                    params![proposal_id, result, now],
                )?;
                transaction.execute(
                    "UPDATE command_intent
                     SET state='applied',detail_json=?2,updated_at=?3
                     WHERE command_id=?1 AND kind='workshop.apply'",
                    params![proposal_id, result, now],
                )?;
                transaction.commit()?;
                reconciled += 1;
            }
            None => {
                store.connection().execute(
                    "UPDATE command_intent
                     SET state='failed',detail_json=?2,updated_at=?3
                     WHERE command_id=?1 AND kind='workshop.apply'",
                    params![
                        proposal_id,
                        "{\"error\":\"no canonical receipt; command did not commit\"}",
                        now
                    ],
                )?;
            }
        }
    }
    Ok(reconciled)
}

fn workshop_control(record: &ProposalRecord) -> CommandControl {
    CommandControl::new(
        &record.actor,
        &format!("apply workshop proposal {}", record.proposal_id),
        &format!("workshop:{}", record.proposal_id),
    )
}

fn proposal_from_row(row: &Row<'_>) -> rusqlite::Result<ProposalRecord> {
    let kind = WorkshopKind::from_str(&row.get::<_, String>(1)?).map_err(invalid_data)?;
    let dataset_split = DatasetSplit::from_str(&row.get::<_, String>(2)?).map_err(invalid_data)?;
    let status = ProposalStatus::from_str(&row.get::<_, String>(8)?).map_err(invalid_data)?;
    let result: Option<String> = row.get(10)?;
    let validation: Value =
        serde_json::from_str(&row.get::<_, String>(9)?).map_err(invalid_data)?;
    Ok(ProposalRecord {
        proposal_id: row.get(0)?,
        kind,
        dataset_split,
        fingerprint: row.get(3)?,
        model: row.get(4)?,
        actor: row.get(5)?,
        payload: serde_json::from_str(&row.get::<_, String>(6)?).map_err(invalid_data)?,
        evidence_ids: serde_json::from_str(&row.get::<_, String>(7)?).map_err(invalid_data)?,
        status,
        validation_errors: serde_json::from_value(validation["errors"].clone())
            .map_err(invalid_data)?,
        quality: serde_json::from_value(validation["quality"].clone()).map_err(invalid_data)?,
        result: result
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(invalid_data)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

fn invalid_data(error: impl ToString) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            error.to_string(),
        )),
    )
}

fn canonical_summary(payload: &CanonicalPayload) -> &str {
    match payload {
        CanonicalPayload::Concept { summary, .. } => summary,
        CanonicalPayload::Topic { description, .. } => description,
        CanonicalPayload::Assertion(assertion) => assertion
            .claim_text
            .as_deref()
            .or_else(|| {
                assertion
                    .relation
                    .as_ref()
                    .map(|relation| relation.predicate_id.as_str())
            })
            .unwrap_or(""),
    }
}

fn extractive_summary(source: &str, max_chars: usize) -> String {
    let normalized = source.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut output = String::new();
    let mut sentences = 0;
    for sentence in normalized.split_inclusive(['.', '!', '?', '。', '！', '？']) {
        let sentence = sentence.trim();
        if sentence.is_empty() {
            continue;
        }
        let separator = usize::from(!output.is_empty());
        if output.chars().count() + separator + sentence.chars().count() > max_chars {
            break;
        }
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(sentence);
        sentences += 1;
        if sentences == 2 {
            break;
        }
    }
    if output.is_empty() {
        output = normalized.chars().take(max_chars).collect();
    }
    output
}

fn token_set(text: &str) -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    for word in text
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| word.len() >= 4 && word.is_ascii())
    {
        tokens.insert(word.to_lowercase());
    }
    let cjk: Vec<char> = text
        .chars()
        .filter(|character| ('\u{4e00}'..='\u{9fff}').contains(character))
        .collect();
    for pair in cjk.windows(2) {
        let value: String = pair.iter().collect();
        if ![
            "知识", "关系", "当前", "通过", "一个", "进行", "修订", "使用",
        ]
        .contains(&value.as_str())
        {
            tokens.insert(value);
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EvidenceService, RegisterEvidenceInput};
    use gswiki_domain::{EvidenceId, SourceId, SourceRevisionId};

    struct Fixture {
        store: Store,
        subject: KnowledgeId,
        object: KnowledgeId,
        evidence: EvidenceId,
    }

    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let subject = KnowledgeId::new();
        let object = KnowledgeId::new();
        let revision = CanonicalEngine::new(&mut store)
            .publish(
                subject.clone(),
                CanonicalPayload::Concept {
                    name: "Gaussian Splatting".into(),
                    aliases: vec![],
                    summary: "A rendering technique for radiance fields".into(),
                },
                None,
                CommandControl::new("test", "subject", "workshop-subject"),
            )
            .unwrap()
            .head_revisions[0]
            .revision_id
            .clone();
        CanonicalEngine::new(&mut store)
            .publish(
                object.clone(),
                CanonicalPayload::Concept {
                    name: "Canonical Graph".into(),
                    aliases: vec![],
                    summary: "The authoritative graph for knowledge".into(),
                },
                None,
                CommandControl::new("test", "object", "workshop-object"),
            )
            .unwrap();
        let evidence = EvidenceId::new();
        let source = SourceId::new();
        let source_revision = SourceRevisionId::new();
        let evidence_service = EvidenceService::new(&store);
        evidence_service
            .register_source(&source, "test", "workshop-source")
            .unwrap();
        evidence_service
            .register_source_revision(
                &source_revision,
                &source,
                Some("1"),
                "hash",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        evidence_service
            .register_evidence(&RegisterEvidenceInput {
                evidence_id: &evidence,
                source_revision_id: &source_revision,
                locator: "paragraph 1",
                excerpt: "Gaussian scenes are projections of the Canonical Graph",
                content_hash: "excerpt-hash",
                subject_id: &subject,
                subject_revision: &revision,
                effect: "supports",
            })
            .unwrap();
        Fixture {
            store,
            subject,
            object,
            evidence,
        }
    }

    #[test]
    fn relation_proposals_are_grounded_idempotent_and_applied() {
        let fixture = fixture();
        let mut store = fixture.store;
        let proposal = RelationProposal {
            subject_id: fixture.subject.clone(),
            object_id: fixture.object.clone(),
            predicate_id: "projects_to".into(),
            rationale: "The source explicitly describes the scene as a projection".into(),
            confidence: 0.9,
            evidence_ids: vec![fixture.evidence.clone()],
        };
        let input = ProposalBatchInput {
            model: "test-llm".into(),
            actor: "agent-test".into(),
            relations: vec![proposal.clone()],
            cleaning: vec![],
            summaries: vec![],
        };
        let first = WorkshopService::new(&mut store)
            .propose(input.clone())
            .unwrap();
        assert_eq!(first.items[0].status, ProposalStatus::Proposed);
        assert_eq!(first.items[0].quality.gate, ProposalStatus::Proposed);
        assert!(first.items[0].quality.score > 0.9);
        assert_eq!(first.items[0].quality.model_confidence, 0.9);
        let evaluations = WorkshopService::new(&mut store).evaluations(true).unwrap();
        assert_eq!(evaluations.len(), 1);
        assert_eq!(evaluations[0].total, 1);
        assert_eq!(evaluations[0].proposed, 1);
        let second = WorkshopService::new(&mut store).propose(input).unwrap();
        assert_eq!(second.duplicates, 1);
        let applied = WorkshopService::new(&mut store)
            .apply(&first.items[0].proposal_id, true)
            .unwrap();
        assert_eq!(applied.status, ProposalStatus::Applied);
        let receipt: CommandReceipt = serde_json::from_value(applied.result.unwrap()).unwrap();
        let relation = CanonicalEngine::new(&mut store)
            .load(&receipt.affected_objects[0])
            .unwrap();
        assert_eq!(
            relation.payload.assertion_form(),
            Some(AssertionForm::Relation)
        );
        assert_eq!(
            EvidenceService::new(&store)
                .count(&relation.knowledge_id)
                .unwrap(),
            1
        );
    }

    #[test]
    fn an_interrupted_apply_is_reconciled_instead_of_diverged() {
        let fixture = fixture();
        let mut store = fixture.store;
        let proposal = RelationProposal {
            subject_id: fixture.subject.clone(),
            object_id: fixture.object.clone(),
            predicate_id: "projects_to".into(),
            rationale: "The source explicitly describes the scene as a projection".into(),
            confidence: 0.9,
            evidence_ids: vec![fixture.evidence.clone()],
        };
        let proposal_id = WorkshopService::new(&mut store)
            .propose(ProposalBatchInput {
                model: "test-llm".into(),
                actor: "agent-test".into(),
                relations: vec![proposal],
                cleaning: vec![],
                summaries: vec![],
            })
            .unwrap()
            .items[0]
            .proposal_id
            .clone();
        let applied = WorkshopService::new(&mut store)
            .apply(&proposal_id, true)
            .unwrap();
        assert_eq!(applied.status, ProposalStatus::Applied);

        // Rewind to the crash window the intent exists for: Canonical committed (the
        // receipt is there) but the proposal status and intent were not recorded.
        store
            .connection()
            .execute(
                "UPDATE canonical_workshop_proposal
                 SET status='proposed', result_json=NULL WHERE proposal_id=?1",
                [&proposal_id],
            )
            .unwrap();
        store
            .connection()
            .execute(
                "UPDATE command_intent SET state='pending', detail_json=NULL
                 WHERE command_id=?1",
                [&proposal_id],
            )
            .unwrap();
        // Rejecting in this window must be refused: the change is already live.
        assert!(WorkshopService::new(&mut store)
            .reject(&proposal_id, "duplicate")
            .is_err());
        // The reconciler finishes from the idempotency receipt instead of diverging.
        assert_eq!(reconcile_commands(&mut store).unwrap(), 1);
        let record = WorkshopService::new(&mut store).get(&proposal_id).unwrap();
        assert_eq!(record.status, ProposalStatus::Applied);
        assert!(record.result.is_some());
        let state: String = store
            .connection()
            .query_row(
                "SELECT state FROM command_intent WHERE command_id=?1",
                [&proposal_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "applied");
    }

    #[test]
    fn ungrounded_and_destructive_proposals_cannot_bypass_review() {
        let fixture = fixture();
        let mut store = fixture.store;
        let ungrounded = WorkshopService::new(&mut store)
            .propose(ProposalBatchInput {
                model: "test-llm".into(),
                actor: "agent-test".into(),
                relations: vec![RelationProposal {
                    subject_id: fixture.subject.clone(),
                    object_id: fixture.object.clone(),
                    predicate_id: "related_to".into(),
                    rationale: "Possible relation".into(),
                    confidence: 0.4,
                    evidence_ids: vec![],
                }],
                cleaning: vec![],
                summaries: vec![],
            })
            .unwrap();
        assert_eq!(ungrounded.items[0].status, ProposalStatus::NeedsEvidence);
        assert!(ungrounded.items[0].quality.score < 0.5);
        assert_eq!(ungrounded.items[0].quality.model_confidence, 0.4);
        assert!(WorkshopService::new(&mut store)
            .apply(&ungrounded.items[0].proposal_id, true)
            .is_err());

        let object_revision = CanonicalEngine::new(&mut store)
            .load(&fixture.object)
            .unwrap()
            .head_revision
            .unwrap();
        let merge = WorkshopService::new(&mut store)
            .propose(ProposalBatchInput {
                model: "test-llm".into(),
                actor: "agent-test".into(),
                relations: vec![],
                cleaning: vec![CleaningProposal {
                    action: CleaningAction::Merge {
                        survivor: fixture.subject.clone(),
                        merged: fixture.object.clone(),
                        expected_revision: object_revision,
                    },
                    rationale: "Same meaning confirmed by evidence".into(),
                    confidence: 0.95,
                    evidence_ids: vec![fixture.evidence.clone()],
                }],
                summaries: vec![],
            })
            .unwrap();
        let merge_id = merge.items[0].proposal_id.clone();
        assert!(WorkshopService::new(&mut store)
            .apply(&merge_id, false)
            .is_err());
        let applied = WorkshopService::new(&mut store)
            .apply(&merge_id, true)
            .unwrap();
        assert_eq!(applied.status, ProposalStatus::Applied);
        assert_eq!(
            CanonicalEngine::new(&mut store)
                .load(&fixture.object)
                .unwrap()
                .state,
            ObjectLifecycle::Merged
        );
    }

    #[test]
    fn summary_drafts_and_llm_candidates_create_audited_revisions() {
        let fixture = fixture();
        let mut store = fixture.store;
        let current = CanonicalEngine::new(&mut store)
            .load(&fixture.subject)
            .unwrap();
        let expected_revision = current.head_revision.unwrap();
        let draft = WorkshopService::new(&mut store)
            .summary_draft(&fixture.subject)
            .unwrap();
        assert_eq!(draft.method, "deterministic_extractive_v1");
        assert_eq!(draft.status, "ready");
        assert_eq!(draft.evidence_ids, vec![fixture.evidence.clone()]);
        let object_revision = CanonicalEngine::new(&mut store)
            .load(&fixture.object)
            .unwrap()
            .head_revision
            .unwrap();
        let unrelated = WorkshopService::new(&mut store)
            .propose(ProposalBatchInput {
                model: "summary-test-llm".into(),
                actor: "agent-test".into(),
                relations: vec![],
                cleaning: vec![],
                summaries: vec![SummaryProposal {
                    knowledge_id: fixture.object.clone(),
                    expected_revision: object_revision,
                    summary: "A summary grounded in an unrelated object's evidence.".into(),
                    rationale: "This must fail target evidence grounding".into(),
                    confidence: 0.99,
                    evidence_ids: vec![fixture.evidence.clone()],
                }],
            })
            .unwrap();
        assert_eq!(unrelated.items[0].status, ProposalStatus::Rejected);
        assert!(unrelated.items[0]
            .validation_errors
            .iter()
            .any(|error| error.contains("linked to the target")));
        let summary =
            "Gaussian scenes are rebuildable visual projections backed by evidence.".to_owned();
        let proposed = WorkshopService::new(&mut store)
            .propose(ProposalBatchInput {
                model: "summary-test-llm".into(),
                actor: "agent-test".into(),
                relations: vec![],
                cleaning: vec![],
                summaries: vec![SummaryProposal {
                    knowledge_id: fixture.subject.clone(),
                    expected_revision: expected_revision.clone(),
                    summary: summary.clone(),
                    rationale: "Compress the existing summary and its linked evidence".into(),
                    confidence: 0.88,
                    evidence_ids: vec![fixture.evidence.clone()],
                }],
            })
            .unwrap();
        assert_eq!(proposed.items[0].kind, WorkshopKind::Summary);
        assert_eq!(proposed.items[0].status, ProposalStatus::Proposed);
        let applied = WorkshopService::new(&mut store)
            .apply(&proposed.items[0].proposal_id, true)
            .unwrap();
        assert_eq!(applied.status, ProposalStatus::Applied);
        let revised = CanonicalEngine::new(&mut store)
            .load(&fixture.subject)
            .unwrap();
        assert_eq!(revised.revision_no, 2);
        assert_eq!(canonical_summary(&revised.payload), summary);
        assert_eq!(
            EvidenceService::new(&store)
                .count(&fixture.subject)
                .unwrap(),
            2
        );
    }
}
