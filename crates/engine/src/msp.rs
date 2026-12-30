//! [修改内容→影响范围→验证方式]
//! MSP — Memory Service Protocol。任意 Agent Harness 接入 GS Wiki 的唯一契约。
//! 影响范围：HTTP /api/v1/msp、SDK、连接器生成器、DSH 记忆桥。
//! 验证方式：单元测试覆盖事件分派、参数校验与错误码；集成测试跑完整闭环。
//!
//! 第一性原理：一个外部记忆系统的价值只在四个动作上兑现——
//! 取上下文、记成功、记失败、记反馈。任何 Harness 都恰好有这四个动作，
//! 只是触发时机不同（pre-step / turn-stopping / error / session-end / file-save）。
//! 因此协议只定义这四类事件加一个生命周期收尾，任何 Harness 用一个 POST 即可接入。
//!
//! 设计取舍：
//! - HTTP + JSON 而非 gRPC/WebSocket：Python/TS/Go/Java 零依赖即可接入。
//! - 统一信封而非每类事件一个端点：连接器只需一个函数，错误处理也只有一套。
//! - 事件语义而非传输语义：本地、远程、同机、异机走同一套逻辑。

use crate::{Result, Store};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use sha2::Digest;

/// 协议版本。连接器应校验该值，避免与服务端语义漂移后静默错配。
pub const PROTOCOL_VERSION: &str = "msp/1";

/// 事件类型。
///
/// 命名规则：`领域.动作`。四个信号事件对应记忆系统的四种学习来源，
/// `context.request` 是主动拉取上下文，`memory.access` 是显式访问反馈写事件，
/// `lifecycle.end` 是收尾结算。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// Harness 需要上下文注入。payload: prompt + 可选预算。
    ContextRequest,
    /// 这次做对了。payload: task/action/result。
    SignalSuccess,
    /// 这次错了。payload: task/action/result/correction。
    SignalFailure,
    /// 用户纠正了做法。payload: task/action/result/correction。
    SignalCorrected,
    /// 用户给了明确反馈。payload: content/rating。
    SignalFeedback,
    /// 会话或任务结束，触发结算与巩固。payload: 可空。
    LifecycleEnd,
    /// 渲染引用访问反馈。payload: action/operation_id/decision_id/rank_state_epoch/memory_scope/knowledge_ids/event_id/occurred_at。
    MemoryAccess,
    /// Pre-action 确定性护栏检查（只读纯内存求值）。payload: GuardRequest JSON。
    GuardCheck,
    /// 工具执行后脱敏轨迹批量上报（写事件，单事务批量插入）。payload: { events: [...] } 或单事件。
    TrajectoryReport,
    /// 上下文拉取增强：等价 `context.request` 的 compute+persist 路径。payload 同 `context.request`。
    ContextPull,
    /// 脑/护栏代际与规则指纹增量同步（只读）。payload: 可选 `since_generation`、`limit`。
    BrainChanges,
}

impl EventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ContextRequest => "context.request",
            Self::SignalSuccess => "signal.success",
            Self::SignalFailure => "signal.failure",
            Self::SignalCorrected => "signal.corrected",
            Self::SignalFeedback => "signal.feedback",
            Self::LifecycleEnd => "lifecycle.end",
            Self::MemoryAccess => "memory.access",
            Self::GuardCheck => "guard.check",
            Self::TrajectoryReport => "trajectory.report",
            Self::ContextPull => "context.pull",
            Self::BrainChanges => "brain.changes",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "context.request" => Some(Self::ContextRequest),
            "signal.success" => Some(Self::SignalSuccess),
            "signal.failure" => Some(Self::SignalFailure),
            "signal.corrected" => Some(Self::SignalCorrected),
            "signal.feedback" => Some(Self::SignalFeedback),
            "lifecycle.end" => Some(Self::LifecycleEnd),
            "memory.access" => Some(Self::MemoryAccess),
            "guard.check" => Some(Self::GuardCheck),
            "trajectory.report" => Some(Self::TrajectoryReport),
            "context.pull" => Some(Self::ContextPull),
            "brain.changes" => Some(Self::BrainChanges),
            _ => None,
        }
    }

    /// 该事件是否需要写权限。
    ///
    /// 取上下文（`context.request` / `context.pull`）、行动前护栏检查（`guard.check`）与
    /// 代际/规则指纹同步（`brain.changes`）是读；其余（含 `memory.access` 与
    /// `trajectory.report`）都是写。连接器据此决定是否必须出示 owner 凭据。
    pub fn requires_write(&self) -> bool {
        !matches!(
            self,
            Self::ContextRequest | Self::ContextPull | Self::GuardCheck | Self::BrainChanges
        )
    }
}

/// 统一事件信封。任何 Harness 发出的每条消息都是这个形状。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    /// 协议版本。缺失时按当前版本处理，便于早期连接器直接工作。
    #[serde(default)]
    pub protocol: String,
    /// Harness 标识，例如 "dsh"、"claude-code"、"cursor"。
    pub harness: String,
    /// 会话标识，可空。
    #[serde(default)]
    pub session_id: Option<String>,
    /// Agent 标识，可空。
    #[serde(default)]
    pub agent_id: Option<String>,
    /// 事件类型。
    pub event: String,
    /// 事件负载。
    #[serde(default)]
    pub payload: serde_json::Value,
}

impl Envelope {
    pub fn new(harness: &str, event: EventKind) -> Self {
        Self {
            protocol: PROTOCOL_VERSION.to_owned(),
            harness: harness.to_owned(),
            session_id: None,
            agent_id: None,
            event: event.as_str().to_owned(),
            payload: serde_json::Value::Null,
        }
    }

