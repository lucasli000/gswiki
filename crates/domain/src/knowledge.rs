use crate::{EvidenceId, KnowledgeId, RevisionId, SourceId, SourceRevisionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeKind {
    Concept,
    Topic,
    Assertion,
    Source,
    Evidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertionForm {
    Claim,
    Relation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum IntervalBound {
    Unknown,
    Unbounded,
    At(DateTime<Utc>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidInterval {
    pub from: IntervalBound,
    pub to: IntervalBound,
    pub source_expression: Option<String>,
}

impl ValidInterval {
    pub fn unknown() -> Self {
        Self {
            from: IntervalBound::Unknown,
            to: IntervalBound::Unknown,
            source_expression: None,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if let (IntervalBound::At(from), IntervalBound::At(to)) = (&self.from, &self.to) {
            if from >= to {
                return Err("valid interval must be non-empty and half-open [from, to)".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Measurement {
    pub value: f64,
    pub scale: String,
    pub unit: Option<String>,
}

impl Measurement {
    pub fn validate(&self) -> Result<(), String> {
        if !self.value.is_finite() || self.scale.trim().is_empty() {
            return Err("measurement requires a finite value and explicit scale".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum ParticipantTarget {
    Knowledge {
        id: KnowledgeId,
        basis_revision: Option<RevisionId>,
    },
    Literal {
        value: String,
        unit: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoleParticipant {
    pub role_id: String,
    pub ordinal: u16,
    pub target: ParticipantTarget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationPayload {
    pub predicate_id: String,
    pub participants: Vec<RoleParticipant>,
    pub strength: Option<Measurement>,
    /// Optional numeric coordinate and uncertainty for an open semantic dimension.
    #[serde(default)]
    pub distribution: Option<crate::SemanticDistribution>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssertionPayload {
    pub form: AssertionForm,
    pub claim_text: Option<String>,
    pub relation: Option<RelationPayload>,
    pub valid: ValidInterval,
}

impl AssertionPayload {
    pub fn validate(&self) -> Result<(), String> {
        self.valid.validate()?;
        match self.form {
            AssertionForm::Claim => {
                if self.claim_text.as_deref().unwrap_or("").trim().is_empty()
                    || self.relation.is_some()
                {
                    return Err("claim requires text and forbids a relation payload".into());
                }
            }
            AssertionForm::Relation => {
                if self.claim_text.is_some() {
                    return Err("relation must not duplicate a claim payload".into());
                }
                let relation = self
                    .relation
                    .as_ref()
                    .ok_or("relation payload is required")?;
                if relation.predicate_id.trim().is_empty() || relation.participants.is_empty() {
                    return Err("relation requires a predicate and participants".into());
                }
                if let Some(strength) = &relation.strength {
                    strength.validate()?;
                }
                if let Some(distribution) = &relation.distribution {
                    distribution.validate()?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectLifecycle {
    Active,
    Draining,
    Merged,
    Split,
    Retracted,
    Deprecated,
    NavigationHidden,
}

impl ObjectLifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Draining => "draining",
            Self::Merged => "merged",
            Self::Split => "split",
            Self::Retracted => "retracted",
            Self::Deprecated => "deprecated",
            Self::NavigationHidden => "navigation_hidden",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "payload", content = "value", rename_all = "snake_case")]
pub enum CanonicalPayload {
    Concept {
        name: String,
        aliases: Vec<String>,
        summary: String,
    },
    Topic {
        name: String,
        description: String,
    },
    Assertion(AssertionPayload),
}

impl CanonicalPayload {
    pub fn kind(&self) -> KnowledgeKind {
        match self {
            Self::Concept { .. } => KnowledgeKind::Concept,
            Self::Topic { .. } => KnowledgeKind::Topic,
            Self::Assertion(_) => KnowledgeKind::Assertion,
        }
    }

    pub fn assertion_form(&self) -> Option<AssertionForm> {
        match self {
            Self::Assertion(payload) => Some(payload.form),
            _ => None,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Concept { name, .. } | Self::Topic { name, .. } => {
                if name.trim().is_empty() {
                    return Err("concept or topic name is required".into());
                }
                Ok(())
            }
            Self::Assertion(payload) => payload.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionEnvelope {
    pub knowledge_id: KnowledgeId,
    pub revision_id: RevisionId,
    pub revision_no: u64,
    pub recorded_from: DateTime<Utc>,
    pub recorded_to: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceRevision {
    pub id: SourceRevisionId,
    pub source_id: SourceId,
    pub connector: String,
    pub external_version: Option<String>,
    pub content_hash: crate::ContentHash,
    pub observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceEffect {
    Supports,
    Refutes,
    Contextualizes,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceLink {
    pub evidence_id: EvidenceId,
    pub source_revision: SourceRevisionId,
    pub subject: KnowledgeId,
    pub subject_revision: RevisionId,
    pub effect: EvidenceEffect,
    pub locator: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relation_cannot_double_as_claim() {
        let payload = AssertionPayload {
            form: AssertionForm::Relation,
            claim_text: Some("duplicate".into()),
            relation: None,
            valid: ValidInterval::unknown(),
        };
        assert!(payload.validate().is_err());
    }

    #[test]
    fn interval_rejects_empty_ranges() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let interval = ValidInterval {
            from: IntervalBound::At(at),
            to: IntervalBound::At(at),
            source_expression: None,
        };
        assert!(interval.validate().is_err());
    }
}
