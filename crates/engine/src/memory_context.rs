//! [修改内容→影响范围→验证方式]
//! 多 Agent 记忆协调引擎：Agent 感知注入 + 信任透明 + 会话连续性。
//! 影响范围：POST /api/v1/memory/context、DSH 适配器、多 Agent 场景。
//! 验证方式：单元测试 + 集成测试覆盖多 Agent 协作全流程。
//!
//! 第一性原理：多 Agent 系统中，记忆的价值 = f(相关性, 信任度, 时效性, Agent 适配度)。
//! 不是所有 Agent 需要所有记忆——研究 Agent 需要案例，执行 Agent 需要流程。
//!
//! 四维细粒度控制：
//! 1. Agent 维度：agent_id 过滤记忆可见性
//! 2. 信任维度：evidence 证据等级（verified/corroborated/single_source）
//! 3. 时间维度：session_id 锚定情景记忆
//! 4. 任务维度：task_type 分类（question/task/reference）

use crate::{
    memory_event::{MemoryScope, MemoryScopeType},
    memory_inject, memory_kind, Result, Store,
};
use gswiki_domain::DecisionId;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

// ── 配置常量 ──────────────────────────────────────────────────────────

pub const DEFAULT_BUDGET: usize = 1200;
pub const DEFAULT_MEMORY_LIMIT: usize = 5;
pub const MIN_PROMPT_CHARS: usize = memory_inject::MIN_PROMPT_CHARS;
pub const MAX_PROMPT_CHARS: usize = memory_inject::MAX_PROMPT_CHARS;
pub const SUMMARY_CLIP_CHARS: usize = 160;

// ── 数据结构 ──────────────────────────────────────────────────────────

/// 任务类型（影响注入策略）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskType {
    /// 问题：需要精确答案
    Question,
    /// 任务：需要操作流程
    Task,
    /// 参考：需要全面知识
    Reference,
    /// 默认
    Unknown,
}

/// 信任等级（来自 evidence 覆盖度）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    /// 已验证：多源交叉验证
    Verified,
    /// 已佐证：单源但有证据
    Corroborated,
    /// 单一来源：仅一个来源
    SingleSource,
    /// 未验证：无证据支撑
    Unverified,
}

/// 记忆上下文请求（多 Agent 协作）
#[derive(Debug, Clone, Deserialize)]
pub struct MemoryContextRequest {
    /// 用户提示/任务描述
    pub prompt: String,
    /// Agent 标识（main/research/risk/...）
    pub agent_id: Option<String>,
    /// 会话 ID（情景记忆锚点）
    pub session_id: Option<String>,
    /// 任务类型
    pub task_type: Option<TaskType>,
    /// 预算（字符数）
    pub budget: Option<usize>,
    /// 记忆上限
    pub memory_limit: Option<usize>,
    /// 白名单（只注入这些 ID）
    pub allowlist: Option<Vec<String>>,
    #[serde(default)]
    pub memory_scope: Option<MemoryScope>,
}

/// 记忆上下文项（带信任标注）
#[derive(Debug, Clone, Serialize)]
pub struct ContextItem {
    pub knowledge_id: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_relevance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direct_relevance: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub match_routes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usability: Option<f64>,
    pub memory_kind: Option<String>,
    pub trust: TrustLevel,
    pub evidence_count: u32,
    /// 来源标注（哪个 Agent 视角）
    pub agent_hint: Option<String>,
}