    pub fn with_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_agent(mut self, agent_id: impl Into<String>) -> Self {
        self.agent_id = Some(agent_id.into());
        self
    }

    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = payload;
        self
    }

    /// 校验信封。错误信息面向连接器作者，必须可操作。
    pub fn validate(&self) -> std::result::Result<EventKind, MspError> {
        if !self.protocol.is_empty() && self.protocol != PROTOCOL_VERSION {
            return Err(MspError::unsupported_protocol(self.protocol.clone()));
        }
        let harness = self.harness.trim();
        if harness.is_empty() {
            return Err(MspError::invalid("harness is required".into()));
        }
        if harness.chars().count() > 80 {
            return Err(MspError::invalid(
                "harness must be at most 80 characters".into(),
            ));
        }
        EventKind::parse(&self.event).ok_or_else(|| {
            MspError::invalid(format!(
                "unknown event {:?}; supported events are {}",
                self.event,
                ALL_EVENTS
                    .iter()
                    .map(|e| e.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
    }
}

/// 协议支持的全部事件。
pub const ALL_EVENTS: [EventKind; 11] = [
    EventKind::ContextRequest,
    EventKind::SignalSuccess,
    EventKind::SignalFailure,
    EventKind::SignalCorrected,
    EventKind::SignalFeedback,
    EventKind::LifecycleEnd,
    EventKind::MemoryAccess,
    EventKind::GuardCheck,
    EventKind::TrajectoryReport,
    EventKind::ContextPull,
    EventKind::BrainChanges,
];

/// 协议错误。`code` 是稳定的机器可读标识，连接器可据此分支。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MspError {
    pub code: String,
    pub message: String,
}

impl MspError {
    fn invalid(message: String) -> Self {
        Self {
            code: "EMSP_INVALID".into(),
            message,
        }
    }

    fn unsupported_protocol(version: String) -> Self {
        Self {
            code: "EMSP_PROTOCOL".into(),
            message: format!(
                "protocol {version} is not supported; this service speaks {PROTOCOL_VERSION}"
            ),
        }
    }
}

impl std::fmt::Display for MspError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl From<MspError> for crate::EngineError {
    fn from(error: MspError) -> Self {
        crate::EngineError::InvalidData(error.message)
    }
}

/// 事件处理结果。字段随事件变化，未使用的字段保持空。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventResult {
    /// 事件类型。
    pub event: String,
    /// 是否应当注入。取上下文事件才有意义。
    #[serde(default)]
    pub should_inject: bool,
    /// 注入文本（可直接放进 prompt）。
    #[serde(default)]
    pub injection: String,
    /// 命中的记忆。
    #[serde(default)]
    pub hits: Vec<crate::memory_inject::InjectHit>,
    /// 到期复习项。
    #[serde(default)]
    pub due: Vec<crate::memory_inject::DueItem>,
    /// 记忆分类。
    #[serde(default)]
    pub memory_kind: Option<String>,
    /// 暂存条目 id。
    #[serde(default)]
    pub captured_id: Option<String>,
    /// 是否已进入待结算队列。
    #[serde(default)]
    pub queued: bool,
    /// 反馈 id。
    #[serde(default)]
    pub feedback_id: Option<String>,
    /// 结算结果。
    #[serde(default)]
    pub flushed: u64,
    /// 晋升出的知识对象。
    #[serde(default)]
    pub promoted: Vec<String>,
    /// 耗时。
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<gswiki_domain::DecisionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_state_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_scope: Option<crate::memory_event::MemoryScope>,
    #[serde(default)]
    pub rendered_ids: Vec<String>,
    #[serde(default)]
    pub inserted: u64,
    #[serde(default)]
    pub duplicate: u64,
    #[serde(default)]
    pub ignored_unrendered: u64,
    /// (knowledge_id, revision_id) 内部携带给 render manifest 持久化，不进 JSON。
    #[serde(skip)]
    pub render_items: Vec<(String, String)>,
    /// 扩展事件的完整结构化载荷（如 `GuardDecision` 或 `brain.changes` 状态）。
    /// 既有 7 类事件恒为 `None` 且不序列化，线协议保持字节级兼容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    /// 扩展事件的顶层便捷字段（如 `action`/`accepted`/`rules_hash`），默认空 map 不产出额外键。
    #[serde(flatten, default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl EventResult {
    fn new(event: EventKind) -> Self {
        Self {
            event: event.as_str().to_owned(),
            should_inject: false,
            injection: String::new(),
            hits: vec![],
            due: vec![],
            memory_kind: None,
            captured_id: None,
            queued: false,
            feedback_id: None,
            flushed: 0,
            promoted: vec![],
            elapsed_ms: 0,
            operation_id: None,
            decision_id: None,
            rank_state_epoch: None,
            memory_scope: None,
            rendered_ids: vec![],
            inserted: 0,
            duplicate: 0,
            ignored_unrendered: 0,
            render_items: vec![],
            data: None,
            extra: serde_json::Map::new(),
        }
    }
}

/// 处理一条事件（无向量兼容入口）。
///
/// 保留旧签名以兼容既有调用方：`context.request` 不走向量检索。
/// 已配置 Embedder 的通用入口应调用 [`handle_with_embedder`]。
pub fn handle(store: &mut Store, envelope: &Envelope) -> Result<EventResult> {
    handle_with_embedder(store, envelope, None)
}

/// 处理一条事件，并可向 `context.request` 传入向量 Embedder。
///
/// 这是协议的唯一执行点：所有 Harness 的所有行为最终都收敛到这里，
/// 因此"学习闭环是否真的闭合"只需要在一个地方验证。
pub fn handle_with_embedder(
    store: &mut Store,
    envelope: &Envelope,
    embedder: Option<&dyn crate::model::Embedder>,
) -> Result<EventResult> {
    let start = std::time::Instant::now();
    let kind = envelope
        .validate()
        .map_err(|error| crate::EngineError::InvalidData(error.message))?;

    let mut result = match kind {
        EventKind::ContextRequest => handle_context_with_embedder(store, envelope, embedder)?,
        EventKind::MemoryAccess => handle_memory_access(store, envelope)?,
        EventKind::SignalSuccess => handle_signal(store, envelope, LearnSignal::Success)?,
        EventKind::SignalFailure => handle_signal(store, envelope, LearnSignal::Failure)?,
        EventKind::SignalCorrected => handle_signal(store, envelope, LearnSignal::Corrected)?,
        EventKind::SignalFeedback => handle_feedback(store, envelope)?,
        EventKind::LifecycleEnd => handle_lifecycle(store, envelope)?,
        EventKind::GuardCheck => handle_guard_check(store, envelope)?,
        EventKind::TrajectoryReport => handle_trajectory_report(store, envelope)?,
        EventKind::ContextPull => handle_context_pull_with_embedder(store, envelope, embedder)?,
        EventKind::BrainChanges => handle_brain_changes(store, envelope)?,
    };
    result.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(result)
}

fn parse_memory_scope_value(
    value: Option<&serde_json::Value>,
) -> Result<Option<crate::memory_event::MemoryScope>> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => {
            let scope: crate::memory_event::MemoryScope = serde_json::from_value(value.clone())
                .map_err(|error| {
                    crate::EngineError::InvalidData(format!("invalid memory_scope: {error}"))
                })?;
            crate::memory_event::MemoryScope::new(scope.scope_type, &scope.scope_id).map(Some)
        }
    }
}

