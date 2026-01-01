//! Activation scoring: the ranking algorithm as one function with named dimensions.
//!
//! Ranking used to be a product of weights applied ad hoc in the search path, so a
//! dimension could only be added by editing that path and its effect was invisible.
//! Here every dimension is a term with a name, the result carries per-dimension
//! contributions, and the caller keeps the parts it needs. A term with no data returns
//! a neutral value rather than silently skewing the product.
//!
//! Model (cue-driven spreading activation):
//!
//! ```text
//! activation = cue_match
//!            * base_level          (recency x frequency x review strength)
//!            * context_match       (encoding specificity: domain, time window)
//!            * trust               (grounding x conflict x usability)
//!            * interference        (near-duplicate suppression)
//!            + spread              (multi-hop, family-weighted, decayed)
//! ```
//!
//! A caller with no activation above the threshold should abstain rather than return the
//! least-bad row; `should_abstain` names that decision instead of leaving it to each
//! surface.

use serde::{Deserialize, Serialize};

/// Every input one candidate can offer. Absent data is `None`, never a default that
/// looks like a real measurement.
#[derive(Debug, Clone, Default)]
pub struct Signals {
    pub cue_match: f64,
    pub accessed_at_days: Option<f64>,
    pub access_count: u32,
    pub review_interval_days: Option<f64>,
    pub domain_hit: bool,
    pub in_valid_window: Option<bool>,
    pub grounding: Option<Grounding>,
    pub conflicted: bool,
    pub usability: Option<f64>,
    pub duplicates_in_slice: u32,
    pub spread_paths: Vec<SpreadPath>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grounding {
    Unsupported,
    SingleSource,
    Corroborated,
    WellCorroborated,
}

/// One path from the cue into the candidate.
#[derive(Debug, Clone, Copy)]
pub struct SpreadPath {
    pub hops: u8,
    /// Semantic families decay slower than structural ones; a causal edge says more
    /// about relevance than two documents sharing a word.
    pub semantic: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Activation {
    pub total: f64,
    pub cue_match: f64,
    pub base_level: f64,
    pub context_match: f64,
    pub trust: f64,
    pub interference: f64,
    pub spread: f64,
}

/// Contribution of this candidate's own history.
///
/// Recency halves every 30 days; frequency is logarithmic so the tenth access matters
/// far less than the second, which is how base-level activation behaves. A missing
/// timestamp is neutral (1.0) rather than a penalty: absence of history is not evidence
/// of irrelevance.
pub fn base_level(signals: &Signals) -> f64 {
    let recency = match signals.accessed_at_days {
        Some(days) if days >= 0.0 => 0.5_f64.powf(days / 30.0),
        _ => 1.0,
    };
    let frequency = 1.0 + 0.3 * (1.0 + f64::from(signals.access_count)).ln();
    let review = match signals.review_interval_days {
        Some(interval) if interval > 0.0 => 1.0 + 0.1 * (1.0 + interval / 7.0).ln(),
        _ => 1.0,
    };
    recency * frequency * review
}

/// Encoding specificity: was this encoded in the context the cue names?
pub fn context_match(signals: &Signals) -> f64 {
    if signals.in_valid_window == Some(false) {
        return 0.3;
    }
    if signals.domain_hit {
        1.25
    } else {
        1.0
    }
}

/// Trust, from the integrity layer. Conflict is a penalty, not a display flag.
pub fn trust(signals: &Signals) -> f64 {
    let grounding = match signals.grounding {
        Some(Grounding::WellCorroborated) => 1.0,
        Some(Grounding::Corroborated) => 0.95,
        Some(Grounding::SingleSource) => 0.75,
        Some(Grounding::Unsupported) => 0.4,
        None => 0.8,
    };
    let usability = signals.usability.unwrap_or(1.0).clamp(0.0, 1.0);
    let conflict = if signals.conflicted { 0.7 } else { 1.0 };
    grounding * usability * conflict
}

/// Near-duplicates suppress each other instead of filling the slice.
pub fn interference(signals: &Signals) -> f64 {
    match signals.duplicates_in_slice {
        0 => 1.0,
        1 => 0.7,
        2 => 0.5,
        _ => 0.35,
    }
}

/// Multi-hop spreading with decay; semantic edges carry further than structural ones.
///
/// The caller multiplies this by `cue_match`: spreading is evidence about a candidate
/// that is already relevant. Left additive (as before), a barely-matching object with
/// any graph edge could outrank a strong exact match — an audit found exactly that
/// (RAG-3).
pub fn spread(signals: &Signals) -> f64 {
    signals
        .spread_paths
        .iter()
        .map(|path| {
            let base: f64 = if path.semantic { 0.6 } else { 0.35 };
            base.powi(i32::from(path.hops.max(1)))
        })
        .fold(0.0_f64, f64::max)
}

/// Full activation with its parts preserved for attribution.
pub fn activation(signals: &Signals) -> Activation {
    let base_level = base_level(signals);
    let context_match = context_match(signals);
    let trust = trust(signals);
    let interference = interference(signals);
    // Gated by cue relevance: no query match, no spread credit.
    let spread = spread(signals) * signals.cue_match;
    let total = signals.cue_match * base_level * context_match * trust * interference + spread;
    Activation {
        total,
        cue_match: signals.cue_match,
        base_level,
        context_match,
        trust,
        interference,
        spread,
    }
}

/// Threshold under which a caller should say "nothing relevant" rather than answer.
pub const ABSTAIN_BELOW: f64 = 0.06;

pub fn should_abstain(best: &[Activation]) -> bool {
    best.iter()
        .map(|activation| activation.total)
        .fold(0.0_f64, f64::max)
        < ABSTAIN_BELOW
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signals() -> Signals {
        Signals {
            cue_match: 1.0,
            accessed_at_days: Some(0.0),
            access_count: 9,
            review_interval_days: Some(7.0),
            domain_hit: true,
            in_valid_window: Some(true),
            grounding: Some(Grounding::Corroborated),
            conflicted: false,
            usability: Some(0.9),
            duplicates_in_slice: 0,
            spread_paths: vec![],
        }
    }

    #[test]
    fn dimensions_multiply_into_a_positive_activation() {
        let value = activation(&signals());
        assert!(value.total > 1.0, "{value:?}");
        assert!(value.base_level > 1.0, "history should raise it");
        assert_eq!(value.context_match, 1.25);
    }

    #[test]
    fn conflict_and_duplicates_depress_a_candidate() {
        let mut conflicted = signals();
        conflicted.conflicted = true;
        conflicted.duplicates_in_slice = 2;
        assert!(activation(&conflicted).total < activation(&signals()).total);
    }

    #[test]
    fn unsupported_evidence_is_penalised_hard() {
        let mut weak = signals();
        weak.grounding = Some(Grounding::Unsupported);
        weak.usability = Some(0.2);
        assert!(activation(&weak).total < 0.2 * activation(&signals()).total);
    }

    #[test]
    fn semantic_paths_carry_further_than_structural() {
        let mut semantic = signals();
        semantic.spread_paths = vec![SpreadPath {
            hops: 2,
            semantic: true,
        }];
        let mut structural = signals();
        structural.spread_paths = vec![SpreadPath {
            hops: 2,
            semantic: false,
        }];
        assert!(spread(&semantic) > spread(&structural));
    }

    #[test]
    fn spread_cannot_rescue_a_candidate_with_no_query_match() {
        let mut unreachable = signals();
        unreachable.cue_match = 0.0;
        unreachable.spread_paths = vec![SpreadPath {
            hops: 1,
            semantic: true,
        }];
        assert_eq!(activation(&unreachable).total, 0.0);
        // With a real match the spread still contributes.
        let mut matched = signals();
        matched.spread_paths = vec![SpreadPath {
            hops: 1,
            semantic: true,
        }];
        assert!(activation(&matched).total > activation(&signals()).total);
    }

    #[test]
    fn abstains_when_nothing_clears_the_threshold() {
        let mut weak = signals();
        weak.cue_match = 0.01;
        assert!(should_abstain(&[activation(&weak)]));
    }

    #[test]
    fn missing_history_is_neutral_not_punished() {
        let mut unknown = signals();
        unknown.accessed_at_days = None;
        unknown.access_count = 0;
        unknown.review_interval_days = None;
        assert!((base_level(&unknown) - 1.0).abs() < 1e-9);
    }
}