/// 记忆上下文响应（多 Agent 协调）
#[derive(Debug, Clone, Serialize)]
pub struct MemoryContextResponse {
    /// 是否存在通过主注入门控的 direct hit。
    pub should_inject: bool,
    /// 注入文本
    pub injection: String,
    /// 命中记忆（带信任标注）
    pub items: Vec<ContextItem>,
    /// 到期复习
    pub due: Vec<DueReview>,
    /// Agent 专属提示（基于 agent_id 和 task_type）
    pub agent_notes: String,
    /// 信任摘要
    pub trust_summary: TrustSummary,
    /// 会话上下文（情景记忆）
    pub session_context: Vec<SessionEvent>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<DecisionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_state_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_scope: Option<MemoryScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default)]
    pub rendered_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DueReview {
    pub knowledge_id: String,
    pub title: String,
    pub due_at: String,
    pub importance: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrustSummary {
    pub verified: u32,
    pub corroborated: u32,
    pub single_source: u32,
    pub unverified: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionEvent {
    pub knowledge_id: String,
    pub content: String,
    pub occurred_at: String,
    pub memory_kind: String,
}

// ── 主入口 ────────────────────────────────────────────────────────────

pub fn build_context(
    store: &mut Store,
    request: MemoryContextRequest,
) -> Result<MemoryContextResponse> {
    build_context_with_embedder(store, request, None)
}

/// 一体路径：先 compute，再 persist audit，最后按 Context 自己的最终 formatter
/// 写 render manifest（绝不照抄 primary Inject 的 rendered_ids）。
pub fn build_context_with_embedder(
    store: &mut Store,
    request: MemoryContextRequest,
    embedder: Option<&dyn crate::model::Embedder>,
) -> Result<MemoryContextResponse> {
    let start = std::time::Instant::now();
    let budget = request.budget.unwrap_or(DEFAULT_BUDGET);
    let task_type = request.task_type.unwrap_or(TaskType::Unknown);
    let agent_id = request.agent_id.unwrap_or_else(|| "main".into());
    if let Some(scope) = request.memory_scope.as_ref() {
        let normalized = MemoryScope::new(scope.scope_type, &scope.scope_id)?;
        if normalized.scope_type == MemoryScopeType::Session
            && request.session_id.as_deref() != Some(normalized.scope_id.as_str())
        {
            return Err(crate::EngineError::InvalidData(
                "session memory scope must match request.session_id".into(),
            ));
        }
    }

    let _ = crate::outbox::OutboxWorker::new(&*store).process_pending();
    let inject_request = memory_inject::InjectRequest {
        prompt: request.prompt,
        max_chars: Some(budget),
        memory_limit: Some(request.memory_limit.unwrap_or(DEFAULT_MEMORY_LIMIT)),
        due_limit: Some(3),
        allowlist: request.allowlist,
        exclude: None,
        memory_scope: request.memory_scope,
        session_id: request.session_id.clone(),
    };
    let (primary, audit) = match memory_inject::inject_compute_with_embedder(
        store,
        inject_request.clone(),
        embedder,
    ) {
        Ok(pair) => pair,
        Err(crate::EngineError::InvalidState(message))
            if message == crate::SearchService::NEEDS_INDEX_REBUILD =>
        {
            crate::SearchService::new(store).rebuild_index()?;
            memory_inject::inject_compute_with_embedder(store, inject_request, embedder)?
        }
        Err(error) => return Err(error),
    };
    if let Some(audit) = audit {
        crate::SearchService::persist_audit(store, audit)?;
    }

    let persist_manifest = |store: &Store, response: &MemoryContextResponse| -> Result<()> {
        if let Some(operation_id) = response.operation_id.as_deref() {
            memory_inject::persist_render_manifest_rows(
                store,
                operation_id,
                response.decision_id.as_ref().map(|id| id.as_str()),
                response.rank_state_epoch,
                response.memory_scope.as_ref(),
                &memory_inject::render_items_for_ids(&primary.render_items, &response.rendered_ids),
            )?;
        }
        Ok(())
    };

    // 图邻居可由主入口附带展示，但不能升级为 context 的当前事实。
    let direct_hits: Vec<_> = primary.hits.iter().filter(|hit| !hit.from_graph).collect();
    if direct_hits.is_empty() {
        let response = MemoryContextResponse {
            elapsed_ms: start.elapsed().as_millis() as u64,
            ..empty_response(&primary)
        };
        persist_manifest(store, &response)?;
        return Ok(response);
    }

    let direct_ids: Vec<String> = direct_hits
        .iter()
        .map(|hit| hit.knowledge_id.clone())
        .collect();
    let integrity = crate::integrity::integrity_for_many(store, &direct_ids)?;
    let mut items = Vec::with_capacity(direct_hits.len());
    for hit in direct_hits {
        // 状态只统计当前 head 的 supports；正常缺行才是未知，数据库错误向上传播。
        let state = integrity.get(&hit.knowledge_id);
        let trust = assess_trust(state.map(|state| state.grounding.as_str()));
        let evidence_count = state.map_or(0, |state| state.evidence_count);
        items.push(ContextItem {
            knowledge_id: hit.knowledge_id.clone(),
            kind: hit.kind.clone(),
            title: hit.title.clone(),
            summary: hit.summary.clone(),
            score: hit.direct_relevance.unwrap_or(0.0),
            total_relevance: Some(hit.score),
            direct_relevance: hit.direct_relevance,
            match_routes: hit.match_routes.clone(),
            usability: hit.usability,
            memory_kind: hit.memory_kind.clone(),
            trust,
            evidence_count,
            agent_hint: generate_agent_hint(&agent_id, &hit.title),
        });
    }

    let hit_ids: HashSet<String> = direct_ids.into_iter().collect();
    let due_items = match primary.memory_scope.as_ref() {
        Some(scope) => memory_inject::due_for_hits_scoped(store, &hit_ids, 3, scope)?,
        None => memory_inject::due_for_hits(store, &hit_ids, 3)?,
    };
    let due: Vec<DueReview> = due_items
        .into_iter()
        .map(|item| DueReview {
            knowledge_id: item.knowledge_id,
            title: item.title,
            due_at: item.due_at,
            importance: item.importance,
        })
        .collect();

    // 只保留 direct hit 自己的近期事件，无关 session 历史不能搭车。
    let session_context = if let Some(ref session_id) = request.session_id {
        memory_kind::recent_episodic_for_hits(store, session_id, &hit_ids, 5, 7)?
            .into_iter()
            .map(|e| SessionEvent {
                knowledge_id: e.knowledge_id,
                content: e.content.chars().take(100).collect(),
                occurred_at: e.occurred_at,
                memory_kind: e.kind.as_str().to_string(),
            })
            .collect()
    } else {
        vec![]
    };

    let trust_summary = TrustSummary {
        verified: items
            .iter()
            .filter(|i| i.trust == TrustLevel::Verified)
            .count() as u32,
        corroborated: items
            .iter()
            .filter(|i| i.trust == TrustLevel::Corroborated)
            .count() as u32,
        single_source: items
            .iter()
            .filter(|i| i.trust == TrustLevel::SingleSource)
            .count() as u32,
        unverified: items
            .iter()
            .filter(|i| i.trust == TrustLevel::Unverified)
            .count() as u32,
    };

    let agent_notes = generate_agent_notes(&agent_id, task_type, &trust_summary);
    let Some((injection, rendered_ids)) =
        format_context(&items, &due, &session_context, &agent_notes, budget)
    else {
        let response = MemoryContextResponse {
            elapsed_ms: start.elapsed().as_millis() as u64,
            ..empty_response(&primary)
        };
        persist_manifest(store, &response)?;
        return Ok(response);
    };
    let should_inject = !items.is_empty() && !injection.is_empty();

    let response = MemoryContextResponse {
        should_inject,
        injection,
        items,
        due,
        agent_notes,
        trust_summary,
        session_context,
        elapsed_ms: start.elapsed().as_millis() as u64,
        decision_id: primary.decision_id.clone(),
        rank_state_epoch: primary.rank_state_epoch,
        memory_scope: primary.memory_scope.clone(),
        operation_id: primary.operation_id.clone(),
        rendered_ids,
    };
    persist_manifest(store, &response)?;
    Ok(response)
}

fn empty_response(primary: &memory_inject::InjectResult) -> MemoryContextResponse {
    MemoryContextResponse {
        should_inject: false,
        injection: String::new(),
        items: vec![],
        due: vec![],
        agent_notes: String::new(),
        trust_summary: TrustSummary {
            verified: 0,
            corroborated: 0,
            single_source: 0,
            unverified: 0,
        },
        session_context: vec![],
        elapsed_ms: 0,
        decision_id: primary.decision_id.clone(),
        rank_state_epoch: primary.rank_state_epoch,
        memory_scope: primary.memory_scope.clone(),
        operation_id: primary.operation_id.clone(),
        rendered_ids: vec![],
    }
}

// ── 信任评估 ──────────────────────────────────────────────────────────

fn assess_trust(grounding: Option<&str>) -> TrustLevel {
    match grounding {
        Some("well_corroborated") | Some("corroborated") => TrustLevel::Corroborated,
        Some("single_source") => TrustLevel::SingleSource,
        _ => TrustLevel::Unverified,
    }
}

// ── Agent 感知 ────────────────────────────────────────────────────────

fn generate_agent_hint(agent_id: &str, title: &str) -> Option<String> {
    match agent_id {
        "research" => Some(format!("研究视角：关注「{}」的案例与数据", title)),
        "risk" => Some(format!("风控视角：关注「{}」的规则与阈值", title)),
        "main" => Some(format!("主视角：综合「{}」的全貌", title)),
        _ => None,
    }
}

// ── Agent 提示生成 ────────────────────────────────────────────────────

fn generate_agent_notes(agent_id: &str, task_type: TaskType, trust: &TrustSummary) -> String {
    let mut notes = Vec::new();

    if trust.unverified > 0 {
        notes.push(format!(
            "⚠️ {} 条未验证信息，请标注来源或交叉验证",
            trust.unverified
        ));
    }
    if trust.single_source > 0 {
        notes.push(format!(
            "📋 {} 条单一来源，建议补充佐证",
            trust.single_source
        ));
    }

    match (agent_id, task_type) {
        ("research", _) => notes.push("🔬 研究 Agent：优先引用 verified 来源，标注数据时效".into()),
        ("risk", _) => notes.push("🛡️ 风控 Agent：关注规则阈值，标注风险等级".into()),
        (_, TaskType::Question) => notes.push("❓ 问题模式：给精确答案，标注置信度".into()),
        (_, TaskType::Task) => notes.push("📋 任务模式：给操作步骤，标注前置条件".into()),
        _ => {}
    }

    if notes.is_empty() {
        "无特别提示".into()
    } else {
        notes.join("；")
    }
}

// ── 格式化 ────────────────────────────────────────────────────────────

fn format_context(
    items: &[ContextItem],
    due: &[DueReview],
    session: &[SessionEvent],
    agent_notes: &str,
    budget: usize,
) -> Option<(String, Vec<String>)> {
    let prefix = "[GS Wiki 记忆上下文]\n";

    // 会话上下文（情景记忆）
    let session_block = if session.is_empty() {
        String::new()
    } else {
        let mut block = String::from("\n[会话记忆]\n");
        for event in session {
            block.push_str(&format!("- [{}] {}\n", event.memory_kind, event.content));
        }
        block
    };

    // Agent 提示
    let notes_block = if agent_notes.is_empty() || agent_notes == "无特别提示" {
        String::new()
    } else {
        format!("\n[Agent 提示] {}\n", agent_notes)
    };

    // 知识项（带信任标注）
    let mut lines = Vec::new();
    for item in items {
        let trust_icon = match item.trust {
            TrustLevel::Verified => "✅",
            TrustLevel::Corroborated => "📋",
            TrustLevel::SingleSource => "⚠️",
            TrustLevel::Unverified => "❓",
        };
        let title = item.title.replace(['\n', '\r'], " ");
        let summary: String = item
            .summary
            .replace(['\n', '\r'], " ")
            .chars()
            .take(SUMMARY_CLIP_CHARS)
            .collect();
        let kind_str = item.memory_kind.as_deref().unwrap_or("semantic");
        let block = format!(
            "- {} [{}] **{}** ({}) [{}/{}]\n  {}",
            trust_icon,
            kind_str,
            title,
            item.knowledge_id,
            item.evidence_count,
            item.score,
            summary
        );
        lines.push((block, item.knowledge_id.clone()));
    }
    // 到期复习
    let due_block = if due.is_empty() {
        String::new()
    } else {
        let mut block = String::from("\n[到期复习]\n");
        for item in due {
            block.push_str(&format!("- {}（{}）\n", item.knowledge_id, item.due_at));
        }
        block
    };

    let base = format!("{prefix}{session_block}{notes_block}");
    let mut rendered = String::new();
    if !push_complete_block(&mut rendered, base.trim_end(), budget) {
        return None;
    }

    // direct item 的两行必须完整写入，不能只留标题或摘要残片。
    let mut rendered_ids = Vec::new();
    for (block, knowledge_id) in lines {
        if !push_complete_block(&mut rendered, &block, budget) {
            break;
        }
        rendered_ids.push(knowledge_id);
    }
    if rendered_ids.is_empty() {
        return None;
    }
    if !due_block.is_empty() {
        push_complete_block(&mut rendered, due_block.trim_end(), budget);
    }
    Some((rendered, rendered_ids))
}

fn push_complete_block(rendered: &mut String, block: &str, budget: usize) -> bool {
    let separator = usize::from(!rendered.is_empty());
    let next_len = rendered.chars().count() + separator + block.chars().count();
    if next_len > budget {
        return false;
    }
    if separator == 1 {
        rendered.push('\n');
    }
    rendered.push_str(block);
    true
}

// ── 设备社交（跨设备记忆同步）────────────────────────────────────────
//
// 第一性原理：用户可能在手机、笔记本、桌面等多设备使用。
// 记忆应该跟随用户，而不是跟随设备。
//
// 解决方案：设备注册 + 记忆同步 + 会话迁移。

/// 设备信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub device_type: String, // "mobile" | "laptop" | "desktop"
    pub last_seen: String,
    pub session_id: Option<String>,
}

/// 设备注册（幂等）
pub fn register_device(store: &Store, info: &DeviceInfo) -> Result<()> {
    store.connection().execute_batch(
        "CREATE TABLE IF NOT EXISTS device_registry (
            device_id TEXT PRIMARY KEY,
            device_type TEXT NOT NULL,
            last_seen TEXT NOT NULL,
            session_id TEXT,
            created_at TEXT NOT NULL
        );",
    )?;
    store.connection().execute(
        "INSERT INTO device_registry(device_id, device_type, last_seen, session_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(device_id) DO UPDATE SET
            device_type = excluded.device_type,
            last_seen = excluded.last_seen,
            session_id = excluded.session_id",
        params![
            info.device_id,
            info.device_type,
            info.last_seen,
            info.session_id,
            chrono::Utc::now().to_rfc3339()
        ],
    )?;
    Ok(())
}

