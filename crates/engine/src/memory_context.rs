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

use crate::{memory_kind, Result, SearchService, Store};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

// ── 配置常量 ──────────────────────────────────────────────────────────

pub const DEFAULT_BUDGET: usize = 1200;
pub const DEFAULT_MEMORY_LIMIT: usize = 5;
pub const MIN_PROMPT_CHARS: usize = 6;
pub const MAX_PROMPT_CHARS: usize = 2000;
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
}

/// 记忆上下文项（带信任标注）
#[derive(Debug, Clone, Serialize)]
pub struct ContextItem {
    pub knowledge_id: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub score: f64,
    pub memory_kind: Option<String>,
    pub trust: TrustLevel,
    pub evidence_count: u32,
    /// 来源标注（哪个 Agent 视角）
    pub agent_hint: Option<String>,
}

/// 记忆上下文响应（多 Agent 协调）
#[derive(Debug, Clone, Serialize)]
pub struct MemoryContextResponse {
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
    let start = std::time::Instant::now();
    let prompt = request.prompt.trim();

    // 边界防护
    if prompt.chars().count() < MIN_PROMPT_CHARS {
        return Ok(empty_response());
    }
    if prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(crate::EngineError::InvalidData("prompt too long".into()));
    }

    let budget = request.budget.unwrap_or(DEFAULT_BUDGET);
    let memory_limit = request.memory_limit.unwrap_or(DEFAULT_MEMORY_LIMIT).min(20);
    let allowlist: Option<HashSet<String>> = request.allowlist.map(|ids| ids.into_iter().collect());
    let task_type = request.task_type.unwrap_or(TaskType::Unknown);
    let agent_id = request.agent_id.unwrap_or_else(|| "main".into());

    // 1. 检索（委托 SearchService）
    let spec = gswiki_domain::QuerySpec::for_text(prompt, (memory_limit * 3) as u32);
    let mut service = SearchService::new(store);
    let outcome = service.search(spec)?;

    // 2. 转换为 ContextItem + 信任标注
    let mut items: Vec<ContextItem> = outcome
        .slice
        .items
        .iter()
        .map(|item| {
            let knowledge_id = item.knowledge_id.as_str().to_owned();
            let trust = assess_trust(item);
            let evidence_count = estimate_evidence(store, &knowledge_id);
            ContextItem {
                knowledge_id,
                kind: format!("{:?}", item.kind).to_lowercase(),
                title: item.title.clone(),
                summary: item.summary.clone(),
                score: item.usability.unwrap_or(0.5),
                memory_kind: memory_kind::get_kind(store, item.knowledge_id.as_str())
                    .ok()
                    .flatten()
                    .map(|k| k.as_str().to_string()),
                trust,
                evidence_count,
                agent_hint: generate_agent_hint(&agent_id, &item.title),
            }
        })
        .collect();

    // 3. 白名单过滤
    if let Some(allowed) = &allowlist {
        items.retain(|c| allowed.contains(&c.knowledge_id));
    }

    // 4. 任务感知排序（question→精确 > task→流程 > reference→全面）
    apply_task_ranking(&mut items, task_type);

    // 5. Agent 感知截断
    items.truncate(memory_limit);

    // 6. 到期复习
    let hit_ids: HashSet<String> = items.iter().map(|i| i.knowledge_id.clone()).collect();
    let due = due_for_hits(store, &hit_ids, 3)?;

    // 7. 会话上下文（情景记忆）
    let session_context = if let Some(ref session_id) = request.session_id {
        memory_kind::recent_episodic(store, Some(session_id), 5, 7)?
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

    // 8. 信任摘要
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

    // 9. Agent 专属提示
    let agent_notes = generate_agent_notes(&agent_id, task_type, &trust_summary);

    // 10. 格式化注入
    let injection = format_context(&items, &due, &session_context, &agent_notes, budget);

    Ok(MemoryContextResponse {
        injection,
        items,
        due,
        agent_notes,
        trust_summary,
        session_context,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

fn empty_response() -> MemoryContextResponse {
    MemoryContextResponse {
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
    }
}

// ── 信任评估 ──────────────────────────────────────────────────────────

fn assess_trust(item: &gswiki_domain::KnowledgeItem) -> TrustLevel {
    match item.grounding.as_deref() {
        Some("well_corroborated") => TrustLevel::Verified,
        Some("corroborated") => TrustLevel::Corroborated,
        Some("single_source") => TrustLevel::SingleSource,
        _ => TrustLevel::Unverified,
    }
}

fn estimate_evidence(store: &Store, knowledge_id: &str) -> u32 {
    store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_evidence_link WHERE subject_id = ?1",
            [knowledge_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0) as u32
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

fn apply_task_ranking(items: &mut [ContextItem], task_type: TaskType) {
    // 任务感知：question 偏精确，task 偏流程，reference 偏全面
    match task_type {
        TaskType::Question => {
            // 问题：信任度优先
            items.sort_by(|a, b| {
                let ta = trust_score(a.trust);
                let tb = trust_score(b.trust);
                tb.partial_cmp(&ta)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(
                        b.score
                            .partial_cmp(&a.score)
                            .unwrap_or(std::cmp::Ordering::Equal),
                    )
            });
        }
        TaskType::Task => {
            // 任务：程序记忆优先
            items.sort_by(|a, b| {
                let ka = if a.memory_kind.as_deref() == Some("procedural") {
                    1.0
                } else {
                    0.0
                };
                let kb = if b.memory_kind.as_deref() == Some("procedural") {
                    1.0
                } else {
                    0.0
                };
                kb.partial_cmp(&ka)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(
                        b.score
                            .partial_cmp(&a.score)
                            .unwrap_or(std::cmp::Ordering::Equal),
                    )
            });
        }
        _ => {
            // 参考/默认：评分排序
            items.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
    }
}

fn trust_score(trust: TrustLevel) -> f64 {
    match trust {
        TrustLevel::Verified => 1.0,
        TrustLevel::Corroborated => 0.7,
        TrustLevel::SingleSource => 0.4,
        TrustLevel::Unverified => 0.1,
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

// ── 到期复习 ──────────────────────────────────────────────────────────

fn due_for_hits(store: &Store, hit_ids: &HashSet<String>, limit: usize) -> Result<Vec<DueReview>> {
    if hit_ids.is_empty() {
        return Ok(vec![]);
    }
    let placeholders = hit_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT ms.knowledge_id, ms.due_at, ms.importance,
                COALESCE(json_extract(kr.payload_json,'$.value.name'),
                         json_extract(kr.payload_json,'$.value.claim_text'),'') AS title
         FROM canonical_memory_state ms
         JOIN knowledge_object ko ON ko.knowledge_id = ms.knowledge_id AND ko.state = 'active'
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ms.due_at <= ?1 AND ms.knowledge_id IN ({placeholders})
         ORDER BY ms.due_at LIMIT ?"
    );
    let now = chrono::Utc::now().to_rfc3339();
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    params.push(Box::new(now));
    for id in hit_ids {
        params.push(Box::new(id.clone()));
    }
    params.push(Box::new(limit as i64));
    let param_refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let mut statement = store.connection().prepare(&sql)?;
    let rows = statement.query_map(param_refs.as_slice(), |row| {
        Ok(DueReview {
            knowledge_id: row.get(0)?,
            due_at: row.get(1)?,
            importance: row.get(2)?,
            title: row.get(3)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

// ── 格式化 ────────────────────────────────────────────────────────────

fn format_context(
    items: &[ContextItem],
    due: &[DueReview],
    session: &[SessionEvent],
    agent_notes: &str,
    budget: usize,
) -> String {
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
        lines.push(format!(
            "- {} [{}] **{}** ({}) [{}/{}]\n  {}",
            trust_icon,
            kind_str,
            title,
            item.knowledge_id,
            item.evidence_count,
            item.score,
            summary
        ));
    }
    let context = lines.join("\n");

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

    let all = format!(
        "{}{}{}{}{}",
        prefix, session_block, notes_block, context, due_block
    );
    let budget = budget.max(80);

    // 按行截断
    let mut truncated = String::new();
    let mut used = 0;
    for line in all.split('\n') {
        let line_len = line.chars().count();
        if used + line_len + 1 > budget {
            break;
        }
        if !truncated.is_empty() {
            truncated.push('\n');
            used += 1;
        }
        truncated.push_str(line);
        used += line_len;
    }
    truncated.trim_end().to_owned()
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
    fn trust_levels_ordered() {
        assert!(trust_score(TrustLevel::Verified) > trust_score(TrustLevel::Corroborated));
        assert!(trust_score(TrustLevel::Corroborated) > trust_score(TrustLevel::SingleSource));
    }

    #[test]
    fn agent_hints_generated() {
        let hint = generate_agent_hint("research", "订单异常");
        assert!(hint.is_some());
        let hint = generate_agent_hint("risk", "风控规则");
        assert!(hint.is_some());
    }

    #[test]
    fn task_ranking_prefers_procedural_for_tasks() {
        let mut items = vec![
            ContextItem {
                knowledge_id: "a".into(),
                kind: "assertion".into(),
                title: "t".into(),
                summary: "".into(),
                score: 0.8,
                memory_kind: Some("semantic".into()),
                trust: TrustLevel::Verified,
                evidence_count: 5,
                agent_hint: None,
            },
            ContextItem {
                knowledge_id: "b".into(),
                kind: "assertion".into(),
                title: "t".into(),
                summary: "".into(),
                score: 0.6,
                memory_kind: Some("procedural".into()),
                trust: TrustLevel::Corroborated,
                evidence_count: 2,
                agent_hint: None,
            },
        ];
        apply_task_ranking(&mut items, TaskType::Task);
        assert_eq!(
            items[0].knowledge_id, "b",
            "procedural should rank first for tasks"
        );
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
        let text = format_context(&items, &[], &session, "⚠️ 1 条未验证", 500);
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