fn handle_memory_access(store: &mut Store, envelope: &Envelope) -> Result<EventResult> {
    let payload = &envelope.payload;
    let action = match payload.get("action").and_then(|v| v.as_str()) {
        Some("exposed") => crate::render_feedback::RenderFeedbackAction::Exposed,
        Some("opened") => crate::render_feedback::RenderFeedbackAction::Opened,
        Some("applied") => crate::render_feedback::RenderFeedbackAction::Applied,
        _ => {
            return Err(crate::EngineError::InvalidData(
                "memory.access requires payload.action in exposed/opened/applied".into(),
            ));
        }
    };
    let operation_id = payload
        .get("operation_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            crate::EngineError::InvalidData("memory.access requires operation_id".into())
        })?
        .to_owned();
    let knowledge_ids: Vec<String> = payload
        .get("knowledge_ids")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            crate::EngineError::InvalidData("memory.access requires knowledge_ids array".into())
        })?
        .iter()
        .map(|item| {
            item.as_str().map(str::to_owned).ok_or_else(|| {
                crate::EngineError::InvalidData("knowledge_ids must be strings".into())
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let decision_id = payload
        .get("decision_id")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let rank_state_epoch = match payload.get("rank_state_epoch") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or_else(|| {
            crate::EngineError::InvalidData(
                "rank_state_epoch must be a non-negative integer".into(),
            )
        })?),
    };
    let memory_scope = parse_memory_scope_value(payload.get("memory_scope"))?;
    let request = crate::render_feedback::RenderFeedbackRequest {
        action,
        operation_id: operation_id.clone(),
        decision_id: decision_id.clone(),
        rank_state_epoch,
        memory_scope: memory_scope.clone(),
        knowledge_ids,
        event_id: payload
            .get("event_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        occurred_at: payload
            .get("occurred_at")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
    };
    let outcome = crate::render_feedback::record_render_feedback(store, &request)?;
    let mut result = EventResult::new(EventKind::MemoryAccess);
    result.operation_id = Some(operation_id);
    result.decision_id =
        decision_id.and_then(|value| gswiki_domain::DecisionId::from_value(value).ok());
    result.rank_state_epoch = rank_state_epoch;
    result.memory_scope = memory_scope;
    result.inserted = outcome.inserted;
    result.duplicate = outcome.duplicate;
    result.ignored_unrendered = outcome.ignored_unrendered;
    Ok(result)
}

pub fn handle_context_with_embedder(
    store: &mut Store,
    envelope: &Envelope,
    embedder: Option<&dyn crate::model::Embedder>,
) -> Result<EventResult> {
    let (result, audit) = match handle_context_compute_with_embedder(store, envelope, embedder) {
        Ok(pair) => pair,
        Err(crate::EngineError::InvalidState(message))
            if message == crate::SearchService::NEEDS_INDEX_REBUILD =>
        {
            crate::SearchService::new(store).rebuild_index()?;
            handle_context_compute_with_embedder(store, envelope, embedder)?
        }
        Err(error) => return Err(error),
    };
    if let Some(audit) = audit {
        crate::SearchService::persist_audit(store, audit)?;
    }
    persist_event_render_manifest(store, &result)?;
    Ok(result)
}

/// 在 HTTP `persist_audit` 之后持久化 EventResult 的最终 render manifest。
pub fn persist_event_render_manifest(store: &Store, result: &EventResult) -> Result<()> {
    let Some(operation_id) = result.operation_id.as_deref() else {
        return Ok(());
    };
    crate::memory_inject::persist_render_manifest_rows(
        store,
        operation_id,
        result.decision_id.as_ref().map(|id| id.as_str()),
        result.rank_state_epoch,
        result.memory_scope.as_ref(),
        &crate::memory_inject::render_items_for_ids(&result.render_items, &result.rendered_ids),
    )
}

/// context.request 的只读计算版：检索在 reader 上执行（inject_compute），
/// 审计写透传给调用方在 writer 上 persist（与 R49/R68 的 compute+persist 同构）。
pub fn handle_context_compute(
    store: &mut Store,
    envelope: &Envelope,
) -> Result<(EventResult, Option<crate::search::SearchAudit>)> {
    handle_context_compute_with_embedder(store, envelope, None)
}

pub fn handle_context_compute_with_embedder(
    store: &mut Store,
    envelope: &Envelope,
    embedder: Option<&dyn crate::model::Embedder>,
) -> Result<(EventResult, Option<crate::search::SearchAudit>)> {
    let prompt = envelope
        .payload
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    if prompt.trim().is_empty() {
        return Err(crate::EngineError::InvalidData(
            "context.request requires payload.prompt".into(),
        ));
    }
    let max_chars = envelope
        .payload
        .get("max_chars")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    let memory_limit = envelope
        .payload
        .get("memory_limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    let due_limit = envelope
        .payload
        .get("due_limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    let allowlist = envelope
        .payload
        .get("allowlist")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(|s| s.to_owned()))
                .collect::<Vec<_>>()
        });
    let exclude = envelope
        .payload
        .get("exclude")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(|s| s.to_owned()))
                .collect::<Vec<_>>()
        });
    let memory_scope = parse_memory_scope_value(envelope.payload.get("memory_scope"))?;

    let scene_mode = envelope
        .payload
        .get("scene_recall")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let (injected, audit, scene_diag) = if scene_mode {
        let out = crate::scene_recall::compute_scene_recall(
            store,
            embedder,
            crate::scene_recall::SceneRecallOptions {
                prompt: prompt.clone(),
                max_chars: max_chars.unwrap_or(crate::memory_inject::DEFAULT_MAX_CHARS),
                memory_limit: memory_limit.unwrap_or(crate::memory_inject::DEFAULT_MEMORY_LIMIT),
                due_limit: due_limit.unwrap_or(crate::memory_inject::DEFAULT_DUE_LIMIT),
                allowlist,
                exclude,
                memory_scope,
                session_id: envelope.session_id.clone(),
                include_stale: false,
            },
        )?;
        let diag = serde_json::json!({
            "route": out.route,
            "calibrated": out.calibrated,
            "scene": out.scene.as_str(),
            "top_score": out.top_score,
            "candidate_count": out.candidate_count,
            "mode": out.mode,
            "reason": out.decision_reason,
        });
        (out.result, None, Some(diag))
    } else {
        let (injected, audit) = crate::memory_inject::inject_compute_with_embedder(
            store,
            crate::memory_inject::InjectRequest {
                prompt,
                max_chars,
                memory_limit,
                due_limit,
                allowlist,
                exclude,
                memory_scope,
                session_id: envelope.session_id.clone(),
            },
            embedder,
        )?;
        (injected, audit, None)
    };

    let mut result = EventResult::new(EventKind::ContextRequest);
    if !envelope.event.trim().is_empty() {
        result.event = envelope.event.clone();
    }
    result.operation_id = injected.operation_id.clone();
    result.decision_id = injected.decision_id.clone();
    result.rank_state_epoch = injected.rank_state_epoch;
    result.memory_scope = injected.memory_scope.clone();
    result.rendered_ids = injected.rendered_ids.clone();
    result.render_items =
        crate::memory_inject::render_items_for_ids(&injected.render_items, &injected.rendered_ids);
    result.should_inject = injected.should_inject;
    result.injection = injected.injection;
    result.hits = injected.hits;
    result.due = injected.due;
    if let Some(diag) = scene_diag {
        result.data = Some(serde_json::json!({ "scene_recall": diag }));
    }
    Ok((result, audit))
}

/// 学习信号的类型。
#[derive(Debug, Clone, Copy)]
enum LearnSignal {
    Success,
    Failure,
    Corrected,
}

impl LearnSignal {
    fn outcome(&self) -> crate::agent_brain::LearnOutcome {
        match self {
            Self::Success => crate::agent_brain::LearnOutcome::Success,
            Self::Failure => crate::agent_brain::LearnOutcome::Failure,
            Self::Corrected => crate::agent_brain::LearnOutcome::Corrected,
        }
    }
}

fn handle_signal(
    store: &mut Store,
    envelope: &Envelope,
    signal: LearnSignal,
) -> Result<EventResult> {
    let payload = &envelope.payload;
    let task = payload
        .get("task")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let action = payload
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let outcome = payload
        .get("result")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let correction = payload
        .get("correction")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned());

    if task.trim().is_empty() {
        return Err(crate::EngineError::InvalidData(
            "a learning signal requires payload.task".into(),
        ));
    }

    let agent_id = envelope
        .agent_id
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| envelope.harness.clone());

    let learned = crate::agent_brain::learn(
        store,
        crate::agent_brain::AgentLearnRequest {
            agent_id,
            harness_id: Some(envelope.harness.clone()),
            session_id: envelope.session_id.clone(),
            task,
            outcome: signal.outcome(),
            action,
            result: outcome,
            user_correction: correction,
        },
    )?;

    let mut result = EventResult::new(match signal {
        LearnSignal::Success => EventKind::SignalSuccess,
        LearnSignal::Failure => EventKind::SignalFailure,
        LearnSignal::Corrected => EventKind::SignalCorrected,
    });
    result.memory_kind = learned.memory_kind;
    result.captured_id = learned.captured_id;
    result.queued = learned.queued_for_review;
    Ok(result)
}

