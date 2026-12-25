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
use serde::{Deserialize, Serialize};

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
            _ => None,
        }
    }

    /// 该事件是否需要写权限。
    ///
    /// 取上下文是读；其余（含 memory.access 反馈写入）都是写。连接器据此决定是否必须出示 owner 凭据。
    pub fn requires_write(&self) -> bool {
        !matches!(self, Self::ContextRequest)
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
pub const ALL_EVENTS: [EventKind; 7] = [
    EventKind::ContextRequest,
    EventKind::SignalSuccess,
    EventKind::SignalFailure,
    EventKind::SignalCorrected,
    EventKind::SignalFeedback,
    EventKind::LifecycleEnd,
    EventKind::MemoryAccess,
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

    let mut result = EventResult::new(EventKind::ContextRequest);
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
    fn only_context_request_is_a_read() {
        assert!(!EventKind::ContextRequest.requires_write());
        for event in ALL_EVENTS
            .iter()
            .filter(|e| **e != EventKind::ContextRequest)
        {
            assert!(event.requires_write(), "{event:?} must require write");
        }
    }
}
