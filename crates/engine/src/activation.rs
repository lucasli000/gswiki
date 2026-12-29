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

/// Minimum calibration sample count required to claim statistical coverage.
pub const MIN_CALIBRATION_SAMPLES: usize = 30;

/// Threshold at which no score bounded by 1.0 can be auto-accepted.
pub const UNREACHABLE_CALIBRATION_THRESHOLD: f64 = 1.0 + 1e-6;

/// Score thresholds fitted from labelled `(score, is_correct)` calibration outcomes.
///
/// Never relies on model self-reported confidence: thresholds are chosen purely
/// from empirical outcomes with a Hoeffding upper confidence bound on error rate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalibrationProfile {
    pub theta_high: f64,
    pub theta_low: f64,
    pub sample_count: usize,
    pub min_coverage_target: f64,
}

impl CalibrationProfile {
    /// Reject non-finite values and inverted thresholds (`theta_low > theta_high`).
    pub fn validate(&self) -> crate::Result<()> {
        if !self.theta_high.is_finite()
            || !self.theta_low.is_finite()
            || !self.min_coverage_target.is_finite()
            || self.theta_low > self.theta_high
        {
            return Err(crate::EngineError::InvalidData(
                "calibration profile requires finite theta_high/theta_low/min_coverage_target and theta_low <= theta_high"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Conservative risk estimate `errors/n_acc + sqrt(ln(20) / (2*n_acc))` (Hoeffding δ=0.05).
pub fn hoeffding_risk_upper_bound(errors: usize, n_acc: usize) -> f64 {
    if n_acc == 0 {
        return 1.0;
    }
    let empirical = errors as f64 / n_acc as f64;
    let margin = (20.0_f64.ln() / (2.0 * n_acc as f64)).sqrt();
    empirical + margin
}

/// Fit `theta_high` to the lowest score threshold whose acceptance error upper
/// bound is `<= target_risk`, coverage `>= min_coverage`, and `n_acc >= 10`.
pub fn fit_calibration_profile(
    scores_and_labels: &[(f64, bool)],
    target_risk: f64,
    min_coverage: f64,
) -> CalibrationProfile {
    let sample_count = scores_and_labels.len();
    let safe_target_coverage = if min_coverage.is_finite() {
        min_coverage
    } else {
        1.0
    };
    let conservative = || CalibrationProfile {
        theta_high: UNREACHABLE_CALIBRATION_THRESHOLD,
        theta_low: UNREACHABLE_CALIBRATION_THRESHOLD * 0.8,
        sample_count,
        min_coverage_target: safe_target_coverage,
    };
    // 校准样本不足30条不宣称统计覆盖：强制返回不可自动放行的保守 profile。
    if sample_count < MIN_CALIBRATION_SAMPLES || !target_risk.is_finite() || target_risk < 0.0 {
        return conservative();
    }
    let mut samples: Vec<(f64, bool)> = scores_and_labels
        .iter()
        .copied()
        .filter(|(score, _)| score.is_finite())
        .collect();
    if samples.len() < MIN_CALIBRATION_SAMPLES {
        return conservative();
    }
    samples.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total = samples.len() as f64;
    let mut cursor = 0_usize;
    while cursor < samples.len() {
        let threshold = samples[cursor].0;
        // accept = score >= threshold; partition_point gives exact suffix for ties too.
        let start = samples.partition_point(|(score, _)| *score < threshold);
        let n_acc = samples.len() - start;
        let errors = samples[start..]
            .iter()
            .filter(|(_, is_correct)| !*is_correct)
            .count();
        let coverage = n_acc as f64 / total;
        if n_acc >= 10
            && coverage >= min_coverage
            && hoeffding_risk_upper_bound(errors, n_acc) <= target_risk
        {
            let theta_low = if threshold > 0.0 {
                threshold * 0.8
            } else {
                threshold - 1e-6
            };
            return CalibrationProfile {
                theta_high: threshold,
                theta_low,
                sample_count,
                min_coverage_target: min_coverage,
            };
        }
        cursor = samples.partition_point(|(score, _)| *score <= threshold);
    }
    conservative()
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

#[cfg(test)]
mod calibration_tests {
    use super::*;

    #[test]
    fn validate_checks_finiteness_and_threshold_order() {
        let ok = CalibrationProfile {
            theta_high: 0.85,
            theta_low: 0.68,
            sample_count: 200,
            min_coverage_target: 0.5,
        };
        assert!(ok.validate().is_ok());

        let mut bad = ok.clone();
        bad.theta_high = f64::INFINITY;
        assert!(bad.validate().is_err());
        bad = ok.clone();
        bad.theta_high = f64::NAN;
        assert!(bad.validate().is_err());
        bad = ok.clone();
        bad.theta_low = f64::NAN;
        assert!(bad.validate().is_err());
        bad = ok.clone();
        bad.theta_low = 0.9;
        assert!(bad.validate().is_err());
        bad = ok;
        bad.min_coverage_target = f64::INFINITY;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn fit_selects_lowest_valid_threshold_and_holds_risk_on_holdout() {
        let mut train: Vec<(f64, bool)> = Vec::new();
        for i in 0..200 {
            let score = 0.85 + (i % 100) as f64 * 0.001;
            let correct = i % 100 != 0; // 2 errors in high band (~1%)
            train.push((score, correct));
        }
        for i in 0..100 {
            let score = 0.10 + (i % 50) as f64 * 0.005;
            train.push((score, i % 2 == 0)); // 50% errors in low band
        }
        let target_risk = 0.1;
        let min_coverage = 0.5;
        let profile = fit_calibration_profile(&train, target_risk, min_coverage);
        profile.validate().unwrap();
        assert_eq!(profile.sample_count, 300);
        assert!((profile.theta_high - 0.85).abs() < 1e-9, "{profile:?}");
        assert!(profile.theta_low < profile.theta_high);
        assert!((profile.theta_low - profile.theta_high * 0.8).abs() < 1e-12);

        // Out-of-sample holdout drawn from the same two score regimes.
        let mut accepted = 0_usize;
        let mut errors = 0_usize;
        for i in 0..160 {
            let score = 0.85 + (i % 80) as f64 * 0.0018;
            let correct = i % 80 != 7; // ~1.25% error in high regime
            if score >= profile.theta_high {
                accepted += 1;
                if !correct {
                    errors += 1;
                }
            }
        }
        for i in 0..60 {
            let score = 0.10 + (i % 40) as f64 * 0.005;
            if score >= profile.theta_high && i % 2 == 0 {
                accepted += 1;
                errors += 1;
            }
        }
        assert!(
            accepted >= 80,
            "expected non-trivial acceptance, got {accepted}"
        );
        let holdout_error = errors as f64 / accepted as f64;
        assert!(
            holdout_error <= target_risk,
            "holdout error rate {holdout_error} exceeded target {target_risk}"
        );
    }

    #[test]
    fn fit_refuses_auto_pass_with_insufficient_samples_or_high_risk() {
        let tiny: Vec<(f64, bool)> = (0..5).map(|_| (0.99, true)).collect();
        let tiny_profile = fit_calibration_profile(&tiny, 0.1, 0.5);
        assert_eq!(tiny_profile.sample_count, 5);
        assert!(tiny_profile.theta_high.is_finite() && tiny_profile.theta_high > 1.0);
        assert!(tiny_profile.theta_low < tiny_profile.theta_high);
        tiny_profile.validate().unwrap();
        let json = serde_json::to_string(&tiny_profile).unwrap();
        assert!(!json.contains("Infinity") && !json.contains("null"));
        let decoded: CalibrationProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, tiny_profile);

        let mut noisy = Vec::new();
        for i in 0..100 {
            noisy.push(((i % 20) as f64 * 0.02, i % 2 == 0)); // max score 0.38, 50% error
        }
        let noisy_profile = fit_calibration_profile(&noisy, 0.05, 0.5);
        assert!(noisy_profile.theta_high > 1.0);
        assert!(noisy_profile.theta_high.is_finite());
        assert!(noisy_profile.theta_low < noisy_profile.theta_high);
        let json_noisy = serde_json::to_string(&noisy_profile).unwrap();
        assert!(!json_noisy.contains("Infinity") && !json_noisy.contains("null"));

        let empty = fit_calibration_profile(&[], 0.1, 0.5);
        assert_eq!(empty.sample_count, 0);
        assert!(empty.theta_high > 1.0 && empty.theta_low < empty.theta_high);
    }

    #[test]
    fn hoeffding_bound_is_conservative_and_monotone_in_errors() {
        assert_eq!(hoeffding_risk_upper_bound(1, 0), 1.0);
        let ub_clean = hoeffding_risk_upper_bound(0, 200);
        let ub_noisy = hoeffding_risk_upper_bound(10, 200);
        assert!(ub_clean > 0.0 && ub_clean < 0.1, "ub_clean={ub_clean}");
        assert!(ub_noisy > ub_clean);
    }
}