fn handle_feedback(store: &mut Store, envelope: &Envelope) -> Result<EventResult> {
    let content = envelope
        .payload
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    if content.trim().is_empty() {
        return Err(crate::EngineError::InvalidData(
            "signal.feedback requires payload.content".into(),
        ));
    }
    let rating = envelope
        .payload
        .get("rating")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let feedback_type = envelope
        .payload
        .get("feedback_type")
        .and_then(|v| v.as_str())
        .unwrap_or("general")
        .to_owned();

    let record = crate::feedback::record(
        store,
        crate::feedback::FeedbackInput {
            harness_id: envelope.harness.clone(),
            feedback_type,
            rating,
            content,
            source_ref: envelope.session_id.clone(),
        },
    )?;

    let mut result = EventResult::new(EventKind::SignalFeedback);
    result.feedback_id = Some(record.feedback_id);
    Ok(result)
}

fn handle_lifecycle(store: &mut Store, envelope: &Envelope) -> Result<EventResult> {
    // 收尾时把暂存区结算掉：被捕获的观察只有晋升成知识对象才会进入检索。
    let harness = envelope.harness.clone();
    let report = crate::memory_staging::flush(store, &harness)?;
    let mut result = EventResult::new(EventKind::LifecycleEnd);
    result.flushed = report.flushed;
    result.promoted = report.knowledge_ids;
    Ok(result)
}

static MSP_GUARD_ENGINE: std::sync::OnceLock<crate::guard::GuardEngine> =
    std::sync::OnceLock::new();

/// 进程级共享 GuardEngine：保证 MSP `guard.check` 的窗口计数跨请求连续累计。
pub fn guard_engine() -> &'static crate::guard::GuardEngine {
    MSP_GUARD_ENGINE.get_or_init(crate::guard::GuardEngine::new)
}

fn put_payload_fields(result: &mut EventResult, value: &serde_json::Value) {
    if let Some(map) = value.as_object() {
        for (k, v) in map {
            result.extra.insert(k.clone(), v.clone());
        }
    }
    result.data = Some(value.clone());
}

fn handle_guard_check(store: &Store, envelope: &Envelope) -> Result<EventResult> {
    let mut req: crate::guard::GuardRequest = serde_json::from_value(envelope.payload.clone())
        .map_err(|error| {
            crate::EngineError::InvalidData(format!(
                "guard.check invalid GuardRequest payload: {error}"
            ))
        })?;
    if req.tool_name.trim().is_empty() {
        return Err(crate::EngineError::InvalidData(
            "guard.check requires payload.tool_name".into(),
        ));
    }
    if req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        req.session_id = envelope.session_id.clone();
    }
    let engine = guard_engine();
    engine.refresh_rules(store.connection())?;
    let decision = engine.evaluate_with_rules(store.connection(), &req, &[]);
    let value = serde_json::to_value(&decision)?;
    let mut result = EventResult::new(EventKind::GuardCheck);
    put_payload_fields(&mut result, &value);
    Ok(result)
}

const SENSITIVE_PARAM_PARTS: [&str; 10] = [
    "token",
    "secret",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "authorization",
    "cookie",
    "credential",
    "private_key",
];

const SAFE_PARAMS_MAX_BYTES: usize = 8 * 1024;
const TRAJECTORY_MAX_BATCH: usize = 500;

/// 服务端脱敏兜底：敏感键名（大小写不敏感子串）一律替换为 `"<redacted>"`，字符串截断到 512 字符。
fn redact_safe_params(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, val) in map {
                let lower = key.to_ascii_lowercase();
                if SENSITIVE_PARAM_PARTS
                    .iter()
                    .any(|part| lower.contains(part))
                {
                    out.insert(key.clone(), serde_json::Value::String("<redacted>".into()));
                } else {
                    out.insert(key.clone(), redact_safe_params(val));
                }
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(redact_safe_params).collect())
        }
        serde_json::Value::String(text) => {
            serde_json::Value::String(text.chars().take(512).collect())
        }
        other => other.clone(),
    }
}

fn json_size(value: &serde_json::Value) -> usize {
    serde_json::to_vec(value)
        .map(|v| v.len())
        .unwrap_or(usize::MAX)
}

/// 将 `safe_params` 序列化尺寸压到 ≤8KB：优先删除体积最大的非敏感/普通字段，极端嵌套则整体替换为摘要占位。
fn enforce_safe_params_size(value: serde_json::Value) -> serde_json::Value {
    if json_size(&value) <= SAFE_PARAMS_MAX_BYTES {
        return value;
    }
    if let serde_json::Value::Object(map) = value {
        let mut current = map;
        loop {
            if json_size(&serde_json::Value::Object(current.clone())) <= SAFE_PARAMS_MAX_BYTES {
                current.insert("_size_capped".to_owned(), serde_json::Value::Bool(true));
                let candidate = serde_json::Value::Object(current.clone());
                if json_size(&candidate) <= SAFE_PARAMS_MAX_BYTES {
                    return candidate;
                }
                current.remove("_size_capped");
                return serde_json::Value::Object(current);
            }
            // Remove the single largest field per round (bounded by field count).
            let largest_key = current
                .iter()
                .max_by_key(|(_, v)| json_size(v))
                .map(|(k, _)| k.clone());
            match largest_key {
                Some(k) => {
                    current.remove(&k);
                }
                None => break,
            }
        }
    }
    serde_json::json!({ "_size_capped": true })
}

fn optional_trimmed_string(value: Option<&serde_json::Value>, max_chars: usize) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(max_chars).collect())
}

struct PreparedTrajectoryRow {
    event_id: String,
    session_id: Option<String>,
    agent_id: Option<String>,
    scope_type: String,
    scope_id: String,
    tool_name: String,
    safe_params_json: String,
    outcome: String,
    error_class: Option<String>,
    external_verified: i64,
    duration_ms: Option<i64>,
}