/// 获取设备列表
pub fn list_devices(store: &Store) -> Result<Vec<DeviceInfo>> {
    store.connection().execute_batch(
        "CREATE TABLE IF NOT EXISTS device_registry (
            device_id TEXT PRIMARY KEY,
            device_type TEXT NOT NULL,
            last_seen TEXT NOT NULL,
            session_id TEXT,
            created_at TEXT NOT NULL
        );",
    )?;
    let mut stmt = store.connection().prepare(
        "SELECT device_id, device_type, last_seen, session_id FROM device_registry ORDER BY last_seen DESC"
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(DeviceInfo {
            device_id: row.get(0)?,
            device_type: row.get(1)?,
            last_seen: row.get(2)?,
            session_id: row.get(3)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// 会话迁移（从设备 A 到设备 B）
pub fn migrate_session(
    store: &Store,
    from_device: &str,
    to_device: &str,
    session_id: &str,
) -> Result<()> {
    // 更新目标设备
    store.connection().execute(
        "UPDATE device_registry SET session_id = ?1, last_seen = ?2 WHERE device_id = ?3",
        params![session_id, chrono::Utc::now().to_rfc3339(), to_device],
    )?;
    // 清除源设备会话
    store.connection().execute(
        "UPDATE device_registry SET session_id = NULL WHERE device_id = ?1",
        [from_device],
    )?;
    Ok(())
}

// ── 记忆关联图谱 ──────────────────────────────────────────────────────
//
// 记忆之间的关联：语义记忆 ←→ 情景记忆 ←→ 程序记忆。
// 例如：用户纠正（情景）→ 关联到规则（语义）→ 关联到操作（程序）。

/// 记忆关联
#[derive(Debug, Clone, Serialize)]
pub struct MemoryRelation {
    pub from_id: String,
    pub to_id: String,
    pub relation_type: String,
    pub strength: f64,
}

/// 获取记忆关联（1 跳）
pub fn get_memory_relations(
    store: &Store,
    knowledge_id: &str,
    limit: usize,
) -> Result<Vec<MemoryRelation>> {
    // 取同一条 relation revision 上的其他 participant，
    // 而不是把输入 ID 同时作为 from 和 to（那样只会返回自环）。
    let sql = "SELECT rp2.target_id, rp2.role_id, kr.revision_id
         FROM relation_participant rp1
         JOIN relation_participant rp2 ON rp2.revision_id = rp1.revision_id
         JOIN knowledge_revision kr ON kr.revision_id = rp1.revision_id
         JOIN knowledge_object relation_obj ON relation_obj.head_revision = rp1.revision_id
         JOIN knowledge_object target_obj ON target_obj.knowledge_id = rp2.target_id
                                            AND target_obj.state = 'active'
         WHERE rp1.target_id = ?1
           AND rp2.target_id IS NOT NULL
           AND rp2.target_id != rp1.target_id
           AND relation_obj.state = 'active'
         LIMIT ?2";
    let mut stmt = store.connection().prepare(sql)?;
    let rows = stmt.query_map(rusqlite::params![knowledge_id, limit as i64], |row| {
        Ok(MemoryRelation {
            from_id: knowledge_id.to_owned(),
            to_id: row.get(0)?,
            relation_type: row.get(1)?,
            strength: 0.5,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// 记忆图谱统计
#[derive(Debug, Clone, Serialize)]
pub struct MemoryGraphStats {
    pub total_nodes: u32,
    pub total_edges: u32,
    pub semantic_nodes: u32,
    pub episodic_nodes: u32,
    pub procedural_nodes: u32,
    pub avg_connections: f64,
}

/// 计算记忆图谱统计
pub fn compute_graph_stats(store: &Store) -> Result<MemoryGraphStats> {
    let total_nodes: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM knowledge_object WHERE state = 'active'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    // 一条边 = 一条关系修订（两个 participant 之间的连接）。
    // 直接数 relation_participant 行会把边数翻倍，
    // 因为每条关系都有 subject 和 object 两个 participant。
    let total_edges: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(DISTINCT rp.revision_id)
             FROM relation_participant rp
             JOIN knowledge_object ko ON ko.head_revision = rp.revision_id
             WHERE rp.target_id IS NOT NULL AND ko.state = 'active'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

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

    let avg_connections = if total_nodes > 0 {
        total_edges as f64 / total_nodes as f64
    } else {
        0.0
    };

    Ok(MemoryGraphStats {
        total_nodes: total_nodes as u32,
        total_edges: total_edges as u32,
        semantic_nodes: semantic as u32,
        episodic_nodes: episodic as u32,
        procedural_nodes: procedural as u32,
        avg_connections,
    })
}

// ── 测试 ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        (dir, store)
    }

    fn make_request(prompt: &str) -> MemoryContextRequest {
        MemoryContextRequest {
            prompt: prompt.into(),
            agent_id: None,
            session_id: None,
            task_type: None,
            budget: None,
            memory_limit: None,
            allowlist: None,
            memory_scope: None,
        }
    }

    #[test]
    fn short_prompt_returns_empty() {
        let (_d, mut store) = make_store();
        let result = build_context(&mut store, make_request("hi")).unwrap();
        assert!(result.items.is_empty());
    }

    #[test]
    fn oversized_prompt_rejected() {
        let (_d, mut store) = make_store();
        let long = "x".repeat(MAX_PROMPT_CHARS + 1);
        let result = build_context(&mut store, make_request(&long));
        assert!(result.is_err());
    }

    #[test]
    fn agent_hints_generated() {
        let hint = generate_agent_hint("research", "订单异常");
        assert!(hint.is_some());
        let hint = generate_agent_hint("risk", "风控规则");
        assert!(hint.is_some());
    }

    #[test]
    fn device_registration_works() {
        let (_d, store) = make_store();
        let info = DeviceInfo {
            device_id: "device_001".into(),
            device_type: "mobile".into(),
            last_seen: chrono::Utc::now().to_rfc3339(),
            session_id: Some("sess_001".into()),
        };
        register_device(&store, &info).unwrap();
        let devices = list_devices(&store).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_type, "mobile");
    }

    #[test]
    fn session_migration_works() {
        let (_d, store) = make_store();
        let info1 = DeviceInfo {
            device_id: "phone".into(),
            device_type: "mobile".into(),
            last_seen: chrono::Utc::now().to_rfc3339(),
            session_id: Some("sess_001".into()),
        };
        let info2 = DeviceInfo {
            device_id: "laptop".into(),
            device_type: "laptop".into(),
            last_seen: chrono::Utc::now().to_rfc3339(),
            session_id: None,
        };
        register_device(&store, &info1).unwrap();
        register_device(&store, &info2).unwrap();
        migrate_session(&store, "phone", "laptop", "sess_001").unwrap();
        let devices = list_devices(&store).unwrap();
        let laptop = devices.iter().find(|d| d.device_id == "laptop").unwrap();
        assert_eq!(laptop.session_id, Some("sess_001".into()));
    }

    #[test]
    fn memory_graph_stats_computes() {
        let (_d, store) = make_store();
        let stats = compute_graph_stats(&store).unwrap();
        assert!(stats.total_nodes < u32::MAX);
    }

    #[test]
    fn format_includes_trust_and_session() {
        let items = vec![ContextItem {
            knowledge_id: "k1".into(),
            kind: "assertion".into(),
            title: "标题".into(),
            summary: "摘要".into(),
            score: 0.9,
            total_relevance: None,
            direct_relevance: None,
            match_routes: vec![],
            usability: None,
            memory_kind: Some("episodic".into()),
            trust: TrustLevel::Verified,
            evidence_count: 3,
            agent_hint: None,
        }];
        let session = vec![SessionEvent {
            knowledge_id: "k2".into(),
            content: "上次讨论".into(),
            occurred_at: "2026-01-01".into(),
            memory_kind: "episodic".into(),
        }];
        let text = format_context(&items, &[], &session, "⚠️ 1 条未验证", 500)
            .expect("one complete direct item must fit")
            .0;
        assert!(text.contains("✅"));
        assert!(text.contains("会话记忆"));
        assert!(text.contains("Agent 提示"));
    }

    #[test]
    fn context_due_includes_rfc3339_access_due_at() {
        let (_d, mut store) = make_store();
        use crate::{record_access, CanonicalEngine, CommandControl};
        use gswiki_domain::{CanonicalPayload, KnowledgeId};

        let id = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "ContextDueToken".into(),
                    aliases: vec![],
                    summary: "same-day context review fixture".into(),
                },
                None,
                CommandControl::new("due-test", "publish", "context-due-token"),
            )
            .unwrap();
        record_access(&mut store, std::slice::from_ref(&id), "context-test").unwrap();

        let response = build_context(
            &mut store,
            MemoryContextRequest {
                prompt: "ContextDueToken unique query".into(),
                agent_id: None,
                session_id: None,
                task_type: None,
                budget: None,
                memory_limit: None,
                allowlist: None,
                memory_scope: None,
            },
        )
        .unwrap();
        assert!(
            response
                .due
                .iter()
                .any(|item| item.knowledge_id == id.as_str()),
            "RFC3339 due_at must appear in memory context due list, got {:?}",
            response.due
        );
    }
}
