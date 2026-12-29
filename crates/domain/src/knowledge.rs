use crate::{EvidenceId, KnowledgeId, RevisionId, SourceId, SourceRevisionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// [修改内容→影响范围→验证方式]
// 扩展统一认知本体 5 个新 kind、强类型 payload 校验与 OriginTrust 信任标签；
// 仅影响 domain 契约与调用方编译期映射，不执行 I/O；由 domain 单测与 engine 集成测试覆盖。

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeKind {
    Concept,
    Topic,
    Assertion,
    Source,
    Evidence,
    Procedure,
    Policy,
    Episode,
    FailurePattern,
    Inquiry,
}

impl KnowledgeKind {
    /// 与数据库 `knowledge_object.kind` 一致的 snake_case 字符串（单点映射）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Concept => "concept",
            Self::Topic => "topic",
            Self::Assertion => "assertion",
            Self::Source => "source",
            Self::Evidence => "evidence",
            Self::Procedure => "procedure",
            Self::Policy => "policy",
            Self::Episode => "episode",
            Self::FailurePattern => "failure_pattern",
            Self::Inquiry => "inquiry",
        }
    }

    /// 从数据库或外部输入的 snake_case 字符串解析 `KnowledgeKind`。
    pub fn from_db_str(value: &str) -> Option<Self> {
        match value {
            "concept" => Some(Self::Concept),
            "topic" => Some(Self::Topic),
            "assertion" => Some(Self::Assertion),
            "source" => Some(Self::Source),
            "evidence" => Some(Self::Evidence),
            "procedure" => Some(Self::Procedure),
            "policy" => Some(Self::Policy),
            "episode" => Some(Self::Episode),
            "failure_pattern" => Some(Self::FailurePattern),
            "inquiry" => Some(Self::Inquiry),
            _ => None,
        }
    }
}

impl std::str::FromStr for KnowledgeKind {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::from_db_str(s).ok_or_else(|| format!("unknown knowledge kind {s}"))
    }
}

/// 来源信任不可变标签：标记 revision 内容来源的可信程度，用于下游 Guard 门控。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginTrust {
    HumanAsserted,
    SystemVerified,
    #[default]
    ModelDerivedReviewed,
    ExternalUntrusted,
}

