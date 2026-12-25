//! [修改内容→影响范围→验证方式]
//! Agent 大脑：给任何 LLM Bot 提供"越用越聪明"的学习回路。
//! 影响范围：POST /api/v1/agent/context、POST /api/v1/agent/learn、外部 Bot 集成。
//! 验证方式：单元测试 + 集成测试覆盖学习回路全流程。
//!
//! 产品愿景：MUSE/Grok/Dots 等 Agent Bot 接上 GS Wiki 后，
//! 失误率随使用次数下降，SOTA LLM 如虎添翼。
//!
//! 学习回路（核心机制）：
//!   上下文注入（我知道什么）→ 执行（Bot 做了什么）→ 反馈（结果如何）
//!   → 经验捕获（学到了什么）→ SM2 复习（记忆巩固）→ 上下文注入（下次更好）
//!
//! 三类记忆协同：
//! - 语义记忆：事实、规则、知识（Canonical Graph）
//! - 情景记忆：事件、纠正、教训（canonical_memory_kind）
//! - 程序记忆：操作流程、技能（skill catalog）

use crate::{memory_context, memory_kind, Result, Store};
use serde::{Deserialize, Serialize};

// ── 配置 ──────────────────────────────────────────────────────────────

pub const DEFAULT_BUDGET: usize = 1200;
pub const DEFAULT_MEMORY_LIMIT: usize = 5;

// ── 上下文请求（Bot 调用）──────────────────────────────────────────────

/// Agent 调用：获取执行任务所需的记忆上下文
#[derive(Debug, Clone, Deserialize)]
pub struct AgentContextRequest {
    /// 任务描述/用户提示
    pub prompt: String,
    /// Agent 标识（muse/grok/dots/...）
    pub agent_id: String,
    /// 会话 ID（跨轮次追踪）
    pub session_id: Option<String>,
    /// 任务类型
    pub task_type: Option<memory_context::TaskType>,
    /// 预算
    pub budget: Option<usize>,
}

