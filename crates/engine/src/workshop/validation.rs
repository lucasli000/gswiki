use super::{
    canonical_summary, normalized_evidence, CleaningAction, CleaningProposal, ProposalStatus,
    QualityAssessment, RelationProposal, SummaryProposal, WorkshopService,
};
use crate::{canonical::object_row, EngineError, Result};
use gswiki_domain::{CanonicalPayload, EvidenceId, KnowledgeId, ObjectLifecycle};
use rusqlite::{params, OptionalExtension};
use std::collections::BTreeSet;

impl<'a> WorkshopService<'a> {
    pub(super) fn assess_quality(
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

    pub(super) fn validate_relation(
        &self,
        proposal: &RelationProposal,
    ) -> Result<(Vec<String>, bool)> {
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
        // [修改内容→影响范围→验证方式] Relation evidence must support a current
        // participant head; proposal and apply both use this validation, covered
        // by the unlinked/stale/refuting relation regression tests.
        let has_current_support =
            if proposal.evidence_ids.is_empty() || !missing_evidence.is_empty() {
                false
            } else {
                self.relation_has_current_support(proposal)?
            };
        if errors.is_empty() && self.duplicate_relation(proposal)?.is_some() {
            errors.push("an equivalent active relation already exists".into());
        }
        Ok((errors, !has_current_support))
    }

    fn relation_has_current_support(&self, proposal: &RelationProposal) -> Result<bool> {
        let evidence_ids = normalized_evidence(&proposal.evidence_ids);
        if evidence_ids.is_empty() {
            return Ok(false);
        }
        // [修改内容→影响范围→验证方式] One set query handles the complete,
        // deduplicated evidence list without a new size cap or N+1 queries.
        let linked: Option<i64> = self
            .store
            .connection()
            .query_row(
                "SELECT 1 FROM canonical_evidence_link el
                 JOIN knowledge_object ko
                   ON ko.knowledge_id=el.subject_id
                  AND ko.head_revision=el.subject_revision
                  AND ko.state='active'
                 WHERE el.evidence_id IN (SELECT value FROM json_each(?1))
                   AND el.subject_id IN (?2,?3)
                   AND el.effect='supports'
                 LIMIT 1",
                params![
                    serde_json::to_string(&evidence_ids)?,
                    proposal.subject_id.as_str(),
                    proposal.object_id.as_str()
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(linked.is_some())
    }

    pub(super) fn validate_cleaning(
        &self,
        proposal: &CleaningProposal,
    ) -> Result<(Vec<String>, bool)> {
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

    pub(super) fn validate_summary(
        &self,
        proposal: &SummaryProposal,
    ) -> Result<(Vec<String>, bool)> {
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
