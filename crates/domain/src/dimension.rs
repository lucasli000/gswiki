//! Open, high-dimensional semantic context. Built-in keys are examples, not a closed ontology.

use crate::{KnowledgeId, ParticipantTarget, RevisionId, ValidInterval};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DimensionKey(String);

impl DimensionKey {
    pub const BACKGROUND: &'static str = "core:background";
    pub const MOTIVATION: &'static str = "core:motivation";
    pub const SCENE: &'static str = "core:scene";
    pub const EVENT: &'static str = "core:event";
    pub const PERSON: &'static str = "core:person";
    pub const OBJECT: &'static str = "core:object";
    pub const TOOL: &'static str = "core:tool";
    pub const TECHNOLOGY: &'static str = "core:technology";

    pub fn new(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        let valid = (3..=128).contains(&value.len())
            && value.contains(':')
            && value.chars().all(|character| {
                character.is_ascii_lowercase()
                    || character.is_ascii_digit()
                    || matches!(character, ':' | '_' | '-' | '.')
            })
            && !value.starts_with(':')
            && !value.ends_with(':');
        if !valid {
            return Err(
                "dimension key must be a namespaced lowercase identifier (3..=128 bytes)".into(),
            );
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn predicate(&self) -> String {
        format!("dimension:{}", self.as_str())
    }

    pub fn from_predicate(predicate: &str) -> Option<Self> {
        Self::new(predicate.strip_prefix("dimension:")?).ok()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SemanticDistribution {
    pub mean: Option<f64>,
    pub variance: Option<f64>,
    pub weight: f64,
}

impl SemanticDistribution {
    pub fn validate(&self) -> Result<(), String> {
        if !self.weight.is_finite() || self.weight <= 0.0 {
            return Err("semantic dimension weight must be finite and positive".into());
        }
        if self.mean.is_some() != self.variance.is_some() {
            return Err("semantic mean and variance must be provided together".into());
        }
        if self.mean.is_some_and(|value| !value.is_finite())
            || self
                .variance
                .is_some_and(|value| !value.is_finite() || value <= 0.0)
        {
            return Err("semantic mean must be finite and variance must be positive".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DimensionValue {
    pub relation_id: KnowledgeId,
    pub revision_id: RevisionId,
    pub dimension: DimensionKey,
    pub target: ParticipantTarget,
    pub distribution: Option<SemanticDistribution>,
    pub valid: ValidInterval,
    pub evidence_count: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimensions_are_open_and_distributions_are_validated() {
        for key in [
            DimensionKey::BACKGROUND,
            DimensionKey::MOTIVATION,
            "domain:chemistry:reaction",
            "custom:arbitrary_dimension",
        ] {
            let dimension = DimensionKey::new(key).unwrap();
            assert_eq!(
                DimensionKey::from_predicate(&dimension.predicate()),
                Some(dimension)
            );
        }
        assert!(DimensionKey::new("closed").is_err());
        assert!(SemanticDistribution {
            mean: Some(0.0),
            variance: None,
            weight: 1.0
        }
        .validate()
        .is_err());
        assert!(SemanticDistribution {
            mean: Some(0.0),
            variance: Some(0.2),
            weight: 1.0
        }
        .validate()
        .is_ok());
    }
}
