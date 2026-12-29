//! LLM-assisted knowledge mining and cleaning workshop.
//!
//! Models receive a bounded evidence packet and submit structured proposals. Similarity is only
//! a review hint: Canonical relations are created solely from validated, evidence-backed proposals.

use crate::{
    EngineError, EvidenceChain, OrganizationReport, PruneMode, Result, SearchOutcome, Store,
};
use chrono::Utc;
use gswiki_domain::{
    CanonicalPayload, ContentHash, EvidenceId, KnowledgeId, KnowledgeItem, RevisionId,
};
use rusqlite::{params, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

mod apply;
mod mining;
mod validation;

pub use self::apply::reconcile_commands;
use self::apply::{
    begin_apply_intent, bind_proposal_author, finish_apply, proposal_author_binding,
};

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
        let input = ProposalBatchInput {
            actor: input.actor.trim().to_owned(),
            ..input
        };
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

    /// Legacy entry point retained for source compatibility. Approval without an
    /// authenticated reviewer is always refused; callers must use `apply_reviewed`.
    pub fn apply(&mut self, proposal_id: &str, confirmed: bool) -> Result<ProposalRecord> {
        self.apply_reviewed(proposal_id, confirmed, "")
    }

    /// Apply a validated proposal as an independent reviewer. Merge/prune and relation
    /// creation all require confirmation. Stable ids make committed retries idempotent.
    pub fn apply_reviewed(
        &mut self,
        proposal_id: &str,
        confirmed: bool,
        reviewer: &str,
    ) -> Result<ProposalRecord> {
        let reviewer = reviewer.trim();
        if reviewer.is_empty() {
            return Err(EngineError::InvalidData(
                "applying a workshop proposal requires a non-empty reviewer".into(),
            ));
        }
        if !confirmed {
            return Err(EngineError::InvalidData(
                "applying a workshop proposal requires confirmed=true".into(),
            ));
        }
        let record = self.get(proposal_id)?;
        if record.status == ProposalStatus::Applied {
            return Ok(record);
        }
        if record.status == ProposalStatus::Proposed {
            let author = proposal_author_binding(self.store, proposal_id)?.ok_or_else(|| {
                EngineError::InvalidState(
                    "proposal author binding is missing; submit a new proposal".into(),
                )
            })?;
            if author != record.actor {
                return Err(EngineError::InvalidState(
                    "proposal author binding does not match the recorded actor".into(),
                ));
            }
            if reviewer == author {
                return Err(EngineError::InvalidState(
                    "reviewer must differ from the bound proposal author".into(),
                ));
            }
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
                self.apply_relation(&record, &proposal, reviewer)?
            }
            WorkshopKind::Merge | WorkshopKind::Prune => {
                let proposal: CleaningProposal = serde_json::from_value(record.payload.clone())?;
                let (errors, needs_evidence) = self.validate_cleaning(&proposal)?;
                if !errors.is_empty() || needs_evidence {
                    return Err(EngineError::InvalidState(
                        "cleaning validation changed; review the proposal again".into(),
                    ));
                }
                self.apply_cleaning(&record, &proposal, reviewer)?
            }
            WorkshopKind::Summary => {
                let proposal: SummaryProposal = serde_json::from_value(record.payload.clone())?;
                let (errors, needs_evidence) = self.validate_summary(&proposal)?;
                if !errors.is_empty() || needs_evidence {
                    return Err(EngineError::InvalidState(
                        "summary validation changed; review the proposal again".into(),
                    ));
                }
                self.apply_summary(&record, &proposal, reviewer)?
            }
        };
        let result = serde_json::to_value(receipt)?;
        finish_apply(self.store, proposal_id, &result)?;
        self.get(proposal_id)
    }

    pub fn reject(&mut self, proposal_id: &str, reason: &str) -> Result<ProposalRecord> {
        self.reject_reviewed(proposal_id, reason, "local")
    }

    /// Reject a proposal while recording the authenticated reviewer separately
    /// from the author and the human-readable reason.
    pub fn reject_reviewed(
        &mut self,
        proposal_id: &str,
        reason: &str,
        reviewer: &str,
    ) -> Result<ProposalRecord> {
        let reviewer = reviewer.trim();
        if reviewer.is_empty() {
            return Err(EngineError::InvalidData(
                "rejecting a workshop proposal requires a non-empty reviewer".into(),
            ));
        }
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
                serde_json::to_string(&json!({"reason": reason, "rejected_by": reviewer}))?,
                Utc::now().to_rfc3339()
            ],
        )?;
        self.get(proposal_id)
    }

    fn persist_proposal(
        &mut self,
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
        let payload_json = serde_json::to_string(payload)?;
        let evidence_json = serde_json::to_string(evidence)?;
        let validation_json = serde_json::to_string(&validation)?;
        // A proposal without its authenticated author binding can never be applied.
        // Commit both rows together so a failure cannot leave an unretryable duplicate.
        let transaction = self
            .store
            .connection_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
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
                payload_json,
                evidence_json,
                quality.gate.as_str(),
                validation_json,
                now
            ],
        )?;
        if changed == 0 {
            transaction.commit()?;
            return Ok(None);
        }
        bind_proposal_author(&transaction, &proposal_id, &batch.actor)?;
        transaction.commit()?;
        self.get(&proposal_id).map(Some)
    }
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
        CanonicalPayload::Procedure(payload) => payload.title.as_str(),
        CanonicalPayload::Policy(payload) => payload.statement.as_str(),
        CanonicalPayload::Episode(payload) => payload.task_signature.as_str(),
        CanonicalPayload::FailurePattern(payload) => payload.bad_outcome.as_str(),
        CanonicalPayload::Inquiry(payload) => payload.question.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CanonicalEngine, CommandControl, CommandReceipt, EvidenceService, RegisterEvidenceInput,
    };
    use gswiki_domain::{AssertionForm, EvidenceId, ObjectLifecycle, SourceId, SourceRevisionId};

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

    fn propose_fixture_relation_as(
        fixture: &mut Fixture,
        rationale: &str,
        actor: &str,
    ) -> ProposalRecord {
        WorkshopService::new(&mut fixture.store)
            .propose(ProposalBatchInput {
                model: "test-llm".into(),
                actor: actor.into(),
                relations: vec![RelationProposal {
                    subject_id: fixture.subject.clone(),
                    object_id: fixture.object.clone(),
                    predicate_id: "projects_to".into(),
                    rationale: rationale.into(),
                    confidence: 0.9,
                    evidence_ids: vec![fixture.evidence.clone()],
                }],
                cleaning: vec![],
                summaries: vec![],
            })
            .unwrap()
            .items
            .into_iter()
            .next()
            .unwrap()
    }

    fn propose_fixture_relation(fixture: &mut Fixture, rationale: &str) -> ProposalRecord {
        propose_fixture_relation_as(fixture, rationale, "agent-test")
    }

    #[test]
    fn reject_reviewed_records_reviewer_and_legacy_reject_remains_compatible() {
        let mut fixture = fixture();
        let first =
            propose_fixture_relation(&mut fixture, "First independently reviewed candidate");
        let second = propose_fixture_relation(&mut fixture, "Second legacy rejected candidate");
        let mut service = WorkshopService::new(&mut fixture.store);
        let rejected = service
            .reject_reviewed(&first.proposal_id, "insufficient support", "  reviewer-b  ")
            .unwrap();
        assert_eq!(rejected.status, ProposalStatus::Rejected);
        assert_eq!(
            rejected.result.as_ref().unwrap()["reason"],
            "insufficient support"
        );
        assert_eq!(
            rejected.result.as_ref().unwrap()["rejected_by"],
            "reviewer-b"
        );
        assert!(service
            .reject_reviewed(&second.proposal_id, "x", "  ")
            .is_err());
        let legacy = service
            .reject(&second.proposal_id, "legacy rejection")
            .unwrap();
        assert_eq!(legacy.status, ProposalStatus::Rejected);
        assert_eq!(
            legacy.result.as_ref().unwrap()["reason"],
            "legacy rejection"
        );
    }

    #[test]
    fn new_proposal_trims_and_binds_its_author_for_review() {
        let mut fixture = fixture();
        let proposal = propose_fixture_relation_as(
            &mut fixture,
            "The source explicitly describes the scene as a projection",
            "  agent-test  ",
        );
        assert_eq!(proposal.actor, "agent-test");
        let detail: String = fixture
            .store
            .connection()
            .query_row(
                "SELECT detail_json FROM command_intent
                 WHERE command_id=?1 AND kind='workshop.author' AND state='applied'",
                [format!("workshop.author:{}", proposal.proposal_id)],
                |row| row.get(0),
            )
            .unwrap();
        let detail: Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(detail["proposal_id"], proposal.proposal_id);
        assert_eq!(detail["actor"], "agent-test");

        let self_review = WorkshopService::new(&mut fixture.store)
            .apply_reviewed(&proposal.proposal_id, true, " agent-test ")
            .unwrap_err();
        assert!(
            self_review.to_string().contains("reviewer"),
            "{self_review}"
        );
        let applied = WorkshopService::new(&mut fixture.store)
            .apply_reviewed(&proposal.proposal_id, true, " reviewer-test ")
            .unwrap();
        assert_eq!(applied.status, ProposalStatus::Applied);
    }

    #[test]
    fn legacy_proposed_without_an_author_binding_fails_closed() {
        let mut fixture = fixture();
        let proposal = propose_fixture_relation(
            &mut fixture,
            "The source explicitly describes the scene as a projection",
        );
        fixture
            .store
            .connection()
            .execute(
                "DELETE FROM command_intent WHERE command_id=?1",
                [format!("workshop.author:{}", proposal.proposal_id)],
            )
            .unwrap();

        let error = WorkshopService::new(&mut fixture.store)
            .apply_reviewed(&proposal.proposal_id, true, "reviewer-test")
            .unwrap_err();

        assert!(error.to_string().contains("author binding"), "{error}");
        assert_eq!(
            WorkshopService::new(&mut fixture.store)
                .get(&proposal.proposal_id)
                .unwrap()
                .status,
            ProposalStatus::Proposed
        );
    }

    #[test]
    fn forged_and_blank_author_bindings_fail_closed() {
        for (bound_actor, reviewer) in
            [("remote:forged", "remote:forged"), ("   ", "reviewer-test")]
        {
            let mut fixture = fixture();
            let proposal = propose_fixture_relation(
                &mut fixture,
                "The source explicitly describes the scene as a projection",
            );
            fixture
                .store
                .connection()
                .execute(
                    "UPDATE command_intent
                     SET detail_json=json_set(detail_json,'$.actor',?2)
                     WHERE command_id=?1",
                    rusqlite::params![
                        format!("workshop.author:{}", proposal.proposal_id),
                        bound_actor
                    ],
                )
                .unwrap();

            let error = WorkshopService::new(&mut fixture.store)
                .apply_reviewed(&proposal.proposal_id, true, reviewer)
                .unwrap_err();
            assert!(error.to_string().contains("author"), "{error}");
        }
    }

    #[test]
    fn proposal_and_author_binding_roll_back_together_and_retry() {
        let mut fixture = fixture();
        let batch = ProposalBatchInput {
            model: "test-llm".into(),
            actor: "agent-test".into(),
            relations: vec![RelationProposal {
                subject_id: fixture.subject.clone(),
                object_id: fixture.object.clone(),
                predicate_id: "projects_to".into(),
                rationale: "The source explicitly describes the scene as a projection".into(),
                confidence: 0.9,
                evidence_ids: vec![fixture.evidence.clone()],
            }],
            cleaning: vec![],
            summaries: vec![],
        };
        fixture
            .store
            .connection()
            .execute(
                "CREATE TRIGGER fail_workshop_author_binding
                 BEFORE INSERT ON command_intent
                 WHEN NEW.kind='workshop.author'
                 BEGIN SELECT RAISE(ABORT,'synthetic author binding failure'); END",
                [],
            )
            .unwrap();

        let error = WorkshopService::new(&mut fixture.store)
            .propose(batch.clone())
            .unwrap_err();
        assert!(error.to_string().contains("author binding"), "{error}");
        let proposals: i64 = fixture
            .store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_workshop_proposal",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(proposals, 0, "the unbound proposal must roll back");

        fixture
            .store
            .connection()
            .execute("DROP TRIGGER fail_workshop_author_binding", [])
            .unwrap();
        let retried = WorkshopService::new(&mut fixture.store)
            .propose(batch)
            .unwrap();
        assert_eq!(retried.items.len(), 1);
        assert_eq!(retried.duplicates, 0);
        let proposal = &retried.items[0];
        assert_eq!(
            proposal_author_binding(&fixture.store, &proposal.proposal_id).unwrap(),
            Some("agent-test".into())
        );
    }

    #[test]
    fn legacy_apply_fails_closed_without_a_reviewer() {
        let mut fixture = fixture();
        let proposal = propose_fixture_relation(
            &mut fixture,
            "The source explicitly describes the scene as a projection",
        );

        let error = WorkshopService::new(&mut fixture.store)
            .apply(&proposal.proposal_id, true)
            .unwrap_err();

        assert!(error.to_string().contains("reviewer"), "{error}");
    }

    #[test]
    fn proposed_review_requires_an_independent_nonempty_reviewer() {
        let mut fixture = fixture();
        let proposal = propose_fixture_relation(
            &mut fixture,
            "The source explicitly describes the scene as a projection",
        );

        for reviewer in ["", "   ", "agent-test"] {
            let error = WorkshopService::new(&mut fixture.store)
                .apply_reviewed(&proposal.proposal_id, true, reviewer)
                .unwrap_err();
            assert!(error.to_string().contains("reviewer"), "{error}");
        }
        assert_eq!(
            WorkshopService::new(&mut fixture.store)
                .get(&proposal.proposal_id)
                .unwrap()
                .status,
            ProposalStatus::Proposed
        );
    }

    #[test]
    fn independent_reviewer_is_audited_and_applied_retries_stay_idempotent() {
        let mut fixture = fixture();
        let proposal = propose_fixture_relation(
            &mut fixture,
            "The source explicitly describes the scene as a projection",
        );

        let applied = WorkshopService::new(&mut fixture.store)
            .apply_reviewed(&proposal.proposal_id, true, "remote:reviewer")
            .unwrap();
        assert_eq!(applied.status, ProposalStatus::Applied);
        let key = format!("workshop:{}", proposal.proposal_id);
        let actor: String = fixture
            .store
            .connection()
            .query_row(
                "SELECT actor FROM cleaning_changeset WHERE idempotency_key=?1",
                [&key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(actor, "remote:reviewer");

        // Self-review is only a proposed-state transition guard. An already committed
        // retry must return the stored receipt rather than creating a second changeset.
        fixture
            .store
            .connection()
            .execute(
                "DELETE FROM command_intent WHERE command_id=?1",
                [format!("workshop.author:{}", proposal.proposal_id)],
            )
            .unwrap();
        let retried = WorkshopService::new(&mut fixture.store)
            .apply_reviewed(&proposal.proposal_id, true, "agent-test")
            .unwrap();
        assert_eq!(retried.status, ProposalStatus::Applied);
        let changesets: i64 = fixture
            .store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM cleaning_changeset WHERE idempotency_key=?1",
                [&key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(changesets, 1);
    }

    #[test]
    fn relation_with_unlinked_existing_evidence_needs_review() {
        let mut fixture = fixture();
        fixture
            .store
            .connection()
            .execute(
                "DELETE FROM canonical_evidence_link WHERE evidence_id=?1",
                [fixture.evidence.as_str()],
            )
            .unwrap();

        let proposal = propose_fixture_relation(&mut fixture, "Evidence exists but is unlinked");

        assert_eq!(proposal.status, ProposalStatus::NeedsEvidence);
    }

    #[test]
    fn relation_with_stale_participant_evidence_needs_review() {
        let mut fixture = fixture();
        let old_head = CanonicalEngine::new(&mut fixture.store)
            .load(&fixture.subject)
            .unwrap()
            .head_revision
            .unwrap();
        CanonicalEngine::new(&mut fixture.store)
            .publish(
                fixture.subject.clone(),
                CanonicalPayload::Concept {
                    name: "Gaussian Splatting Revised".into(),
                    aliases: vec![],
                    summary: "A revised rendering technique".into(),
                },
                Some(old_head),
                CommandControl::new("test", "revise subject", "workshop-subject-v2"),
            )
            .unwrap();

        let proposal = propose_fixture_relation(&mut fixture, "Evidence supports an old revision");

        assert_eq!(proposal.status, ProposalStatus::NeedsEvidence);
    }

    #[test]
    fn relation_with_refuting_evidence_still_needs_support() {
        let mut fixture = fixture();
        fixture
            .store
            .connection()
            .execute(
                "UPDATE canonical_evidence_link SET effect='refutes' WHERE evidence_id=?1",
                [fixture.evidence.as_str()],
            )
            .unwrap();

        let proposal = propose_fixture_relation(&mut fixture, "Refutation is not support");

        assert_eq!(proposal.status, ProposalStatus::NeedsEvidence);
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
            .apply_reviewed(&first.items[0].proposal_id, true, "reviewer-test")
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
            .apply_reviewed(&proposal_id, true, "reviewer-test")
            .unwrap();
        assert_eq!(applied.status, ProposalStatus::Applied);

        // Reconciliation may restore this receipt, but it must not mint a new author grant.
        store
            .connection()
            .execute(
                "DELETE FROM command_intent WHERE command_id=?1",
                [format!("workshop.author:{proposal_id}")],
            )
            .unwrap();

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
        let author_bindings: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM command_intent WHERE command_id=?1",
                [format!("workshop.author:{proposal_id}")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(author_bindings, 0);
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
            .apply_reviewed(&ungrounded.items[0].proposal_id, true, "reviewer-test")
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
            .apply_reviewed(&merge_id, false, "reviewer-test")
            .is_err());
        let applied = WorkshopService::new(&mut store)
            .apply_reviewed(&merge_id, true, "reviewer-test")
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
            .apply_reviewed(&proposed.items[0].proposal_id, true, "reviewer-test")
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