fn prepare_trajectory_row(
    item: &serde_json::Value,
    envelope: &Envelope,
) -> Result<PreparedTrajectoryRow> {
    let invalid =
        |msg: String| crate::EngineError::InvalidData(format!("trajectory.report: {msg}"));
    if !item.is_object() {
        return Err(invalid("each event must be a JSON object".into()));
    }
    let event_id = optional_trimmed_string(item.get("event_id"), 128)
        .ok_or_else(|| invalid("each event requires non-empty string event_id".into()))?;
    let tool_name = optional_trimmed_string(item.get("tool_name"), 200)
        .ok_or_else(|| invalid(format!("event {event_id} requires non-empty tool_name")))?;
    let outcome = item
        .get("outcome")
        .and_then(serde_json::Value::as_str)
        .filter(|s| matches!(*s, "success" | "failure" | "corrected"))
        .ok_or_else(|| {
            invalid(format!(
                "event {event_id} outcome must be one of success|failure|corrected"
            ))
        })?
        .to_owned();
    let scope_type = match optional_trimmed_string(item.get("scope_type"), 32) {
        Some(value) => {
            if crate::memory_event::MemoryScopeType::from_db_str(&value).is_none() {
                return Err(invalid(format!(
                    "event {event_id} has invalid scope_type {value:?}"
                )));
            }
            value
        }
        None => "global".to_owned(),
    };
    let scope_id = item
        .get("scope_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .chars()
        .take(200)
        .collect::<String>();
    let session_id = optional_trimmed_string(item.get("session_id"), 128).or_else(|| {
        envelope
            .session_id
            .clone()
            .map(|s| s.chars().take(128).collect())
    });
    let agent_id = optional_trimmed_string(item.get("agent_id"), 128).or_else(|| {
        envelope
            .agent_id
            .clone()
            .map(|s| s.chars().take(128).collect())
    });
    let raw_params = item
        .get("safe_params")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let safe_params = enforce_safe_params_size(redact_safe_params(&raw_params));
    let safe_params_json = serde_json::to_string(&safe_params)?;
    let error_class = optional_trimmed_string(item.get("error_class"), 128);
    let external_verified = i64::from(
        item.get("external_verified")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    );
    let duration_ms = item
        .get("duration_ms")
        .and_then(serde_json::Value::as_i64)
        .map(|d| d.max(0));

    Ok(PreparedTrajectoryRow {
        event_id,
        session_id,
        agent_id,
        scope_type,
        scope_id,
        tool_name,
        safe_params_json,
        outcome,
        error_class,
        external_verified,
        duration_ms,
    })
}

fn handle_trajectory_report(store: &Store, envelope: &Envelope) -> Result<EventResult> {
    let invalid =
        |msg: String| crate::EngineError::InvalidData(format!("trajectory.report: {msg}"));
    let raw_events: Vec<serde_json::Value> = match envelope.payload.get("events") {
        Some(serde_json::Value::Array(items)) => items.clone(),
        Some(_) => return Err(invalid("payload.events must be an array".into())),
        None if envelope.payload.is_object() => {
            let map = envelope
                .payload
                .as_object()
                .map(|m| m.is_empty())
                .unwrap_or(true);
            if map {
                return Err(invalid(
                    "payload must contain non-empty events array or a trajectory event object"
                        .into(),
                ));
            }
            vec![envelope.payload.clone()]
        }
        None => {
            return Err(invalid(
                "payload must be { \"events\": [...] } or a single event object".into(),
            ));
        }
    };
    if raw_events.len() > TRAJECTORY_MAX_BATCH {
        return Err(invalid(format!(
            "batch size {} exceeds maximum {TRAJECTORY_MAX_BATCH} events per request",
            raw_events.len()
        )));
    }
    // Validate every row before opening the write transaction: zero dirty rows on invalid input.
    let prepared: Vec<PreparedTrajectoryRow> = raw_events
        .iter()
        .map(|item| prepare_trajectory_row(item, envelope))
        .collect::<Result<Vec<_>>>()?;

    let now = chrono::Utc::now().to_rfc3339();
    let tx = store.connection().unchecked_transaction()?;
    let mut accepted: u64 = 0;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO cognitive_trajectory_events \
             (event_id, session_id, agent_id, scope_type, scope_id, tool_name, safe_params_json, \
              outcome, error_class, external_verified, duration_ms, created_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        )?;
        for row in &prepared {
            let changed = stmt.execute(rusqlite::params![
                row.event_id,
                row.session_id,
                row.agent_id,
                row.scope_type,
                row.scope_id,
                row.tool_name,
                row.safe_params_json,
                row.outcome,
                row.error_class,
                row.external_verified,
                row.duration_ms,
                now,
            ])?;
            accepted += changed as u64;
        }
    }
    tx.commit()?;
    let duplicates = (prepared.len() as u64).saturating_sub(accepted);

    let mut result = EventResult::new(EventKind::TrajectoryReport);
    result.inserted = accepted;
    result.duplicate = duplicates;
    put_payload_fields(
        &mut result,
        &serde_json::json!({ "accepted": accepted, "duplicates": duplicates }),
    );
    Ok(result)
}

fn handle_brain_changes(store: &Store, envelope: &Envelope) -> Result<EventResult> {
    let conn = store.connection();
    let since_generation = envelope
        .payload
        .get("since_generation")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let limit = envelope
        .payload
        .get("limit")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 500);
    let current_generation = crate::retrieval::retrieval_generation(conn)?;
    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let vector_generation: u64 = conn
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key='vector_generation'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(current_generation);

    let mut stmt = conn.prepare(
        "SELECT rule_id, source_kind, origin_trust, tool_pattern, enforcement, \
         param_conditions_json, COALESCE(window_limit_json,''), fallback_hint, priority, enabled, \
         created_at, updated_at FROM guard_rules ORDER BY rule_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, i64>(8)?,
            row.get::<_, i64>(9)?,
            row.get::<_, String>(10)?,
            row.get::<_, String>(11)?,
        ))
    })?;
    let mut hasher = sha2::Sha256::new();
    let mut high_trust_rule_ids: Vec<String> = Vec::new();
    for row in rows {
        let (
            rule_id,
            source_kind,
            origin_trust,
            tool_pattern,
            enforcement,
            conditions,
            window_json,
            hint,
            priority,
            enabled,
            created_at,
            updated_at,
        ) = row?;
        hasher.update(
            format!(
                "{rule_id}\x1f{source_kind}\x1f{origin_trust}\x1f{tool_pattern}\x1f{enforcement}\x1f{conditions}\x1f{window_json}\x1f{hint}\x1f{priority}\x1f{enabled}\x1f{created_at}\x1f{updated_at}\n"
            )
            .as_bytes(),
        );
        if enabled != 0
            && gswiki_domain::OriginTrust::from_db_str(&origin_trust)
                .is_some_and(|trust| trust.can_author_hard_policy())
        {
            high_trust_rule_ids.push(rule_id);
        }
    }
    let rules_hash = hex::encode(hasher.finalize());
    let payload = serde_json::json!({
        "current_generation": current_generation,
        "vector_generation": vector_generation,
        "user_version": user_version,
        "rules_hash": rules_hash,
        "high_trust_rule_ids": high_trust_rule_ids,
        "since_generation": since_generation,
        "limit": limit,
        "changed": current_generation > since_generation,
    });
    let mut result = EventResult::new(EventKind::BrainChanges);
    put_payload_fields(&mut result, &payload);
    Ok(result)
}