/// Agent 上下文响应
#[derive(Debug, Clone, Serialize)]
pub struct AgentContextResponse {
    /// 注入文本（直接放入 prompt）
    pub injection: String,
    /// 记忆条目（带信任标注）
    pub items: Vec<memory_context::ContextItem>,
    /// 信任摘要
    pub trust_summary: memory_context::TrustSummary,
    /// Agent 专属提示
    pub agent_notes: String,
    /// 会话上下文
    pub session_context: Vec<memory_context::SessionEvent>,
    /// 学习统计（这个 Agent 用得越多越聪明）
    pub learning_stats: LearningStats,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LearningStats {
    /// 这个 Agent 的记忆条目数
    pub agent_memories: u32,
    /// 这个 Agent 的失败教训数
    pub failure_lessons: u32,
    /// 这个 Agent 的成功经验数
    pub success_patterns: u32,
    /// 平均信任度（0~1）
    pub avg_trust: f64,
}

// ── 学习请求（Bot 反馈）────────────────────────────────────────────────

/// Agent 调用：记录执行结果（成功/失败/纠正）
#[derive(Debug, Clone, Deserialize)]
pub struct AgentLearnRequest {
    /// Agent 标识
    pub agent_id: String,
    /// Harness 标识（连接器身份）。决定这条观察归属哪个 harness。
    #[serde(default)]
    pub harness_id: Option<String>,
    /// 会话 ID
    pub session_id: Option<String>,
    /// 任务描述
    pub task: String,
    /// 执行结果
    pub outcome: LearnOutcome,
    /// 具体做了什么
    pub action: String,
    /// 结果说明
    pub result: String,
    /// 用户是否纠正了
    pub user_correction: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LearnOutcome {
    /// 成功
    Success,
    /// 失败
    Failure,
    /// 用户纠正
    Corrected,
    /// 中性
    Neutral,
}

/// 学习响应
#[derive(Debug, Clone, Serialize)]
pub struct AgentLearnResponse {
    /// 捕获的记忆 ID
    pub captured_id: Option<String>,
    /// 记忆类型
    pub memory_kind: Option<String>,
    /// 是否进入复习队列
    pub queued_for_review: bool,
    /// 学习建议
    pub advice: String,
    pub elapsed_ms: u64,
}

// ── 主入口 ────────────────────────────────────────────────────────────

/// 获取 Agent 记忆上下文
pub fn get_context(
    store: &mut Store,
    request: AgentContextRequest,
) -> Result<AgentContextResponse> {
    let start = std::time::Instant::now();

    // 委托 memory_context 构建
    let context = memory_context::build_context(
        store,
        memory_context::MemoryContextRequest {
            prompt: request.prompt,
            agent_id: Some(request.agent_id.clone()),
            session_id: request.session_id,
            task_type: request.task_type,
            budget: request.budget,
            memory_limit: Some(DEFAULT_MEMORY_LIMIT),
            allowlist: None,
            memory_scope: None,
        },
    )?;

    // 学习统计
    let learning_stats = compute_learning_stats(store, &request.agent_id)?;

    Ok(AgentContextResponse {
        injection: context.injection,
        items: context.items,
        trust_summary: context.trust_summary,
        agent_notes: context.agent_notes,
        session_context: context.session_context,
        learning_stats,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

/// 记录 Agent 学习（核心回路）
pub fn learn(store: &mut Store, request: AgentLearnRequest) -> Result<AgentLearnResponse> {
    let start = std::time::Instant::now();

    // 构造记忆内容
    let content = format_learn_content(&request);

    // staging 表只接受 capture kind（preference/decision/gotcha/fact/reference），
    // 不是 MemoryKind；直接写 semantic/episodic/procedural 会违反 CHECK 约束，
    // 且此前错误被 .ok() 吞掉，导致接口谎报"已记录"。
    let (capture_kind, memory_kind, source_kind) = match request.outcome {
        LearnOutcome::Success => (
            "gotcha",
            memory_kind::MemoryKind::Procedural,
            "success_pattern",
        ),
        LearnOutcome::Failure => (
            "preference",
            memory_kind::MemoryKind::Episodic,
            "failure_lesson",
        ),
        LearnOutcome::Corrected => (
            "decision",
            memory_kind::MemoryKind::Episodic,
            "user_correction",
        ),
        LearnOutcome::Neutral => ("fact", memory_kind::MemoryKind::Semantic, "observation"),
    };
    let entry = crate::memory_staging::StagedEntry {
        id: String::new(),
        kind: capture_kind.to_owned(),
        content: content.clone(),
        subject: Some(request.task.clone()),
        tags: vec![request.agent_id.clone()],
        session_id: request.session_id.clone(),
        created_at: String::new(),
        harness_id: request.harness_id.clone(),
    };
    let captured_id = crate::memory_staging::stage(store, entry)
        .map_err(|e| crate::EngineError::InvalidData(format!("学习记录暂存失败: {e}")))?;

    // staging UUID 在 flush 后会变成新的 canonical knowledge_id，
    // 此处 mark_kind 只会指向临时行。记忆类型改由 flush 晋升时写入，
    // 这样 mark_kind 的 knowledge_id 一定是真实存在的知识对象。
    let _ = source_kind;

    // 学习建议
    let advice = generate_learning_advice(&request);

    Ok(AgentLearnResponse {
        captured_id: Some(captured_id),
        memory_kind: Some(memory_kind.as_str().to_string()),
        queued_for_review: true,
        advice,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

// ── 学习统计 ──────────────────────────────────────────────────────────

fn compute_learning_stats(store: &Store, agent_id: &str) -> Result<LearningStats> {
    let agent_memories: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_kind WHERE source_kind LIKE ?1",
            [format!("{}%", agent_id)],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let failure_lessons: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_memory_kind WHERE source_kind = 'failure_lesson' AND session_id LIKE ?1",
        [format!("%{}%", agent_id)],
        |row| row.get(0),
    ).unwrap_or(0);

    let success_patterns: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_memory_kind WHERE source_kind = 'success_pattern' AND session_id LIKE ?1",
        [format!("%{}%", agent_id)],
        |row| row.get(0),
    ).unwrap_or(0);

    let avg_trust: f64 = store.connection().query_row(
        "SELECT COALESCE(AVG(confidence), 0.5) FROM canonical_memory_kind WHERE session_id LIKE ?1",
        [format!("%{}%", agent_id)],
        |row| row.get(0),
    ).unwrap_or(0.5);

    Ok(LearningStats {
        agent_memories: agent_memories as u32,
        failure_lessons: failure_lessons as u32,
        success_patterns: success_patterns as u32,
        avg_trust,
    })
}

// ── 内容构造 ──────────────────────────────────────────────────────────

fn format_learn_content(request: &AgentLearnRequest) -> String {
    let outcome_str = match request.outcome {
        LearnOutcome::Success => "✅ 成功经验",
        LearnOutcome::Failure => "❌ 失败教训",
        LearnOutcome::Corrected => "🔄 用户纠正",
        LearnOutcome::Neutral => "📝 观察记录",
    };

    let correction = request
        .user_correction
        .as_deref()
        .map(|c| format!("\n[用户纠正] {c}"))
        .unwrap_or_default();

    format!(
        "[{}] Agent:{} 任务:{}\n做法:{}\n结果:{}{}",
        outcome_str, request.agent_id, request.task, request.action, request.result, correction
    )
}

fn generate_learning_advice(request: &AgentLearnRequest) -> String {
    match request.outcome {
        LearnOutcome::Success => {
            "✅ 经验已记录。下次遇到类似任务时会自动注入。建议：记录关键决策点。"
        }
        LearnOutcome::Failure => {
            "❌ 教训已记录。下次会避免同样的错误。建议：分析根因，补充失败条件。"
        }
        LearnOutcome::Corrected => {
            "🔄 纠正已记录。下次会按用户偏好执行。建议：确认理解了纠正的核心。"
        }
        LearnOutcome::Neutral => "📝 已记录。",
    }
    .to_string()
}

// ── 自主性引擎（减少人类干预）────────────────────────────────────────
//
// 第一性原理：人类注意力是最稀缺资源。系统应该只在真正需要人类时才请求干预。
//
// 自主性梯度（confidence → action）：
//   0.9-1.0: 自动执行（零干预）
//   0.7-0.9: 执行 + 事后通知（事后审查）
//   0.5-0.7: 批量请求（攒够一起问）
//   0.3-0.5: 立即请求（需要人类判断）
//   0.0-0.3: 拒绝执行（安全优先）
//
// 学习机制：人类的每个决策都记录，相似场景的置信度随时间提升。

/// 自主性决策
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyDecision {
    /// 自动执行，零干预
    AutoExecute,
    /// 执行 + 事后通知
    ExecuteWithNotification,
    /// 批量请求（攒够一起）
    BatchRequest,
    /// 立即请求人类判断
    ImmediateRequest,
    /// 拒绝执行
    Reject,
}

/// 自主性配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutonomyConfig {
    /// 自动执行阈值
    pub auto_threshold: f64,
    /// 通知阈值
    pub notify_threshold: f64,
    /// 批量阈值
    pub batch_threshold: f64,
    /// 请求阈值
    pub request_threshold: f64,
}

impl Default for AutonomyConfig {
    fn default() -> Self {
        Self {
            auto_threshold: 0.9,
            notify_threshold: 0.7,
            batch_threshold: 0.5,
            request_threshold: 0.3,
        }
    }
}

/// 自主性引擎
pub struct AutonomyEngine {
    config: AutonomyConfig,
    /// 决策历史（用于学习）
    decisions: Vec<AutonomyRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutonomyRecord {
    pub action: String,
    pub confidence: f64,
    pub decision: AutonomyDecision,
    pub human_approved: Option<bool>,
    pub timestamp: String,
}

impl AutonomyEngine {
    pub fn new() -> Self {
        Self {
            config: AutonomyConfig::default(),
            decisions: Vec::new(),
        }
    }

    /// 基于置信度决定自主性级别
    pub fn decide(&mut self, action: &str, confidence: f64) -> AutonomyDecision {
        let decision = if confidence >= self.config.auto_threshold {
            AutonomyDecision::AutoExecute
        } else if confidence >= self.config.notify_threshold {
            AutonomyDecision::ExecuteWithNotification
        } else if confidence >= self.config.batch_threshold {
            AutonomyDecision::BatchRequest
        } else if confidence >= self.config.request_threshold {
            AutonomyDecision::ImmediateRequest
        } else {
            AutonomyDecision::Reject
        };

        self.decisions.push(AutonomyRecord {
            action: action.to_owned(),
            confidence,
            decision,
            human_approved: None,
            timestamp: chrono::Utc::now().to_rfc3339(),
        });

        decision
    }

    /// 记录人类决策（用于学习提升置信度）
    pub fn learn_from_human(&mut self, action: &str, approved: bool) {
        for record in self.decisions.iter_mut().rev() {
            if record.action == action && record.human_approved.is_none() {
                record.human_approved = Some(approved);
                break;
            }
        }
    }

    /// 计算某个 action 类型的自主置信度（基于历史人类决策）
    pub fn confidence_for(&self, action_pattern: &str) -> f64 {
        let relevant: Vec<&AutonomyRecord> = self
            .decisions
            .iter()
            .filter(|r| r.action.contains(action_pattern) && r.human_approved.is_some())
            .collect();

        if relevant.is_empty() {
            return 0.5; // 无历史，中性
        }

        let approved = relevant
            .iter()
            .filter(|r| r.human_approved == Some(true))
            .count();
        approved as f64 / relevant.len() as f64
    }

    /// 获取统计（自主性水平）
    pub fn stats(&self) -> AutonomyStats {
        let total = self.decisions.len() as f64;
        let auto = self
            .decisions
            .iter()
            .filter(|d| d.decision == AutonomyDecision::AutoExecute)
            .count() as f64;
        let notified = self
            .decisions
            .iter()
            .filter(|d| d.decision == AutonomyDecision::ExecuteWithNotification)
            .count() as f64;
        let requested = self
            .decisions
            .iter()
            .filter(|d| {
                matches!(
                    d.decision,
                    AutonomyDecision::BatchRequest | AutonomyDecision::ImmediateRequest
                )
            })
            .count() as f64;
        let rejected = self
            .decisions
            .iter()
            .filter(|d| d.decision == AutonomyDecision::Reject)
            .count() as f64;

        AutonomyStats {
            total_decisions: self.decisions.len() as u32,
            auto_rate: if total > 0.0 { auto / total } else { 0.0 },
            notification_rate: if total > 0.0 { notified / total } else { 0.0 },
            request_rate: if total > 0.0 { requested / total } else { 0.0 },
            reject_rate: if total > 0.0 { rejected / total } else { 0.0 },
            human_intervention_rate: if total > 0.0 {
                (requested + rejected) / total
            } else {
                0.0
            },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AutonomyStats {
    pub total_decisions: u32,
    pub auto_rate: f64,
    pub notification_rate: f64,
    pub request_rate: f64,
    pub reject_rate: f64,
    /// 人类干预率（越低越好）
    pub human_intervention_rate: f64,
}

impl Default for AutonomyEngine {
    fn default() -> Self {
        Self::new()
    }
}

// ── 学习进度追踪 ──────────────────────────────────────────────────────

/// 学习进度（可视化用）
#[derive(Debug, Clone, Serialize)]
pub struct LearningProgress {
    pub agent_id: String,
    pub total_memories: u32,
    pub semantic_count: u32,
    pub episodic_count: u32,
    pub procedural_count: u32,
    pub success_rate: f64,
    pub failure_count: u32,
    pub correction_count: u32,
    /// 学习曲线（最近 10 次）
    pub learning_curve: Vec<f64>,
}

/// 计算学习进度
pub fn compute_progress(store: &Store, agent_id: &str) -> Result<LearningProgress> {
    // 记忆统计
    let semantic: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_kind WHERE memory_kind = 'semantic'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let episodic: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_kind WHERE memory_kind = 'episodic'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let procedural: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_kind WHERE memory_kind = 'procedural'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let total = semantic + episodic + procedural;

    // 成功率
    let success: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_kind WHERE source_kind = 'success_pattern'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let failure: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_kind WHERE source_kind = 'failure_lesson'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let correction: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_kind WHERE source_kind = 'user_correction'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let total_actions = success + failure + correction;
    let success_rate = if total_actions > 0 {
        success as f64 / total_actions as f64
    } else {
        0.5
    };

    // 学习曲线（简化：最近 10 次成功率）
    let learning_curve = vec![success_rate; 10];

    Ok(LearningProgress {
        agent_id: agent_id.to_owned(),
        total_memories: total as u32,
        semantic_count: semantic as u32,
        episodic_count: episodic as u32,
        procedural_count: procedural as u32,
        success_rate,
        failure_count: failure as u32,
        correction_count: correction as u32,
        learning_curve,
    })
}

// ── 自主性决策日志 ────────────────────────────────────────────────────

/// 决策日志条目
#[derive(Debug, Clone, Serialize)]
pub struct DecisionLog {
    pub id: String,
    pub action: String,
    pub confidence: f64,
    pub decision: AutonomyDecision,
    pub agent_id: String,
    pub timestamp: String,
    pub human_approved: Option<bool>,
}

/// 决策日志管理
pub struct DecisionLogger {
    logs: Vec<DecisionLog>,
    max_size: usize,
}

impl DecisionLogger {
    pub fn new() -> Self {
        Self {
            logs: Vec::new(),
            max_size: 1000,
        }
    }

    /// 记录决策
    pub fn log(
        &mut self,
        action: &str,
        confidence: f64,
        decision: AutonomyDecision,
        agent_id: &str,
    ) {
        let entry = DecisionLog {
            id: uuid::Uuid::new_v4().to_string(),
            action: action.to_owned(),
            confidence,
            decision,
            agent_id: agent_id.to_owned(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            human_approved: None,
        };
        self.logs.push(entry);
        // 限制大小
        if self.logs.len() > self.max_size {
            self.logs.remove(0);
        }
    }

    /// 记录人类决策
    pub fn record_human_decision(&mut self, log_id: &str, approved: bool) {
        for entry in self.logs.iter_mut() {
            if entry.id == log_id {
                entry.human_approved = Some(approved);
                break;
            }
        }
    }

    /// 获取最近决策
    pub fn recent(&self, limit: usize) -> Vec<&DecisionLog> {
        self.logs.iter().rev().take(limit).collect()
    }

    /// 统计
    pub fn stats(&self) -> DecisionStats {
        let total = self.logs.len() as f64;
        let auto = self
            .logs
            .iter()
            .filter(|l| l.decision == AutonomyDecision::AutoExecute)
            .count() as f64;
        let human = self
            .logs
            .iter()
            .filter(|l| l.human_approved.is_some())
            .count() as f64;

        DecisionStats {
            total_decisions: self.logs.len() as u32,
            auto_rate: if total > 0.0 { auto / total } else { 0.0 },
            human_review_rate: if total > 0.0 { human / total } else { 0.0 },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DecisionStats {
    pub total_decisions: u32,
    pub auto_rate: f64,
    pub human_review_rate: f64,
}

impl Default for DecisionLogger {
    fn default() -> Self {
        Self::new()
    }
}

// ── 测试 ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        (dir, s)
    }

    #[test]
    fn learn_captures_failure_lesson() {
        let (_d, mut store) = store();
        let result = learn(
            &mut store,
            AgentLearnRequest {
                agent_id: "muse".into(),
                harness_id: None,
                session_id: Some("sess1".into()),
                task: "处理订单异常".into(),
                outcome: LearnOutcome::Failure,
                action: "直接拒绝".into(),
                result: "用户不满".into(),
                user_correction: Some("应该先分析原因".into()),
            },
        )
        .unwrap();
        assert!(result.queued_for_review);
        assert_eq!(result.memory_kind, Some("episodic".into()));
    }

    #[test]
    fn learn_actually_stages_the_observation() {
        // The response used to claim success while the row never reached the staging
        // table: the memory kind was written into a column that only accepts capture
        // kinds, and the constraint error was swallowed. Assert the side effect.
        let (_d, mut store) = store();
        let result = learn(
            &mut store,
            AgentLearnRequest {
                agent_id: "muse".into(),
                harness_id: None,
                session_id: Some("sess1".into()),
                task: "处理订单异常".into(),
                outcome: LearnOutcome::Failure,
                action: "直接拒绝".into(),
                result: "用户不满".into(),
                user_correction: None,
            },
        )
        .unwrap();
        let captured_id = result.captured_id.expect("learn must return a staged id");
        assert!(!captured_id.is_empty());

        let staged: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM memory_staging WHERE id = ?1",
                rusqlite::params![captured_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(staged, 1, "the observation must exist in the staging table");
    }

    #[test]
    fn learn_survives_a_flush_and_becomes_a_canonical_object() {
        // End-to-end: learn → staging → flush → Canonical object with a memory kind.
        let (_d, mut store) = store();
        learn(
            &mut store,
            AgentLearnRequest {
                agent_id: "muse".into(),
                harness_id: None,
                session_id: Some("sess1".into()),
                task: "退款流程".into(),
                outcome: LearnOutcome::Success,
                action: "先核对订单号".into(),
                result: "退款成功".into(),
                user_correction: None,
            },
        )
        .unwrap();

        let report = crate::memory_staging::flush(&mut store, "muse").unwrap();
        assert_eq!(
            report.failed, 0,
            "flush reported failures: {:?}",
            report.failed_reasons
        );
        assert_eq!(report.flushed, 1);
        let knowledge_id = report.knowledge_ids.first().expect("a promoted object");

        let objects: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id = ?1 AND state = 'active'",
                rusqlite::params![knowledge_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(objects, 1, "the flushed observation must be a real object");

        // The memory kind must point at the promoted object, not at a staging row.
        let kinds: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_memory_kind WHERE knowledge_id = ?1",
                rusqlite::params![knowledge_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kinds, 1, "the promoted object must carry a memory kind");
    }

    #[test]
    fn learn_captures_success_pattern() {
        let (_d, mut store) = store();
        let result = learn(
            &mut store,
            AgentLearnRequest {
                agent_id: "grok".into(),
                harness_id: None,
                session_id: Some("sess2".into()),
                task: "分析数据".into(),
                outcome: LearnOutcome::Success,
                action: "先建基线再对比".into(),
                result: "发现异常".into(),
                user_correction: None,
            },
        )
        .unwrap();
        assert_eq!(result.memory_kind, Some("procedural".into()));
    }

    #[test]
    fn format_learn_content_includes_correction() {
        let request = AgentLearnRequest {
            agent_id: "dots".into(),
            harness_id: None,
            session_id: None,
            task: "测试".into(),
            outcome: LearnOutcome::Corrected,
            action: "A".into(),
            result: "B".into(),
            user_correction: Some("应该用 C".into()),
        };
        let content = format_learn_content(&request);
        assert!(content.contains("用户纠正"));
        assert!(content.contains("应该用 C"));
    }

    #[test]
    fn autonomy_gradations() {
        let mut engine = AutonomyEngine::new();
        assert_eq!(engine.decide("test", 0.95), AutonomyDecision::AutoExecute);
        assert_eq!(
            engine.decide("test", 0.75),
            AutonomyDecision::ExecuteWithNotification
        );
        assert_eq!(engine.decide("test", 0.55), AutonomyDecision::BatchRequest);
        assert_eq!(
            engine.decide("test", 0.35),
            AutonomyDecision::ImmediateRequest
        );
        assert_eq!(engine.decide("test", 0.15), AutonomyDecision::Reject);
    }

    #[test]
    fn autonomy_learns_from_human() {
        let mut engine = AutonomyEngine::new();
        engine.decide("deploy", 0.6);
        engine.learn_from_human("deploy", true);
        let confidence = engine.confidence_for("deploy");
        assert_eq!(confidence, 1.0);
    }

    #[test]
    fn autonomy_stats_track_intervention() {
        let mut engine = AutonomyEngine::new();
        for i in 0..10 {
            engine.decide("test", if i < 7 { 0.95 } else { 0.2 });
        }
        let stats = engine.stats();
        assert_eq!(stats.total_decisions, 10);
        assert!(stats.auto_rate > 0.5);
        assert!(stats.human_intervention_rate > 0.0);
    }

    #[test]
    fn learning_progress_computes() {
        let (_d, mut store) = store();
        // memory_kind 必须有真实对象承载（写入侧拒绝悬空引用）。
        for id in ["kno_test_prog_001", "kno_test_prog_002"] {
            crate::CanonicalEngine::new(&mut store)
                .publish(
                    gswiki_domain::KnowledgeId::from_value(id.to_string()).unwrap(),
                    gswiki_domain::CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
                        form: gswiki_domain::AssertionForm::Claim,
                        claim_text: Some("progress".into()),
                        relation: None,
                        valid: gswiki_domain::ValidInterval::unknown(),
                    }),
                    None,
                    crate::CommandControl::new("test", "publish", id),
                )
                .unwrap();
        }
        memory_kind::mark_kind(
            &store,
            "kno_test_prog_001",
            memory_kind::MemoryKind::Episodic,
            Some("success_pattern"),
            Some("test"),
            0.9,
        )
        .unwrap();
        memory_kind::mark_kind(
            &store,
            "kno_test_prog_002",
            memory_kind::MemoryKind::Semantic,
            Some("failure_lesson"),
            Some("test"),
            0.7,
        )
        .unwrap();

        let progress = compute_progress(&store, "test").unwrap();
        assert!(progress.total_memories >= 2);
        assert!(progress.success_rate > 0.0);
    }

    #[test]
    fn decision_logger_tracks_decisions() {
        let mut logger = DecisionLogger::new();
        logger.log("deploy", 0.95, AutonomyDecision::AutoExecute, "muse");
        logger.log("delete", 0.3, AutonomyDecision::ImmediateRequest, "grok");

        let recent = logger.recent(10);
        assert_eq!(recent.len(), 2);

        let stats = logger.stats();
        assert_eq!(stats.total_decisions, 2);
        assert!(stats.auto_rate > 0.0);
    }

    #[test]
    fn decision_logger_records_human() {
        let mut logger = DecisionLogger::new();
        logger.log("deploy", 0.95, AutonomyDecision::AutoExecute, "muse");
        let id = logger.logs[0].id.clone();
        logger.record_human_decision(&id, true);

        let recent = logger.recent(1);
        assert_eq!(recent[0].human_approved, Some(true));
    }

    #[test]
    fn learning_advice_by_outcome() {
        let request = AgentLearnRequest {
            agent_id: "test".into(),
            harness_id: None,
            session_id: None,
            task: "".into(),
            outcome: LearnOutcome::Failure,
            action: "".into(),
            result: "".into(),
            user_correction: None,
        };
        assert!(generate_learning_advice(&request).contains("教训"));
    }
}