impl OriginTrust {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HumanAsserted => "human_asserted",
            Self::SystemVerified => "system_verified",
            Self::ModelDerivedReviewed => "model_derived_reviewed",
            Self::ExternalUntrusted => "external_untrusted",
        }
    }

    pub fn from_db_str(value: &str) -> Option<Self> {
        match value {
            "human_asserted" => Some(Self::HumanAsserted),
            "system_verified" => Some(Self::SystemVerified),
            "model_derived_reviewed" => Some(Self::ModelDerivedReviewed),
            "external_untrusted" => Some(Self::ExternalUntrusted),
            _ => None,
        }
    }

    /// 是否允许该来源生成硬门控（HardGate / deny）规则：外部不可信内容永不授权硬策略。
    pub fn can_author_hard_policy(&self) -> bool {
        !matches!(self, Self::ExternalUntrusted)
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcedureMode {
    #[default]
    WorkflowHint,
    Executable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcedureStep {
    pub name: String,
    pub instruction: String,
    #[serde(default)]
    pub expected_state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcedurePayload {
    pub title: String,
    #[serde(default)]
    pub trigger_signals: Vec<String>,
    #[serde(default)]
    pub preconditions: Vec<String>,
    #[serde(default)]
    pub mode: ProcedureMode,
    #[serde(default)]
    pub steps: Vec<ProcedureStep>,
    #[serde(default = "default_param_schema")]
    pub param_schema: serde_json::Value,
    #[serde(default)]
    pub divergence_rules: Vec<String>,
    #[serde(default)]
    pub verifier_ref: Option<String>,
    #[serde(default)]
    pub valid_env_hash: Option<String>,
}

fn default_param_schema() -> serde_json::Value {
    serde_json::json!({})
}

impl ProcedurePayload {
    pub fn validate(&self) -> Result<(), String> {
        if self.title.trim().is_empty() {
            return Err("procedure title is required".into());
        }
        for step in &self.steps {
            if step.instruction.trim().is_empty() {
                return Err("procedure step instruction must not be empty".into());
            }
        }
        if self.mode == ProcedureMode::Executable && !self.param_schema.is_object() {
            return Err("executable procedure requires object param_schema".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyScopeKind {
    #[default]
    Preference,
    TeamNorm,
    SafetyRedline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyEnforcement {
    #[default]
    SoftAdvice,
    HardGate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyPayload {
    pub title: String,
    #[serde(default)]
    pub scope_kind: PolicyScopeKind,
    #[serde(default)]
    pub condition: String,
    pub statement: String,
    #[serde(default)]
    pub rule_expr: Option<serde_json::Value>,
    #[serde(default = "default_policy_priority")]
    pub priority: i32,
    #[serde(default)]
    pub enforcement: PolicyEnforcement,
}

fn default_policy_priority() -> i32 {
    100
}

impl PolicyPayload {
    pub fn validate(&self) -> Result<(), String> {
        if self.title.trim().is_empty() {
            return Err("policy title is required".into());
        }
        if self.statement.trim().is_empty() {
            return Err("policy statement is required".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeOutcome {
    Success,
    Failure,
    Corrected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodePayload {
    pub task_signature: String,
    pub outcome: EpisodeOutcome,
    #[serde(default)]
    pub key_actions_summary: Vec<String>,
    #[serde(default)]
    pub external_verified: bool,
    #[serde(default)]
    pub root_cause_class: Option<String>,
    #[serde(default)]
    pub session_hash: Option<String>,
}

impl EpisodePayload {
    pub fn validate(&self) -> Result<(), String> {
        if self.task_signature.trim().is_empty() {
            return Err("episode task_signature is required".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailurePatternPayload {
    pub title: String,
    pub match_signature: String,
    #[serde(default)]
    pub precondition: String,
    pub bad_outcome: String,
    #[serde(default)]
    pub root_cause_class: Option<String>,
    pub correction: String,
    #[serde(default = "default_failure_severity")]
    pub severity: String,
}

fn default_failure_severity() -> String {
    "medium".into()
}

impl FailurePatternPayload {
    pub fn validate(&self) -> Result<(), String> {
        if self.title.trim().is_empty() {
            return Err("failure pattern title is required".into());
        }
        if self.match_signature.trim().is_empty() {
            return Err("failure pattern match_signature is required".into());
        }
        if self.bad_outcome.trim().is_empty() {
            return Err("failure pattern bad_outcome is required".into());
        }
        if self.correction.trim().is_empty() {
            return Err("failure pattern correction is required".into());
        }
        if !matches!(
            self.severity.as_str(),
            "low" | "medium" | "high" | "critical"
        ) {
            return Err("failure pattern severity must be low|medium|high|critical".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InquiryStatus {
    #[default]
    Open,
    Researching,
    Resolved,
    UnresolvedNoSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InquiryPayload {
    pub question: String,
    #[serde(default)]
    pub trigger_signals: Vec<String>,
    #[serde(default)]
    pub priority_score: f64,
    #[serde(default)]
    pub status: InquiryStatus,
}

impl InquiryPayload {
    pub fn validate(&self) -> Result<(), String> {
        if self.question.trim().is_empty() {
            return Err("inquiry question is required".into());
        }
        if !self.priority_score.is_finite() || self.priority_score < 0.0 {
            return Err("inquiry priority_score must be finite and non-negative".into());
        }
        Ok(())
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
    Procedure(ProcedurePayload),
    Policy(PolicyPayload),
    Episode(EpisodePayload),
    FailurePattern(FailurePatternPayload),
    Inquiry(InquiryPayload),
}

impl CanonicalPayload {
    pub fn kind(&self) -> KnowledgeKind {
        match self {
            Self::Concept { .. } => KnowledgeKind::Concept,
            Self::Topic { .. } => KnowledgeKind::Topic,
            Self::Assertion(_) => KnowledgeKind::Assertion,
            Self::Procedure(_) => KnowledgeKind::Procedure,
            Self::Policy(_) => KnowledgeKind::Policy,
            Self::Episode(_) => KnowledgeKind::Episode,
            Self::FailurePattern(_) => KnowledgeKind::FailurePattern,
            Self::Inquiry(_) => KnowledgeKind::Inquiry,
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
            Self::Procedure(payload) => payload.validate(),
            Self::Policy(payload) => payload.validate(),
            Self::Episode(payload) => payload.validate(),
            Self::FailurePattern(payload) => payload.validate(),
            Self::Inquiry(payload) => payload.validate(),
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

    #[test]
    fn knowledge_kind_new_variants_have_single_snake_case_mapping() {
        let expected = [
            (KnowledgeKind::Concept, "concept"),
            (KnowledgeKind::Topic, "topic"),
            (KnowledgeKind::Assertion, "assertion"),
            (KnowledgeKind::Procedure, "procedure"),
            (KnowledgeKind::Policy, "policy"),
            (KnowledgeKind::Episode, "episode"),
            (KnowledgeKind::FailurePattern, "failure_pattern"),
            (KnowledgeKind::Inquiry, "inquiry"),
        ];
        for (kind, text) in expected {
            assert_eq!(kind.as_str(), text);
            assert_eq!(KnowledgeKind::from_db_str(text), Some(kind));
            assert_eq!(serde_json::to_string(&kind).unwrap(), format!("\"{text}\""));
            assert_eq!(text.parse::<KnowledgeKind>().unwrap(), kind);
        }
        assert_eq!(KnowledgeKind::from_db_str("bogus"), None);
        assert_eq!(KnowledgeKind::Source.as_str(), "source");
        assert_eq!(KnowledgeKind::Evidence.as_str(), "evidence");
    }

    #[test]
    fn origin_trust_mapping_and_hard_policy_gate() {
        let cases = [
            (OriginTrust::HumanAsserted, "human_asserted", true),
            (OriginTrust::SystemVerified, "system_verified", true),
            (
                OriginTrust::ModelDerivedReviewed,
                "model_derived_reviewed",
                true,
            ),
            (OriginTrust::ExternalUntrusted, "external_untrusted", false),
        ];
        for (trust, text, can_author) in cases {
            assert_eq!(trust.as_str(), text);
            assert_eq!(OriginTrust::from_db_str(text), Some(trust));
            assert_eq!(trust.can_author_hard_policy(), can_author);
            assert_eq!(
                serde_json::to_string(&trust).unwrap(),
                format!("\"{text}\"")
            );
            let decoded: OriginTrust = serde_json::from_str(&format!("\"{text}\"")).unwrap();
            assert_eq!(decoded, trust);
        }
        assert_eq!(OriginTrust::from_db_str("unknown"), None);
    }

    fn sample_procedure() -> ProcedurePayload {
        ProcedurePayload {
            title: "部署回滚".into(),
            trigger_signals: vec!["deploy_failed".into()],
            preconditions: vec!["有上一版本镜像".into()],
            mode: ProcedureMode::Executable,
            steps: vec![ProcedureStep {
                name: "切回镜像".into(),
                instruction: "执行回滚脚本".into(),
                expected_state: Some("health=ok".into()),
            }],
            param_schema: serde_json::json!({"type":"object"}),
            divergence_rules: vec!["失败两次则停止".into()],
            verifier_ref: Some("deploy-verify".into()),
            valid_env_hash: None,
        }
    }

    #[test]
    fn procedure_payload_validation_and_defaults() {
        assert!(CanonicalPayload::Procedure(sample_procedure())
            .validate()
            .is_ok());
        assert_eq!(
            CanonicalPayload::Procedure(sample_procedure()).kind(),
            KnowledgeKind::Procedure
        );

        let minimal: ProcedurePayload = serde_json::from_str(r#"{"title":"最小流程"}"#).unwrap();
        assert_eq!(minimal.mode, ProcedureMode::WorkflowHint);
        assert_eq!(minimal.param_schema, serde_json::json!({}));
        assert!(minimal.steps.is_empty());
        assert!(minimal.validate().is_ok());

        let mut bad = sample_procedure();
        bad.title = "  ".into();
        assert!(bad.validate().is_err());

        let mut bad_step = sample_procedure();
        bad_step.steps.push(ProcedureStep {
            name: "空步骤".into(),
            instruction: "".into(),
            expected_state: None,
        });
        assert!(bad_step.validate().is_err());

        let mut bad_schema = sample_procedure();
        bad_schema.param_schema = serde_json::json!(["not-object"]);
        assert!(bad_schema.validate().is_err());
    }

    #[test]
    fn policy_payload_validation_and_defaults() {
        let minimal: PolicyPayload =
            serde_json::from_str(r#"{"title":"资金红线","statement":"未经确认不得支付"}"#).unwrap();
        assert_eq!(minimal.scope_kind, PolicyScopeKind::Preference);
        assert_eq!(minimal.enforcement, PolicyEnforcement::SoftAdvice);
        assert_eq!(minimal.priority, 100);
        assert!(minimal.condition.is_empty());
        assert!(minimal.validate().is_ok());

        let mut bad_title = minimal.clone();
        bad_title.title = "".into();
        assert!(bad_title.validate().is_err());
        let mut bad_stmt = minimal;
        bad_stmt.statement = " ".into();
        assert!(bad_stmt.validate().is_err());

        assert_eq!(
            serde_json::to_value(PolicyScopeKind::SafetyRedline).unwrap(),
            serde_json::json!("safety_redline")
        );
        assert_eq!(
            serde_json::to_value(PolicyEnforcement::HardGate).unwrap(),
            serde_json::json!("hard_gate")
        );
    }

    #[test]
    fn episode_payload_validation_and_defaults() {
        let minimal: EpisodePayload =
            serde_json::from_str(r#"{"task_signature":"修复编译","outcome":"corrected"}"#).unwrap();
        assert!(!minimal.external_verified);
        assert!(minimal.key_actions_summary.is_empty());
        assert!(minimal.validate().is_ok());
        assert_eq!(
            CanonicalPayload::Episode(minimal.clone()).kind(),
            KnowledgeKind::Episode
        );

        let mut bad = minimal;
        bad.task_signature = "".into();
        assert!(bad.validate().is_err());
        assert_eq!(
            serde_json::to_value(EpisodeOutcome::Success).unwrap(),
            serde_json::json!("success")
        );
        assert_eq!(
            serde_json::to_value(EpisodeOutcome::Failure).unwrap(),
            serde_json::json!("failure")
        );
    }

    #[test]
    fn failure_pattern_payload_validation_and_severity() {
        let minimal: FailurePatternPayload = serde_json::from_str(
            r#"{"title":"迁移锁冲突","match_signature":"database locked","bad_outcome":"升级超时","correction":"先关闭占用连接"}"#,
        )
        .unwrap();
        assert_eq!(minimal.severity, "medium");
        assert!(minimal.precondition.is_empty());
        assert!(minimal.validate().is_ok());
        assert_eq!(
            CanonicalPayload::FailurePattern(minimal.clone()).kind(),
            KnowledgeKind::FailurePattern
        );

        for severity in ["low", "medium", "high", "critical"] {
            let mut ok = minimal.clone();
            ok.severity = severity.into();
            assert!(ok.validate().is_ok());
        }
        let mut bad_sev = minimal.clone();
        bad_sev.severity = "urgent".into();
        assert!(bad_sev.validate().is_err());

        let mut bad_corr = minimal.clone();
        bad_corr.correction = " ".into();
        assert!(bad_corr.validate().is_err());
        let mut bad_outcome = minimal.clone();
        bad_outcome.bad_outcome = "".into();
        assert!(bad_outcome.validate().is_err());
        let mut bad_sig = minimal;
        bad_sig.match_signature = "".into();
        assert!(bad_sig.validate().is_err());
    }

    #[test]
    fn inquiry_payload_validation_and_defaults() {
        let minimal: InquiryPayload =
            serde_json::from_str(r#"{"question":"为什么 WAL 重启后未合并？"}"#).unwrap();
        assert_eq!(minimal.priority_score, 0.0);
        assert_eq!(minimal.status, InquiryStatus::Open);
        assert!(minimal.validate().is_ok());
        assert_eq!(
            CanonicalPayload::Inquiry(minimal.clone()).kind(),
            KnowledgeKind::Inquiry
        );

        let mut neg = minimal.clone();
        neg.priority_score = -0.01;
        assert!(neg.validate().is_err());
        let mut nan = minimal.clone();
        nan.priority_score = f64::NAN;
        assert!(nan.validate().is_err());
        let mut inf = minimal.clone();
        inf.priority_score = f64::INFINITY;
        assert!(inf.validate().is_err());

        let empty_q = InquiryPayload {
            question: "  ".into(),
            ..minimal.clone()
        };
        assert!(empty_q.validate().is_err());
        assert_eq!(
            serde_json::to_value(InquiryStatus::UnresolvedNoSource).unwrap(),
            serde_json::json!("unresolved_no_source")
        );
    }

    #[test]
    fn canonical_payload_serializes_new_variants_with_tag() {
        let payload = CanonicalPayload::Policy(PolicyPayload {
            title: "发布规范".into(),
            scope_kind: PolicyScopeKind::TeamNorm,
            condition: "周五".into(),
            statement: "周五不发布大版本".into(),
            rule_expr: None,
            priority: 50,
            enforcement: PolicyEnforcement::HardGate,
        });
        let value = serde_json::to_value(&payload).unwrap();
        assert_eq!(value["payload"], serde_json::json!("policy"));
        let decoded: CanonicalPayload = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, payload);
    }
}