fn handle_context_pull_with_embedder(
    store: &mut Store,
    envelope: &Envelope,
    embedder: Option<&dyn crate::model::Embedder>,
) -> Result<EventResult> {
    let mut result = handle_context_with_embedder(store, envelope, embedder)?;
    result.event = EventKind::ContextPull.as_str().to_owned();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        (dir, s)
    }

    #[test]
    fn envelope_rejects_an_unknown_event() {
        let envelope = Envelope {
            protocol: PROTOCOL_VERSION.into(),
            harness: "dsh".into(),
            session_id: None,
            agent_id: None,
            event: "signal.explode".into(),
            payload: serde_json::Value::Null,
        };
        let error = envelope.validate().unwrap_err();
        assert_eq!(error.code, "EMSP_INVALID");
        assert!(error.message.contains("signal.success"));
    }

    #[test]
    fn envelope_rejects_a_future_protocol() {
        let envelope = Envelope {
            protocol: "msp/99".into(),
            harness: "dsh".into(),
            session_id: None,
            agent_id: None,
            event: "context.request".into(),
            payload: serde_json::Value::Null,
        };
        let error = envelope.validate().unwrap_err();
        assert_eq!(error.code, "EMSP_PROTOCOL");
    }

    #[test]
    fn envelope_requires_a_harness() {
        let envelope = Envelope {
            protocol: PROTOCOL_VERSION.into(),
            harness: "  ".into(),
            session_id: None,
            agent_id: None,
            event: "context.request".into(),
            payload: serde_json::Value::Null,
        };
        assert_eq!(envelope.validate().unwrap_err().code, "EMSP_INVALID");
    }

    #[test]
    fn context_request_requires_a_prompt() {
        let (_d, mut store) = store();
        let envelope = Envelope::new("dsh", EventKind::ContextRequest);
        assert!(handle(&mut store, &envelope).is_err());
    }

    #[test]
    fn context_request_returns_an_injection() {
        let (_d, mut store) = store();
        let envelope = Envelope::new("dsh", EventKind::ContextRequest)
            .with_payload(serde_json::json!({ "prompt": "处理订单异常" }));
        let result = handle(&mut store, &envelope).unwrap();
        assert_eq!(result.event, "context.request");
        // An empty corpus must not pretend to have injected anything.
        assert!(!result.should_inject || !result.injection.is_empty());
    }

    #[test]
    fn a_failure_signal_is_staged_and_then_promoted() {
        // The full learning loop: signal → staging → canonical object.
        let (_d, mut store) = store();
        let envelope = Envelope::new("dsh", EventKind::SignalFailure)
            .with_agent("muse")
            .with_session("s1")
            .with_payload(serde_json::json!({
                "task": "处理退款",
                "action": "直接退款",
                "result": "用户不满",
                "correction": "应该先确认原因"
            }));
        let result = handle(&mut store, &envelope).unwrap();
        assert!(result.queued);
        assert_eq!(result.memory_kind.as_deref(), Some("episodic"));
        let captured_id = result.captured_id.expect("a staged id");

        let staged: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM memory_staging WHERE id = ?1",
                rusqlite::params![captured_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(staged, 1);

        // lifecycle.end settles the staging area into Canonical.
        let end = Envelope::new("dsh", EventKind::LifecycleEnd).with_agent("muse");
        let settled = handle(&mut store, &end).unwrap();
        assert_eq!(settled.flushed, 1);
        assert_eq!(settled.promoted.len(), 1);
    }

    #[test]
    fn a_signal_without_a_task_is_rejected() {
        let (_d, mut store) = store();
        let envelope = Envelope::new("dsh", EventKind::SignalSuccess)
            .with_payload(serde_json::json!({ "action": "x" }));
        assert!(handle(&mut store, &envelope).is_err());
    }

    #[test]
    fn feedback_is_persisted_with_its_harness() {
        let (_d, mut store) = store();
        let envelope = Envelope::new("cursor", EventKind::SignalFeedback)
            .with_payload(serde_json::json!({ "content": "注入串了缓存", "rating": -2 }));
        let result = handle(&mut store, &envelope).unwrap();
        let feedback_id = result.feedback_id.expect("a feedback id");
        let (harness, content): (String, String) = store
            .connection()
            .query_row(
                "SELECT harness_id, content FROM canonical_feedback WHERE feedback_id = ?1",
                rusqlite::params![feedback_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(harness, "cursor");
        assert_eq!(content, "注入串了缓存");
    }

    #[test]
    fn a_context_request_honours_its_allowlist() {
        // The DSH bridge injects only migrated palace memories; the allowlist is what
        // keeps the imported document corpus out of a turn. If this breaks, every turn
        // silently gets graph noise instead of memory.
        let (_d, mut store) = store();
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };

        let allowed = "kno_msp_allow_in".to_string();
        let blocked = "kno_msp_allow_out".to_string();
        for (id, text) in [
            (&allowed, "[test > msp] 订单异常处理 退款流程"),
            (&blocked, "[test > msp] 订单异常处理 完全无关的文档段落"),
        ] {
            CanonicalEngine::new(&mut store)
                .publish(
                    KnowledgeId::from_value(id.clone()).unwrap(),
                    CanonicalPayload::Assertion(AssertionPayload {
                        form: AssertionForm::Claim,
                        claim_text: Some(text.into()),
                        relation: None,
                        valid: ValidInterval::unknown(),
                    }),
                    None,
                    CommandControl::new("test", "publish", id),
                )
                .unwrap();
        }

        let envelope =
            Envelope::new("dsh", EventKind::ContextRequest).with_payload(serde_json::json!({
                "prompt": "订单异常处理",
                "allowlist": [allowed.clone()],
            }));
        let result = handle(&mut store, &envelope).unwrap();

        let returned: Vec<String> = result
            .hits
            .iter()
            .map(|hit| hit.knowledge_id.clone())
            .collect();
        assert!(
            returned.iter().any(|id| id == &allowed),
            "the allowlisted object must be returned: {returned:?}"
        );
        assert!(
            !returned.iter().any(|id| id == &blocked),
            "an object outside the allowlist must not leak into the injection: {returned:?}"
        );
    }

    #[test]
    fn scene_recall_allowlist_is_not_truncated_by_global_top_twelve() {
        // Regression: legacy memory_inject fetched global top 12 then filtered allowlist,
        // so 30 generic matching cards could crowd out the sole allowlisted rule.
        let (_d, mut store) = store();
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };

        for i in 0..30 {
            let id = format!("kno_scene_noise_{i}");
            CanonicalEngine::new(&mut store)
                .publish(
                    KnowledgeId::from_value(id.clone()).unwrap(),
                    CanonicalPayload::Assertion(AssertionPayload {
                        form: AssertionForm::Claim,
                        claim_text: Some(format!("修改 文件 规则 配置 注意 第 {i} 条通用模板说明")),
                        relation: None,
                        valid: ValidInterval::unknown(),
                    }),
                    None,
                    CommandControl::new("test", "publish", &id),
                )
                .unwrap();
        }
        let target = "kno_scene_target_rule".to_string();
        CanonicalEngine::new(&mut store)
            .publish(
                KnowledgeId::from_value(target.clone()).unwrap(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some(
                        "【规则】修改 skill 或配置脚本文件前必须先 read 再 edit/write，禁止凭记忆覆盖"
                            .into(),
                    ),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", &target),
            )
            .unwrap();

        let envelope =
            Envelope::new("dsh", EventKind::ContextRequest).with_payload(serde_json::json!({
                "prompt": "修改 skill 脚本文件前要注意 read edit 规则",
                "allowlist": [target.clone()],
                "due_limit": 0,
                "scene_recall": true,
            }));
        let result = handle(&mut store, &envelope).unwrap();
        let returned: Vec<String> = result.hits.iter().map(|h| h.knowledge_id.clone()).collect();
        assert!(
            returned.contains(&target),
            "allowlisted scene rule must survive candidate loading (not truncated globally): {returned:?} route={:?}",
            result.data
        );
        assert!(result.should_inject && !result.injection.is_empty());
        assert!(result.data.is_some(), "scene diagnostics present");
    }

    #[test]
    fn scene_recall_abstains_on_cross_scene_ui_rule_for_order_execution() {
        let (_d, mut store) = store();
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };
        let ui_id = "kno_scene_ui_condition_tree".to_string();
        CanonicalEngine::new(&mut store)
            .publish(
                KnowledgeId::from_value(ui_id.clone()).unwrap(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some(
                        "【用户纠正】场景：按需求单截图构造风控规则条件树。误区：第一层挂 OR 容器节点，应先展开条件容器"
                            .into(),
                    ),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", &ui_id),
            )
            .unwrap();

        let envelope =
            Envelope::new("dsh", EventKind::ContextRequest).with_payload(serde_json::json!({
                "prompt": "准备给港股账户下风控订单，提交前核对哪些风险和规则",
                "allowlist": [ui_id],
                "due_limit": 0,
                "scene_recall": true,
            }));
        let result = handle(&mut store, &envelope).unwrap();
        assert!(
            !result.should_inject && result.injection.is_empty() && result.rendered_ids.is_empty(),
            "cross-scene condition-tree UI rule must not auto-inject into order execution: {result:?}"
        );
    }

    #[test]
    fn context_request_scene_recall_false_keeps_legacy_engine() {
        let (_d, mut store) = store();
        // Omitted scene_recall also keeps legacy behavior (MSP backward compatibility).
        let omitted = Envelope::new("dsh", EventKind::ContextRequest)
            .with_payload(serde_json::json!({ "prompt": "处理订单异常" }));
        let omitted_result = handle(&mut store, &omitted).unwrap();
        assert!(
            omitted_result.data.is_none(),
            "omitted scene_recall keeps legacy default"
        );

        let envelope =
            Envelope::new("dsh", EventKind::ContextRequest).with_payload(serde_json::json!({
                "prompt": "处理订单异常",
                "scene_recall": false,
            }));
        let result = handle(&mut store, &envelope).unwrap();
        assert_eq!(result.event, "context.request");
        assert!(
            result.data.is_none(),
            "legacy path emits no scene_recall diagnostic"
        );
        assert!(!result.should_inject || !result.injection.is_empty());
    }

    #[test]
    fn read_events_do_not_require_write_and_protocol_stays_v1() {
        assert_eq!(PROTOCOL_VERSION, "msp/1");
        assert_eq!(ALL_EVENTS.len(), 11);
        for read_event in [
            EventKind::ContextRequest,
            EventKind::GuardCheck,
            EventKind::BrainChanges,
            EventKind::ContextPull,
        ] {
            assert!(!read_event.requires_write(), "{read_event:?} must be read");
            assert_eq!(EventKind::parse(read_event.as_str()), Some(read_event));
            assert_eq!(read_event.as_str(), {
                match read_event {
                    EventKind::ContextRequest => "context.request",
                    EventKind::GuardCheck => "guard.check",
                    EventKind::BrainChanges => "brain.changes",
                    EventKind::ContextPull => "context.pull",
                    _ => unreachable!(),
                }
            });
        }
        assert_eq!(EventKind::TrajectoryReport.as_str(), "trajectory.report");
        assert_eq!(
            EventKind::parse("trajectory.report"),
            Some(EventKind::TrajectoryReport)
        );
        for event in ALL_EVENTS.iter().filter(|e| {
            !matches!(
                e,
                EventKind::ContextRequest
                    | EventKind::GuardCheck
                    | EventKind::BrainChanges
                    | EventKind::ContextPull
            )
        }) {
            assert!(event.requires_write(), "{event:?} must require write");
        }
        assert!(EventKind::TrajectoryReport.requires_write());
        assert!(Envelope::new("dsh", EventKind::GuardCheck)
            .validate()
            .is_ok());
        assert!(Envelope::new("dsh", EventKind::BrainChanges)
            .validate()
            .is_ok());
        assert!(Envelope::new("dsh", EventKind::ContextPull)
            .validate()
            .is_ok());
        assert!(Envelope::new("dsh", EventKind::TrajectoryReport)
            .validate()
            .is_ok());
    }

    #[test]
    fn msp_guard_check_runs_on_readonly_store_and_accumulates_window_across_calls() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::open(dir.path()).unwrap();
            let now = chrono::Utc::now().to_rfc3339();
            store
                .connection()
                .execute(
                    "INSERT INTO guard_rules (rule_id, source_kind, origin_trust, tool_pattern, enforcement, param_conditions_json, window_limit_json, fallback_hint, created_at, updated_at) VALUES ('msp_ro_deny','static_config','human_asserted','bash','deny',?1,NULL,'Avoid root wipe',?2,?2)",
                    rusqlite::params![
                        serde_json::json!([{"field":"command","op":"has_arg_seq","values":["rm -rf /"]}]).to_string(),
                        now
                    ],
                )
                .unwrap();
            store
                .connection()
                .execute(
                    "INSERT INTO guard_rules (rule_id, source_kind, origin_trust, tool_pattern, enforcement, param_conditions_json, window_limit_json, fallback_hint, created_at, updated_at) VALUES ('msp_win_cap','static_config','human_asserted','msp_probe_tool','deny','[]',?1,'Window cap hit',?2,?2)",
                    rusqlite::params![
                        serde_json::json!({"window_secs":600,"scope":"session","max_count":2}).to_string(),
                        now
                    ],
                )
                .unwrap();
        }
        let mut ro = Store::open_read_only(dir.path()).unwrap();
        let mk_env = |tool: &str, args: serde_json::Value, sid: &str| {
            Envelope::new("dsh", EventKind::GuardCheck)
                .with_session(sid)
                .with_payload(serde_json::json!({"tool_name": tool, "args": args}))
        };
        let deny = handle(
            &mut ro,
            &mk_env(
                "bash",
                serde_json::json!({"command": "rm -rf /"}),
                "s_msp_ro_1",
            ),
        )
        .unwrap();
        assert_eq!(deny.event, "guard.check");
        assert_eq!(deny.extra["action"], "deny");
        assert_eq!(deny.data.as_ref().unwrap()["action"], "deny");
        assert!(deny.extra["matched_rule_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id == "msp_ro_deny"));
        let ser = serde_json::to_value(&deny).unwrap();
        assert_eq!(ser["action"], "deny");
        assert!(!ser["reason"].as_str().unwrap().is_empty());

        let allow = handle(
            &mut ro,
            &mk_env(
                "bash",
                serde_json::json!({"command": "ls -la"}),
                "s_msp_ro_2",
            ),
        )
        .unwrap();
        assert_eq!(allow.extra["action"], "allow");

        // Window limit accumulates across MSP calls through the shared OnceLock engine.
        let sid = format!("s_msp_win_{}", uuid::Uuid::new_v4());
        let mut last_action = String::new();
        for _ in 0..3 {
            let d = handle(
                &mut ro,
                &mk_env("msp_probe_tool", serde_json::json!({}), &sid),
            )
            .unwrap();
            last_action = d.extra["action"].as_str().unwrap().to_owned();
        }
        assert_eq!(
            last_action, "deny",
            "3rd call in same MSP session must exceed max_count=2"
        );
    }

    #[test]
    fn msp_trajectory_report_redacts_validates_and_dedups() {
        let (_d, mut store) = store();
        let env =
            Envelope::new("dsh", EventKind::TrajectoryReport).with_payload(serde_json::json!({
                "events": [
                    {
                        "event_id": "traj_ev_1",
                        "session_id": "s_traj",
                        "agent_id": "agent_x",
                        "tool_name": "bash",
                        "safe_params": {
                            "api_key": "super-secret",
                            "Authorization": "Bearer abc",
                            "APIKey": "k2",
                            "Cookie": "c=1",
                            "Passwd": "p",
                            "private_key": "pk",
                            "accessToken": "tk",
                            "nested": {"password": "123", "keep": "yes"},
                            "arr": [{"secret": "s3"}, "plain"]
                        },
                        "outcome": "success",
                        "external_verified": true,
                        "duration_ms": 42
                    },
                    {
                        "event_id": "traj_ev_2",
                        "tool_name": "read",
                        "outcome": "failure",
                        "safe_params": {"long": "x".repeat(1000), "blob": "y".repeat(20000)}
                    }
                ]
            }));
        let first = handle(&mut store, &env).unwrap();
        assert_eq!(first.event, "trajectory.report");
        assert_eq!(first.extra["accepted"], 2);
        assert_eq!(first.extra["duplicates"], 0);
        assert_eq!(first.inserted, 2);

        let second = handle(&mut store, &env).unwrap();
        assert_eq!(second.extra["accepted"], 0);
        assert_eq!(
            second.extra["duplicates"], 2,
            "replayed event_ids are idempotent duplicates"
        );

        let (params1, outcome1, ext1, scope_type): (String, String, i64, String) = store
            .connection()
            .query_row(
                "SELECT safe_params_json, outcome, external_verified, scope_type FROM cognitive_trajectory_events WHERE event_id='traj_ev_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(outcome1, "success");
        assert_eq!(ext1, 1);
        assert_eq!(scope_type, "global");
        for leaked in [
            "super-secret",
            "Bearer abc",
            "k2",
            "c=1",
            "\"123\"",
            "pk",
            "tk",
            "s3",
        ] {
            assert!(
                !params1.contains(leaked),
                "secret leaked into safe_params_json: {params1}"
            );
        }
        let parsed: serde_json::Value = serde_json::from_str(&params1).unwrap();
        assert_eq!(parsed["api_key"], "<redacted>");
        assert_eq!(parsed["Authorization"], "<redacted>");
        assert_eq!(parsed["APIKey"], "<redacted>");
        assert_eq!(parsed["Cookie"], "<redacted>");
        assert_eq!(parsed["Passwd"], "<redacted>");
        assert_eq!(parsed["private_key"], "<redacted>");
        assert_eq!(parsed["accessToken"], "<redacted>");
        assert_eq!(parsed["nested"]["password"], "<redacted>");
        assert_eq!(parsed["nested"]["keep"], "yes");
        assert_eq!(parsed["arr"][0]["secret"], "<redacted>");
        assert_eq!(parsed["arr"][1], "plain");

        let params2: String = store
            .connection()
            .query_row(
                "SELECT safe_params_json FROM cognitive_trajectory_events WHERE event_id='traj_ev_2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            params2.len() <= 8192,
            "safe_params_json must be <= 8KB, got {}",
            params2.len()
        );
        let parsed2: serde_json::Value = serde_json::from_str(&params2).unwrap();
        assert_eq!(parsed2["long"].as_str().unwrap().chars().count(), 512);

        // Invalid outcome rejects the whole batch atomically without dirty rows.
        let bad =
            Envelope::new("dsh", EventKind::TrajectoryReport).with_payload(serde_json::json!({
                "events": [
                    {"event_id":"traj_good_would_pass","tool_name":"bash","outcome":"success"},
                    {"event_id":"traj_bad_outcome","tool_name":"bash","outcome":"unknown_outcome"}
                ]
            }));
        assert!(handle(&mut store, &bad).is_err());
        let count_after_bad: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM cognitive_trajectory_events",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count_after_bad, 2, "invalid batch must not insert any row");

        // Invalid scope_type rejected.
        let bad_scope = Envelope::new("dsh", EventKind::TrajectoryReport).with_payload(serde_json::json!({
            "event_id": "traj_bad_scope", "tool_name": "bash", "outcome": "corrected", "scope_type": "bogus_scope"
        }));
        assert!(handle(&mut store, &bad_scope).is_err());

        // Single event object payload accepted directly (corrected outcome allowed).
        let single = Envelope::new("dsh", EventKind::TrajectoryReport).with_payload(serde_json::json!({
            "event_id": "traj_single", "tool_name": "bash", "outcome": "corrected", "scope_type": "session", "scope_id": "s_traj"
        }));
        let single_res = handle(&mut store, &single).unwrap();
        assert_eq!(single_res.extra["accepted"], 1);
        let st: String = store
            .connection()
            .query_row(
                "SELECT scope_type FROM cognitive_trajectory_events WHERE event_id='traj_single'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(st, "session");

        // Batch >500 rejected with clear error.
        let oversized: Vec<serde_json::Value> = (0..501)
            .map(|i| serde_json::json!({"event_id": format!("ev_{i}"), "tool_name": "t", "outcome": "success"}))
            .collect();
        let over = Envelope::new("dsh", EventKind::TrajectoryReport)
            .with_payload(serde_json::json!({"events": oversized}));
        let err = handle(&mut store, &over).unwrap_err();
        assert!(
            err.to_string().contains("500"),
            "error should mention 500 limit: {err}"
        );
    }

    #[test]
    fn msp_brain_changes_reports_generations_and_rules_hash_reacts_to_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let env = Envelope::new("dsh", EventKind::BrainChanges)
            .with_payload(serde_json::json!({"since_generation": 0, "limit": 100}));
        let first = handle(&mut store, &env).unwrap();
        assert_eq!(first.event, "brain.changes");
        assert!(first.extra["current_generation"].as_u64().is_some());
        assert!(first.extra["user_version"].as_i64().unwrap_or(0) >= 37);
        let hash0 = first.extra["rules_hash"].as_str().unwrap().to_owned();
        assert_eq!(hash0.len(), 64);
        assert!(first.extra["high_trust_rule_ids"]
            .as_array()
            .unwrap()
            .is_empty());

        let now = chrono::Utc::now().to_rfc3339();
        store.connection().execute(
            "INSERT INTO guard_rules (rule_id, source_kind, origin_trust, tool_pattern, enforcement, created_at, updated_at) VALUES ('bc_untrusted','static_config','external_untrusted','bash','deny',?1,?1)",
            rusqlite::params![now],
        ).unwrap();
        let second = handle(&mut store, &env).unwrap();
        let hash1 = second.extra["rules_hash"].as_str().unwrap().to_owned();
        assert_ne!(
            hash0, hash1,
            "rules_hash must change after inserting a rule"
        );
        assert!(second.extra["high_trust_rule_ids"]
            .as_array()
            .unwrap()
            .is_empty());

        store.connection().execute(
            "INSERT INTO guard_rules (rule_id, source_kind, origin_trust, tool_pattern, enforcement, created_at, updated_at) VALUES ('bc_trusted','static_config','human_asserted','bash','deny',?1,?1)",
            rusqlite::params![now],
        ).unwrap();
        let third = handle(&mut store, &env).unwrap();
        assert!(third.extra["high_trust_rule_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "bc_trusted"));

        // Mutating enforcement without touching updated_at must still change rules_hash.
        store
            .connection()
            .execute(
                "UPDATE guard_rules SET enforcement='warn' WHERE rule_id='bc_trusted'",
                [],
            )
            .unwrap();
        let fourth = handle(&mut store, &env).unwrap();
        assert_ne!(
            third.extra["rules_hash"].as_str().unwrap(),
            fourth.extra["rules_hash"].as_str().unwrap()
        );

        // Works on a read-only Store too.
        let mut ro = Store::open_read_only(dir.path()).unwrap();
        let ro_res = handle(&mut ro, &env).unwrap();
        assert_eq!(ro_res.extra["rules_hash"], fourth.extra["rules_hash"]);
    }

    #[test]
    fn msp_context_pull_delegates_to_context_pipeline() {
        let (_d, mut store) = store();
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };
        let kid = "kno_msp_context_pull";
        CanonicalEngine::new(&mut store)
            .publish(
                KnowledgeId::from_value(kid).unwrap(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some("[test > msp] 护栏回滚步骤 先备份再恢复".into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", kid),
            )
            .unwrap();
        let env = Envelope::new("dsh", EventKind::ContextPull).with_payload(serde_json::json!({
            "prompt": "护栏回滚步骤",
            "allowlist": [kid],
            "memory_limit": 3
        }));
        let result = handle(&mut store, &env).unwrap();
        assert_eq!(result.event, "context.pull");
        assert!(result.hits.iter().any(|hit| hit.knowledge_id == kid));
        assert!(result.operation_id.is_some());

        let bad = Envelope::new("dsh", EventKind::ContextPull).with_payload(serde_json::json!({}));
        assert!(handle(&mut store, &bad).is_err());
    }
}
