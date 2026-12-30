//! [修改内容→影响范围→验证方式]
//! 精准记忆注入引擎 v4：委托 SearchService，保留相关性顺序并执行保守注入门控。
//! 影响范围：HTTP /api/v1/memory/inject、MCP、DSH 适配器。
//! 验证方式：单元测试 + 集成测试覆盖全流程。
//!
//! 第一性原理：检索/评分/图扩展是 SearchService 的职责，不是注入模块的。
//! 注入模块只负责：查询理解 → 调 SearchService → 过滤 → 预算格式化。
//! 旧版自建 LIKE 检索 + 自建评分 + JSON 图扩展 = 三倍重复实现，全部废弃。
//!
//! 已有基础设施（不再重复实现）：
//! - FTS5 trigram + BM25（canonical_search_fts）
//! - 六维评分（trust/usage/recency/domain_fit/spread/duplicate）
//! - relation_participant 表（索引化关系图）
//! - SearchService::search() + recall()

use crate::{memory_event::MemoryScope, memory_kind, Result, SearchOutcome, SearchService, Store};
use gswiki_domain::DecisionId;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

// ── 配置常量 ──────────────────────────────────────────────────────────

pub const DEFAULT_MAX_CHARS: usize = 1200;
pub const DEFAULT_MEMORY_LIMIT: usize = 3;
pub const DEFAULT_DUE_LIMIT: usize = 2;
pub const MIN_PROMPT_CHARS: usize = 2;
pub const MAX_PROMPT_CHARS: usize = 2000;
pub const SUMMARY_CLIP_CHARS: usize = 160;
pub const MAX_TERMS: usize = 6;
pub const MAX_ALLOWLIST: usize = 1000;
/// A short prompt needs a lexical/identifier anchor unless it carries more context.
const SHORT_PROMPT_CHARS: usize = 12;
/// Minimum raw weighted RRF for an automatic-injection direct hit.
///
/// FTS has route weight 1.0 and RRF denominator `60 + zero_based_rank + 1`.
/// Therefore rank 15 (the top-16 boundary) contributes `1/(60+15+1) = 1/76`.
/// This is an explainable rank cutoff, not a probability or confidence estimate.
pub const DIRECT_RRF_MIN: f64 = 1.0 / 76.0;
/// Graph-only neighbours have no direct raw RRF; zero keeps that absence explicit.
pub const GRAPH_BASE_SCORE: f64 = 0.0;

// ── 数据结构 ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectHit {
    pub knowledge_id: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    /// Total raw weighted RRF; zero for graph-only attached context.
    pub score: f64,
    /// Direct-only raw RRF used by the automatic-injection eligibility gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_relevance: Option<f64>,
    /// Legacy field name: the number of distinct direct routes (exact/fts5/vector).
    pub matched_terms: u32,
    pub from_graph: bool,
    /// 记忆类型（semantic/episodic/procedural）
    pub memory_kind: Option<String>,
    /// Integrity usability, transported separately from retrieval relevance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usability: Option<f64>,
    /// Retrieval routes that contributed to this hit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub match_routes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DueItem {
    pub knowledge_id: String,
    pub title: String,
    pub due_at: String,
    pub importance: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectResult {
    pub should_inject: bool,
    pub injection: String,
    pub hits: Vec<InjectHit>,
    pub due: Vec<DueItem>,
    pub candidates: usize,
    pub graph_expanded: usize,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<DecisionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_state_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_scope: Option<MemoryScope>,
    #[serde(default)]
    pub rendered_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    /// (knowledge_id, revision_id) pairs matching `rendered_ids` at compute time.
    /// Never serialized: callers persist it via `persist_render_manifest_for_inject`.
    #[serde(skip)]
    pub render_items: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectRequest {
    pub prompt: String,
    pub max_chars: Option<usize>,
    pub memory_limit: Option<usize>,
    pub due_limit: Option<usize>,
    pub allowlist: Option<Vec<String>>,
    /// 本轮不应再次注入的条目（例如同一会话最近刚注入过的）。
    /// 防重复疲劳：无状态的检索对重复 query 永远返回同一批 hits，
    /// 由调用方维护最近注入的 id 滚动集并在此排除。
    #[serde(default)]
    pub exclude: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_scope: Option<MemoryScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

// Search chain 只复用候选与稳定排序；InjectResult 的过滤、装饰和正文
// 必须随每次请求实时计算，不能由外层结果缓存跳过 run/audit。

// ── 主入口 ────────────────────────────────────────────────────────────

pub fn inject(store: &mut Store, request: InjectRequest) -> Result<InjectResult> {
    inject_with_embedder(store, request, None)
}

pub fn inject_with_embedder(
    store: &mut Store,
    request: InjectRequest,
    embedder: Option<&dyn crate::model::Embedder>,
) -> Result<InjectResult> {
    // 与 R49 一体 search 一致：先重放 outbox（新 publish 对检索可见），再计算。
    // reader 版（inject_compute）不做此步——由调用方在 writer 阶段负责。
    let _ = crate::outbox::OutboxWorker::new(&*store).process_pending();
    let (result, audit) = match inject_compute_with_embedder(store, request.clone(), embedder) {
        Ok(pair) => pair,
        Err(crate::EngineError::InvalidState(message))
            if message == SearchService::NEEDS_INDEX_REBUILD =>
        {
            // 索引未建或积压：一体路径先重建再计算（与 R49 一体 search 同模式）。
            SearchService::new(store).rebuild_index()?;
            inject_compute_with_embedder(store, request, embedder)?
        }
        Err(error) => return Err(error),
    };
    if let Some(audit) = audit {
        SearchService::persist_audit(store, audit)?;
    }
    persist_render_manifest_for_inject(store, &result)?;
    Ok(result)
}

/// 只读计算版：检索在 WAL reader 上执行（search_compute），审计写（SearchAudit）
/// 透传给调用方在 writer 上 persist——与 R49 search 的 compute+persist 同构。
/// 返回 None audit 表示未发生检索（prompt 过短等边界）。
pub fn inject_compute_with_embedder(
    store: &mut Store,
    request: InjectRequest,
    embedder: Option<&dyn crate::model::Embedder>,
) -> Result<(InjectResult, Option<crate::search::SearchAudit>)> {
    inject_compute_with_embedder_at(store, request, embedder, chrono::Utc::now())
}

fn inject_compute_with_embedder_at(
    store: &mut Store,
    mut request: InjectRequest,
    embedder: Option<&dyn crate::model::Embedder>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(InjectResult, Option<crate::search::SearchAudit>)> {
    let start = std::time::Instant::now();
    request.memory_scope = request
        .memory_scope
        .take()
        .map(|scope| MemoryScope::new(scope.scope_type, &scope.scope_id))
        .transpose()?;
    if let Some(scope) = request.memory_scope.as_ref() {
        if scope.scope_type == crate::memory_event::MemoryScopeType::Session
            && request.session_id.as_deref() != Some(scope.scope_id.as_str())
        {
            return Err(crate::EngineError::InvalidData(
                "session memory scope must match request.session_id".into(),
            ));
        }
    }
    let prompt = request.prompt.trim();

    // 边界防护
    let prompt_len = prompt.chars().count();
    if prompt_len < MIN_PROMPT_CHARS {
        return Ok((empty_result(), None));
    }
    if prompt_len > MAX_PROMPT_CHARS {
        return Err(crate::EngineError::InvalidData(format!(
            "prompt too long ({prompt_len} > {MAX_PROMPT_CHARS} chars)"
        )));
    }
    // The bridge has its own request-saving gate; this deterministic server-side gate
    // remains the main defence for MCP/HTTP callers and configurable bridge overrides.
    if !prompt_is_informative(prompt, prompt_len) {
        return Ok((empty_result(), None));
    }

    let max_chars = request.max_chars.unwrap_or(DEFAULT_MAX_CHARS);
    let memory_limit = request.memory_limit.unwrap_or(DEFAULT_MEMORY_LIMIT).min(20);
    let due_limit = request.due_limit.unwrap_or(DEFAULT_DUE_LIMIT).min(10);

    let allowlist: Option<HashSet<String>> = request
        .allowlist
        .map(|ids| {
            if ids.len() > MAX_ALLOWLIST {
                Err(crate::EngineError::InvalidData(format!(
                    "allowlist too large ({} > {MAX_ALLOWLIST})",
                    ids.len()
                )))
            } else {
                Ok(ids.into_iter().collect())
            }
        })
        .transpose()?;

    // 1. 委托 SearchService；自动注入只消费它保留的真实路由与原始 RRF。
    let spec = gswiki_domain::QuerySpec::for_text(prompt, (memory_limit * 4) as u32);
    let mut service = SearchService::new(store);
    if let Some(emb) = embedder {
        service = service.with_embedder(emb);
    }
    if let Some(scope) = request.memory_scope.clone() {
        service = service.with_memory_scope(scope)?;
    }
    let (outcome, search_audit) = service.search_compute(spec)?;

    // 2. 转换为 InjectHit。usability 仅作独立信任信号，不能冒充相关度。
    let mut candidates: Vec<InjectHit> = outcome
        .slice
        .items
        .iter()
        .map(|item| {
            let matched_terms = direct_route_count(&item.match_routes);
            InjectHit {
                knowledge_id: item.knowledge_id.as_str().to_owned(),
                kind: format!("{:?}", item.kind).to_lowercase(),
                title: item.title.clone(),
                summary: item.summary.clone(),
                score: item.relevance.unwrap_or(0.0),
                direct_relevance: item.direct_relevance,
                matched_terms,
                from_graph: matched_terms == 0
                    && item.match_routes.iter().any(|route| route == "graph"),
                memory_kind: None,
                usability: item.usability,
                match_routes: item.match_routes.clone(),
            }
        })
        .collect();

    // Scoped Inject 在图种子与 take(memory_limit) 之前排除该 scope 的 retired/dormant，
    // 让后续 active 直接命中补位。legacy unscoped（memory_scope=None）保持既有行为：
    // 不套用任一 scope 的退休/休眠投影，也不按 scoped recall_status 过滤。
    if request.memory_scope.is_some() {
        let suppressed: HashSet<&str> = outcome
            .slice
            .items
            .iter()
            .filter(|item| matches!(item.recall_status.as_deref(), Some("retired" | "dormant")))
            .map(|item| item.knowledge_id.as_str())
            .collect();
        candidates.retain(|candidate| !suppressed.contains(candidate.knowledge_id.as_str()));
    }

    // 3. 白名单过滤
    if let Some(allowed) = &allowlist {
        candidates.retain(|c| allowed.contains(&c.knowledge_id));
    }

    // 3.5 防重复：排除调用方声明的最近注入项。放在图扩展之前，
    // 被排除的条目既不能直接命中，也不作为扩展的种子。
    let excluded: HashSet<&str> = request
        .exclude
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(String::as_str)
        .collect();
    if !excluded.is_empty() {
        candidates.retain(|c| !excluded.contains(c.knowledge_id.as_str()));
    }

    // 3.8 自动注入比手动搜索保守：LIKE/graph 只能辅助召回，不能独立触发。
    // 查询里的字母数字专有标识（例如 P4）也必须出现在直接命中文本中，
    // 防止“完成P4 交付状态”被只命中“交付状态”的无关对象带走。
    let required_identifiers = query_identifiers(prompt);
    let prompt_bigrams = informative_cjk_bigrams(prompt);
    candidates.retain(|candidate| {
        eligible_for_injection(candidate, &required_identifiers)
            || multi_bigram_like_eligible(candidate, &prompt_bigrams, &required_identifiers)
    });

    // Scoped Inject：cooling 稳定降权到 active 之后作补位（组内保持 Search 相关性顺序）。
    // legacy unscoped（memory_scope=None）不套用任一 scope 的 cooling 排序。
    if request.memory_scope.is_some() {
        let cooling_ids: HashSet<&str> = outcome
            .slice
            .items
            .iter()
            .filter(|item| item.recall_status.as_deref() == Some("cooling"))
            .map(|item| item.knowledge_id.as_str())
            .collect();
        if !cooling_ids.is_empty() {
            candidates
                .sort_by_key(|candidate| cooling_ids.contains(candidate.knowledge_id.as_str()));
        }
    }

    // 4. 图扩展（用 relation_participant 索引表，不用 JSON 解析）
    let primary_ids: Vec<String> = candidates
        .iter()
        .take(memory_limit)
        .map(|c| c.knowledge_id.clone())
        .collect();
    let mut seen: HashSet<String> = candidates.iter().map(|c| c.knowledge_id.clone()).collect();
    let mut graph_expanded = 0;
    if !primary_ids.is_empty() {
        let expanded = graph_expand_fast(
            store,
            &primary_ids,
            memory_limit,
            request.memory_scope.as_ref(),
        )?;
        for mut hit in expanded {
            if let Some(allowed) = &allowlist {
                if !allowed.contains(&hit.knowledge_id) {
                    continue;
                }
            }
            if excluded.contains(hit.knowledge_id.as_str()) {
                continue;
            }
            if seen.insert(hit.knowledge_id.clone()) {
                hit.from_graph = true;
                candidates.push(hit);
                graph_expanded += 1;
            }
        }
    }

    // 5. 保留 SearchService 的相关性顺序；图邻居只追加，不再按 usability 重排。
    let mut hits: Vec<InjectHit> = candidates.into_iter().take(memory_limit).collect();

    if hits.is_empty() {
        let result = empty_search_result(&outcome);
        return Ok((result, Some(search_audit)));
    }

    // 6. 到期复习（只取命中项内的）
    let hit_ids: HashSet<String> = hits.iter().map(|h| h.knowledge_id.clone()).collect();
    let due = due_for_hits_with_scope(
        store,
        &hit_ids,
        due_limit,
        request.memory_scope.as_ref(),
        now,
    )?;

    // 7. 标记记忆类型（单条 IN 批量读取，保留旧逐条查询失败时留空的语义）
    let kind_ids: Vec<String> = hits.iter().map(|hit| hit.knowledge_id.clone()).collect();
    let kinds = memory_kind::kinds_for(store, &kind_ids).unwrap_or_default();
    for hit in &mut hits {
        hit.memory_kind = kinds.get(&hit.knowledge_id).cloned();
    }

    // 8. 格式化（按行截断）
    let (injection, rendered_ids) = format_injection(&hits, &due, max_chars);
    let mut render_items = Vec::with_capacity(rendered_ids.len());
    for hit in &hits {
        let knowledge_id = &hit.knowledge_id;
        let revision = outcome
            .slice
            .items
            .iter()
            .find(|item| item.knowledge_id.as_str() == knowledge_id.as_str())
            .map(|item| item.revision_id.as_str().to_owned())
            .or_else(|| {
                store
                    .connection()
                    .query_row(
                        "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                        [knowledge_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .ok()
                    .flatten()
            });
        if let Some(revision) = revision {
            render_items.push((knowledge_id.clone(), revision));
        }
    }

    let result = InjectResult {
        should_inject: !injection.is_empty(),
        injection,
        hits,
        due,
        candidates: seen.len(),
        graph_expanded,
        elapsed_ms: start.elapsed().as_millis() as u64,
        decision_id: outcome.decision_id.clone(),
        rank_state_epoch: outcome.rank_state_epoch,
        memory_scope: outcome.memory_scope.clone(),
        rendered_ids,
        operation_id: Some(outcome.operation_id.as_str().to_owned()),
        render_items,
    };
    Ok((result, Some(search_audit)))
}

pub(crate) fn prompt_is_informative(prompt: &str, prompt_len: usize) -> bool {
    prompt_len > SHORT_PROMPT_CHARS || has_informative_anchor(prompt)
}

fn cjk_char_count(token: &str) -> usize {
    token
        .chars()
        .filter(|character| {
            ('\u{3400}'..='\u{4dbf}').contains(character)
                || ('\u{4e00}'..='\u{9fff}').contains(character)
        })
        .count()
}

const GENERIC_COMMAND_TOKENS: &[&str] = &[
    "完成", "这个", "那个", "一下", "好的", "可以", "帮我", "请把", "继续", "开始", "结束", "处理",
];

fn informative_cjk_bigrams(prompt: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    prompt
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .filter(|token| cjk_char_count(token) == 2 && !GENERIC_COMMAND_TOKENS.contains(token))
        .map(|token| token.to_lowercase())
        .filter(|token| seen.insert(token.clone()))
        .collect()
}

fn has_informative_anchor(prompt: &str) -> bool {
    let strong_single_anchor = prompt
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .any(|token| {
            let cjk_chars = cjk_char_count(token);
            let ascii_letters = token
                .chars()
                .filter(|character| character.is_ascii_alphabetic())
                .count();
            let has_digit = token.chars().any(|character| character.is_ascii_digit());
            cjk_chars >= 3 || ascii_letters >= 3 || (ascii_letters > 0 && has_digit)
        });
    strong_single_anchor || informative_cjk_bigrams(prompt).len() >= 3
}

/// Extract letter+digit identifiers without treating the surrounding CJK command as part
/// of the identifier. These are anchors that a direct hit must actually contain.
fn query_identifiers(prompt: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    prompt
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| {
            token
                .chars()
                .any(|character| character.is_ascii_alphabetic())
                && token.chars().any(|character| character.is_ascii_digit())
        })
        .map(str::to_lowercase)
        .filter(|token| seen.insert(token.clone()))
        .collect()
}

fn direct_route_count(routes: &[String]) -> u32 {
    routes
        .iter()
        .filter(|route| matches!(route.as_str(), "exact" | "fts5" | "vector"))
        .count() as u32
}

fn identifiers_present(hit: &InjectHit, required_identifiers: &[String]) -> bool {
    let matched_text = format!("{} {}", hit.title, hit.summary);
    required_identifiers.iter().all(|identifier| {
        matched_text
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|token| token.eq_ignore_ascii_case(identifier))
    })
}

fn eligible_for_injection(hit: &InjectHit, required_identifiers: &[String]) -> bool {
    if hit.direct_relevance.unwrap_or(0.0) < DIRECT_RRF_MIN
        || direct_route_count(&hit.match_routes) == 0
    {
        return false;
    }
    identifiers_present(hit, required_identifiers)
}

/// Trigram FTS cannot index two-character CJK words, so pure bigram queries only
/// arrive via LIKE. Admit a LIKE hit only when at least three distinct domain
/// bigrams were queried and the candidate text contains all leading terms (up to
/// six), keeping single-word or partial LIKE noise outside automatic injection.
fn multi_bigram_like_eligible(
    hit: &InjectHit,
    bigrams: &[String],
    required_identifiers: &[String],
) -> bool {
    if bigrams.len() < 3 || !hit.match_routes.iter().any(|route| route == "like") {
        return false;
    }
    let matched_text = format!("{} {}", hit.title, hit.summary).to_lowercase();
    bigrams
        .iter()
        .take(6)
        .all(|term| matched_text.contains(term))
        && identifiers_present(hit, required_identifiers)
}

fn empty_result() -> InjectResult {
    InjectResult {
        should_inject: false,
        injection: String::new(),
        hits: vec![],
        due: vec![],
        candidates: 0,
        graph_expanded: 0,
        elapsed_ms: 0,
        decision_id: None,
        rank_state_epoch: None,
        memory_scope: None,
        rendered_ids: vec![],
        operation_id: None,
        render_items: vec![],
    }
}

/// 持久化 Inject 最终 render manifest。必须在 Search audit 持久化之后调用；
/// 无 operation（短 prompt 等）时不写。写失败返回 Err，不伪造成功。
pub fn persist_render_manifest_for_inject(store: &Store, result: &InjectResult) -> Result<()> {
    let Some(operation_id) = result.operation_id.as_deref() else {
        return Ok(());
    };
    persist_render_manifest_rows(
        store,
        operation_id,
        result.decision_id.as_ref().map(|id| id.as_str()),
        result.rank_state_epoch,
        result.memory_scope.as_ref(),
        &render_items_for_ids(&result.render_items, &result.rendered_ids),
    )
}

pub(crate) fn render_items_for_ids(
    render_items: &[(String, String)],
    ids: &[String],
) -> Vec<(String, String)> {
    let wanted: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    render_items
        .iter()
        .filter(|(knowledge_id, _)| wanted.contains(knowledge_id.as_str()))
        .cloned()
        .collect()
}

pub(crate) fn persist_render_manifest_rows(
    store: &Store,
    operation_id: &str,
    decision_id: Option<&str>,
    rank_state_epoch: Option<u64>,
    memory_scope: Option<&MemoryScope>,
    items: &[(String, String)],
) -> Result<()> {
    use std::collections::BTreeMap;
    let mut unique = BTreeMap::new();
    for (knowledge_id, revision_id) in items {
        unique.insert(knowledge_id.as_str(), revision_id.as_str());
    }
    crate::memory_event::with_immediate_transaction(store, |connection| {
        let persisted_run: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM canonical_search_run WHERE operation_id=?1)",
            [operation_id],
            |row| row.get(0),
        )?;
        if !persisted_run {
            return Err(crate::EngineError::InvalidData(
                "render manifest requires a persisted search run/audit".into(),
            ));
        }
        use rusqlite::OptionalExtension as _;
        let (scope_type, scope_id) = match memory_scope {
            Some(scope) => (
                Some(scope.scope_type.as_str()),
                Some(scope.scope_id.as_str()),
            ),
            None => (None, None),
        };
        type ManifestHeaderRow = (Option<String>, Option<i64>, Option<String>, Option<String>);
        let existing_header: Option<ManifestHeaderRow> = connection
            .query_row(
                "SELECT decision_id,rank_state_epoch,scope_type,scope_id
                     FROM canonical_memory_render_operation WHERE operation_id=?1",
                [operation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((existing_decision, existing_epoch, existing_scope_type, existing_scope_id)) =
            existing_header
        {
            let mut statement = connection.prepare(
                "SELECT knowledge_id,revision_id FROM canonical_memory_render_item
                 WHERE operation_id=?1",
            )?;
            let rows = statement.query_map([operation_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut existing_items = BTreeMap::new();
            for row in rows {
                let (knowledge_id, revision_id) = row?;
                existing_items.insert(knowledge_id, revision_id);
            }
            let new_items: BTreeMap<String, String> = unique
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect();
            let header_matches = existing_decision.as_deref() == decision_id
                && existing_epoch == rank_state_epoch.map(|value| value as i64)
                && existing_scope_type.as_deref() == scope_type
                && existing_scope_id.as_deref() == scope_id;
            if header_matches && existing_items == new_items {
                return Ok(());
            }
            return Err(crate::EngineError::InvalidData(format!(
                "render manifest conflict for operation {operation_id}: existing manifest differs"
            )));
        }
        connection.execute(
            "INSERT INTO canonical_memory_render_operation(
                operation_id,decision_id,rank_state_epoch,scope_type,scope_id,created_at
             ) VALUES (?1,?2,?3,?4,?5,?6)",
            rusqlite::params![
                operation_id,
                decision_id,
                rank_state_epoch.map(|value| value as i64),
                scope_type,
                scope_id,
                chrono::Utc::now().to_rfc3339(),
            ],
        )?;
        for (knowledge_id, revision_id) in &unique {
            connection.execute(
                "INSERT INTO canonical_memory_render_item(
                    operation_id,knowledge_id,revision_id
                 ) VALUES (?1,?2,?3)",
                rusqlite::params![operation_id, knowledge_id, revision_id],
            )?;
        }
        Ok(())
    })
}

fn empty_search_result(outcome: &SearchOutcome) -> InjectResult {
    InjectResult {
        operation_id: Some(outcome.operation_id.as_str().to_owned()),
        decision_id: outcome.decision_id.clone(),
        rank_state_epoch: outcome.rank_state_epoch,
        memory_scope: outcome.memory_scope.clone(),
        ..empty_result()
    }
}

// ── 图扩展（relation_participant 索引表）────────────────────────────────
//
// 用 relation_participant 表（有 target_id 索引），不用 JSON 解析。
// 1 跳：找与 seed 相连的 relation，返回非 seed 端实体。

fn graph_expand_fast(
    store: &Store,
    seed_ids: &[String],
    limit: usize,
    memory_scope: Option<&MemoryScope>,
) -> Result<Vec<InjectHit>> {
    if seed_ids.is_empty() {
        return Ok(vec![]);
    }

    let placeholders = seed_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let mut sql = format!(
        "SELECT DISTINCT ko.knowledge_id, ko.kind,
                COALESCE(json_extract(kr.payload_json,'$.value.name'),
                         json_extract(kr.payload_json,'$.value.claim_text'),'') AS title,
                substr(COALESCE(json_extract(kr.payload_json,'$.value.claim_text'),
                         json_extract(kr.payload_json,'$.value.summary'),''),1,300) AS summary
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         JOIN relation_participant rp ON rp.target_id = ko.knowledge_id
         JOIN knowledge_object relation_head
           ON relation_head.head_revision = rp.revision_id
          AND relation_head.state = 'active'
         WHERE ko.state = 'active'
           AND rp.revision_id IN (
             SELECT DISTINCT rp2.revision_id FROM relation_participant rp2
             WHERE rp2.target_id IN ({placeholders})
           )
           AND ko.knowledge_id NOT IN ({placeholders})
         "
    );
    if memory_scope.is_some() {
        sql.push_str(
            " AND NOT EXISTS (
                 SELECT 1 FROM canonical_memory_access_state target_memory
                 WHERE target_memory.knowledge_id=ko.knowledge_id
                   AND target_memory.scope_type=? AND target_memory.scope_id=?
                   AND target_memory.recall_status IN ('retired','dormant'))
               AND NOT EXISTS (
                 SELECT 1 FROM canonical_memory_access_state relation_memory
                 WHERE relation_memory.knowledge_id=relation_head.knowledge_id
                   AND relation_memory.scope_type=? AND relation_memory.scope_id=?
                   AND relation_memory.recall_status IN ('retired','dormant'))",
        );
    }
    sql.push_str(" ORDER BY ko.knowledge_id LIMIT ?");

    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    for id in seed_ids {
        params.push(Box::new(id.clone()));
    }
    for id in seed_ids {
        params.push(Box::new(id.clone()));
    }
    if let Some(scope) = memory_scope {
        for _ in 0..2 {
            params.push(Box::new(scope.scope_type.as_str()));
            params.push(Box::new(scope.scope_id.clone()));
        }
    }
    params.push(Box::new(limit as i64));

    let param_refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let mut statement = store.connection().prepare(&sql)?;
    let rows = statement.query_map(param_refs.as_slice(), |row| {
        Ok(InjectHit {
            knowledge_id: row.get(0)?,
            kind: row.get(1)?,
            title: row.get(2)?,
            summary: row.get(3)?,
            score: GRAPH_BASE_SCORE,
            direct_relevance: None,
            matched_terms: 0,
            from_graph: true,
            memory_kind: None,
            usability: None,
            match_routes: vec!["graph".into()],
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

// ── 到期复习（精确查询）──────────────────────────────────────────────

pub(crate) fn due_for_hits(
    store: &Store,
    hit_ids: &HashSet<String>,
    limit: usize,
) -> Result<Vec<DueItem>> {
    due_for_hits_with_scope(store, hit_ids, limit, None, chrono::Utc::now())
}

pub(crate) fn due_for_hits_scoped(
    store: &Store,
    hit_ids: &HashSet<String>,
    limit: usize,
    scope: &MemoryScope,
) -> Result<Vec<DueItem>> {
    due_for_hits_with_scope(store, hit_ids, limit, Some(scope), chrono::Utc::now())
}

pub(crate) fn due_for_hits_with_scope(
    store: &Store,
    hit_ids: &HashSet<String>,
    limit: usize,
    memory_scope: Option<&MemoryScope>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<DueItem>> {
    if hit_ids.is_empty() {
        return Ok(vec![]);
    }
    let scope = memory_scope
        .map(|scope| MemoryScope::new(scope.scope_type, &scope.scope_id))
        .transpose()?;
    let placeholders = hit_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let table = if scope.is_some() {
        "canonical_memory_review_state_v2"
    } else {
        "canonical_memory_state"
    };
    let mut sql = format!(
        "SELECT ms.knowledge_id, ms.due_at, ms.importance,
                COALESCE(json_extract(kr.payload_json,'$.value.name'),
                         json_extract(kr.payload_json,'$.value.claim_text'),'') AS title
         FROM {table} ms
         JOIN knowledge_object ko ON ko.knowledge_id = ms.knowledge_id AND ko.state = 'active'
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE 1=1
         "
    );
    if scope.is_some() {
        sql.push_str(
            " AND ms.scope_type = ? AND ms.scope_id = ? AND ms.review_status = 'scheduled'",
        );
    }
    sql.push_str(&format!(" AND ms.knowledge_id IN ({placeholders})"));

    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(scope) = &scope {
        params.push(Box::new(scope.scope_type.as_str()));
        params.push(Box::new(scope.scope_id.clone()));
    }
    for id in hit_ids {
        params.push(Box::new(id.clone()));
    }

    let param_refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let mut statement = store.connection().prepare(&sql)?;
    let rows = statement.query_map(param_refs.as_slice(), |row| {
        Ok((
            DueItem {
                knowledge_id: row.get(0)?,
                due_at: row.get(1)?,
                importance: row.get(2)?,
                title: row.get(3)?,
            },
            row.get::<_, String>(1)?,
        ))
    })?;
    let mut due = Vec::new();
    for row in rows {
        let (item, timestamp) = row?;
        let due_at = crate::memory_event::parse_event_time(&timestamp)?;
        if due_at <= now {
            due.push((item, due_at));
        }
    }
    // RFC3339 strings can use different fractional-second widths. Parse before
    // comparing so equality and nanosecond boundaries do not depend on spelling.
    due.sort_by(|(left, left_at), (right, right_at)| {
        left_at
            .cmp(right_at)
            .then_with(|| right.importance.total_cmp(&left.importance))
            .then_with(|| left.knowledge_id.cmp(&right.knowledge_id))
    });
    Ok(due.into_iter().take(limit).map(|(item, _)| item).collect())
}

// ── 格式化（按行截断）─────────────────────────────────────────────────

pub(crate) fn format_injection(
    hits: &[InjectHit],
    due: &[DueItem],
    max_chars: usize,
) -> (String, Vec<String>) {
    let prefix = "[GS Wiki 记忆 · 精准注入]";
    let due_block = if due.is_empty() {
        String::new()
    } else {
        let mut block =
            String::from("\n[到期复习] 如需复习，用 memory_review(quality=0..5, knowledge_id)：\n");
        for item in due {
            block.push_str(&format!(
                "- {}（到期 {}）\n",
                item.knowledge_id, item.due_at
            ));
        }
        block
    };

    let mut rendered = String::new();
    if !push_complete_block(&mut rendered, prefix, max_chars) {
        return (String::new(), vec![]);
    }
    let mut rendered_ids = Vec::new();
    let mut rendered_direct = 0usize;
    for hit in hits {
        let title = hit.title.replace(['\n', '\r'], " ");
        let summary: String = hit
            .summary
            .replace(['\n', '\r'], " ")
            .chars()
            .take(SUMMARY_CLIP_CHARS)
            .collect();
        let signal = if hit.from_graph {
            "图扩展·neighbor".to_owned()
        } else {
            let mut display_routes = hit.match_routes.clone();
            display_routes.sort_unstable();
            display_routes.dedup();
            let routes = if display_routes.is_empty() {
                String::new()
            } else {
                format!("·{}", display_routes.join("+"))
            };
            format!(
                "匹配·direct RRF {:.5}{routes}",
                hit.direct_relevance.unwrap_or(0.0)
            )
        };
        let block = format!(
            "- [{}] **{}** ({}) [{}]\n  {}",
            hit.kind, title, hit.knowledge_id, signal, summary
        );
        if !push_complete_block(&mut rendered, &block, max_chars) {
            break;
        }
        rendered_ids.push(hit.knowledge_id.clone());
        if !hit.from_graph {
            rendered_direct += 1;
        }
    }
    if rendered_direct == 0 {
        return (String::new(), vec![]);
    }
    if !due_block.is_empty() {
        push_complete_block(&mut rendered, due_block.trim(), max_chars);
    }
    (rendered, rendered_ids)
}

fn push_complete_block(rendered: &mut String, block: &str, max_chars: usize) -> bool {
    let separator = usize::from(!rendered.is_empty());
    let next_len = rendered.chars().count() + separator + block.chars().count();
    if next_len > max_chars {
        return false;
    }
    if separator == 1 {
        rendered.push('\n');
    }
    rendered.push_str(block);
    true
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

    fn make_request(prompt: &str) -> InjectRequest {
        InjectRequest {
            session_id: None,
            prompt: prompt.into(),
            max_chars: None,
            memory_limit: None,
            due_limit: None,
            allowlist: None,
            exclude: None,
            memory_scope: None,
        }
    }

    fn publish_assertion(store: &mut Store, text: &str) -> gswiki_domain::KnowledgeId {
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };

        let id = KnowledgeId::new();
        CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some(text.into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("inject-regression", "publish fixture", id.as_str()),
            )
            .unwrap();
        id
    }

    fn publish_concept(store: &mut Store, name: &str, summary: &str) -> gswiki_domain::KnowledgeId {
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{CanonicalPayload, KnowledgeId};

        let id = KnowledgeId::new();
        CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: summary.into(),
                },
                None,
                CommandControl::new("inject-regression", "publish concept", id.as_str()),
            )
            .unwrap();
        id
    }

    fn link_concepts(
        store: &mut Store,
        source: &gswiki_domain::KnowledgeId,
        target: &gswiki_domain::KnowledgeId,
    ) {
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ParticipantTarget,
            RelationPayload, RoleParticipant, ValidInterval,
        };

        CanonicalEngine::new(store)
            .publish(
                KnowledgeId::new(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Relation,
                    claim_text: None,
                    relation: Some(RelationPayload {
                        predicate_id: "depends_on".into(),
                        participants: vec![
                            RoleParticipant {
                                role_id: "source".into(),
                                ordinal: 0,
                                target: ParticipantTarget::Knowledge {
                                    id: source.clone(),
                                    basis_revision: None,
                                },
                            },
                            RoleParticipant {
                                role_id: "dependency".into(),
                                ordinal: 1,
                                target: ParticipantTarget::Knowledge {
                                    id: target.clone(),
                                    basis_revision: None,
                                },
                            },
                        ],
                        strength: None,
                        distribution: None,
                    }),
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new(
                    "inject-regression",
                    "link fixture",
                    &format!("link:{}:{}", source.as_str(), target.as_str()),
                ),
            )
            .unwrap();
    }

    // ── 边界 ──────────────────────────────────────────────────────────

    #[test]
    fn short_prompt_is_skipped() {
        let (_d, mut store) = make_store();
        let mut request = make_request("hi");
        request.memory_scope = Some(MemoryScope::harness("unused-without-search").unwrap());
        let result = inject(&mut store, request).unwrap();
        assert!(!result.should_inject);
        assert_eq!(result.decision_id, None);
        assert_eq!(result.rank_state_epoch, None);
        assert_eq!(result.memory_scope, None);
        assert!(result.rendered_ids.is_empty());
    }

    #[test]
    fn empty_prompt_is_skipped() {
        let (_d, mut store) = make_store();
        let result = inject(&mut store, make_request("   ")).unwrap();
        assert!(!result.should_inject);
    }

    #[test]
    fn oversized_prompt_is_rejected() {
        let (_d, mut store) = make_store();
        let long = "x".repeat(MAX_PROMPT_CHARS + 1);
        let result = inject(&mut store, make_request(&long));
        assert!(result.is_err());
    }

    #[test]
    fn oversized_allowlist_is_rejected() {
        let (_d, mut store) = make_store();
        let ids: Vec<String> = (0..MAX_ALLOWLIST + 1).map(|i| format!("k{i}")).collect();
        let mut req = make_request("测试查询足够长");
        req.allowlist = Some(ids);
        let result = inject(&mut store, req);
        assert!(result.is_err());
    }

    #[test]
    fn empty_allowlist_returns_empty() {
        let (_d, mut store) = make_store();
        let mut req = make_request("测试查询足够长");
        req.allowlist = Some(vec![]);
        let result = inject(&mut store, req).unwrap();
        assert!(!result.should_inject);
    }

    // ── 格式化 ────────────────────────────────────────────────────────

    #[test]
    fn format_truncates_at_line_boundary() {
        let hits = vec![
            InjectHit {
                knowledge_id: "k1".into(),
                kind: "assertion".into(),
                title: "第一行标题".into(),
                summary: "第一行摘要".into(),
                score: 0.9,
                direct_relevance: Some(0.9),
                matched_terms: 3,
                from_graph: false,
                memory_kind: None,
                usability: Some(0.9),
                match_routes: vec!["fts5".into()],
            },
            InjectHit {
                knowledge_id: "k2".into(),
                kind: "assertion".into(),
                title: "第二行标题".into(),
                summary: "第二行摘要".into(),
                score: 0.8,
                direct_relevance: Some(0.8),
                matched_terms: 2,
                from_graph: false,
                memory_kind: None,
                usability: Some(0.8),
                match_routes: vec!["fts5".into()],
            },
        ];
        let text = format_injection(&hits, &[], 100).0;
        assert!(text.contains("k1"));
        assert!(!text.contains("k2"), "should truncate k2: {text}");
    }

    #[test]
    fn format_respects_budget() {
        let hits = vec![InjectHit {
            knowledge_id: "k1".into(),
            kind: "assertion".into(),
            title: "很长的标题很长的标题很长的标题".into(),
            summary: "很长的摘要".repeat(50),
            score: 0.85,
            direct_relevance: Some(0.85),
            matched_terms: 3,
            from_graph: false,
            memory_kind: None,
            usability: Some(0.85),
            match_routes: vec!["fts5".into()],
        }];
        let due = vec![DueItem {
            knowledge_id: "k1".into(),
            title: "t".into(),
            due_at: "2026-01-01".into(),
            importance: 0.8,
        }];
        let text = format_injection(&hits, &due, 500).0;
        assert!(text.chars().count() <= 500);
        assert!(text.contains("到期复习"));
        let (empty, rendered_ids) = format_injection(&hits, &due, 200);
        assert!(
            empty.is_empty(),
            "an incomplete direct block must be silent"
        );
        assert!(rendered_ids.is_empty());
    }

    #[test]
    fn format_shows_source() {
        let hits = vec![InjectHit {
            knowledge_id: "k1".into(),
            kind: "concept".into(),
            title: "标题".into(),
            summary: "摘要".into(),
            score: 0.9,
            direct_relevance: None,
            matched_terms: 2,
            from_graph: true,
            memory_kind: None,
            usability: None,
            match_routes: vec!["graph".into()],
        }];
        let direct = InjectHit {
            knowledge_id: "k0".into(),
            kind: "assertion".into(),
            title: "直接命中".into(),
            summary: "直接摘要".into(),
            score: 0.9,
            direct_relevance: Some(0.9),
            matched_terms: 1,
            from_graph: false,
            memory_kind: None,
            usability: None,
            match_routes: vec!["fts5".into()],
        };
        let (text, rendered_ids) = format_injection(&[direct, hits[0].clone()], &[], 500);
        assert!(text.contains("图扩展"));
        assert_eq!(rendered_ids, ["k0", "k1"]);
        let (graph_only, rendered_ids) = format_injection(&hits, &[], 500);
        assert!(graph_only.is_empty());
        assert!(rendered_ids.is_empty());
    }

    #[test]
    fn format_sorts_display_routes_without_reordering_hits() {
        let make_hit = |id: &str| InjectHit {
            knowledge_id: id.into(),
            kind: "assertion".into(),
            title: format!("标题{id}"),
            summary: "摘要".into(),
            score: DIRECT_RRF_MIN,
            direct_relevance: Some(DIRECT_RRF_MIN),
            matched_terms: 3,
            from_graph: false,
            memory_kind: None,
            usability: None,
            match_routes: vec!["vector".into(), "fts5".into(), "exact".into()],
        };
        let hits = vec![make_hit("second"), make_hit("first")];
        let (text, rendered_ids) = format_injection(&hits, &[], 1000);
        assert!(text.contains("exact+fts5+vector"), "{text}");
        assert!(!text.contains("vector+fts5+exact"), "{text}");
        assert_eq!(rendered_ids, ["second", "first"]);
        assert_eq!(hits[0].match_routes, ["vector", "fts5", "exact"]);
        assert_eq!(
            format_injection(&hits, &[], 1000).0.as_bytes(),
            text.as_bytes()
        );
    }

    #[test]
    fn legacy_inject_json_defaults_new_fields() {
        let result: InjectResult = serde_json::from_value(serde_json::json!({
            "should_inject": false,
            "injection": "",
            "hits": [],
            "due": [],
            "candidates": 0,
            "graph_expanded": 0,
            "elapsed_ms": 0
        }))
        .unwrap();
        assert_eq!(result.decision_id, None);
        assert_eq!(result.rank_state_epoch, None);
        assert_eq!(result.memory_scope, None);
        assert!(result.rendered_ids.is_empty());
        let request: InjectRequest = serde_json::from_value(serde_json::json!({
            "prompt": "legacy"
        }))
        .unwrap();
        assert_eq!(request.memory_scope, None);
    }

    /// LIKE fallback when FTS returns empty (CJK edge cases)
    #[allow(dead_code)]
    fn like_fallback(store: &Store, terms: &[String], limit: usize) -> Result<Vec<InjectHit>> {
        if terms.is_empty() {
            return Ok(vec![]);
        }
        let conditions: Vec<String> = terms
            .iter()
            .map(|t| {
                let safe = t.replace(['\'', '%', '_'], "");
                format!("title LIKE '%{safe}%' OR summary LIKE '%{safe}%'")
            })
            .collect();
        let where_clause = conditions.join(" OR ");

        let sql = format!(
            "SELECT ko.knowledge_id, ko.kind,
                COALESCE(json_extract(kr.payload_json,'$.value.name'),
                         json_extract(kr.payload_json,'$.value.claim_text'),'') AS title,
                substr(COALESCE(json_extract(kr.payload_json,'$.value.claim_text'),
                         json_extract(kr.payload_json,'$.value.summary'),''),1,300) AS summary
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.state = 'active' AND ({where_clause})
         LIMIT ?1"
        );
        let mut statement = store.connection().prepare(&sql)?;
        let rows = statement.query_map([limit as i64], |row| {
            Ok(InjectHit {
                knowledge_id: row.get(0)?,
                kind: row.get(1)?,
                title: row.get(2)?,
                summary: row.get(3)?,
                score: 0.5,
                direct_relevance: None,
                matched_terms: terms.len() as u32,
                from_graph: false,
                memory_kind: None,
                usability: Some(0.5),
                match_routes: vec!["like".into()],
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    // ── 图扩展 ────────────────────────────────────────────────────────

    #[test]
    fn graph_expand_returns_empty_for_no_seed() {
        let (_d, store) = make_store();
        let result = graph_expand_fast(&store, &[], 5, None).unwrap();
        assert!(result.is_empty());
    }

    // ── 到期复习 ──────────────────────────────────────────────────────

    #[test]
    fn due_for_empty_hits_returns_empty() {
        let (_d, store) = make_store();
        let result = due_for_hits(&store, &HashSet::new(), 5).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn inject_due_includes_rfc3339_access_due_at() {
        let (_d, mut store) = make_store();
        use crate::{record_access, CanonicalEngine, CommandControl};
        use gswiki_domain::{CanonicalPayload, KnowledgeId};

        let id = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "DueReviewToken".into(),
                    aliases: vec![],
                    summary: "same-day review fixture".into(),
                },
                None,
                CommandControl::new("due-test", "publish", "due-review-token"),
            )
            .unwrap();
        record_access(&mut store, std::slice::from_ref(&id), "inject-test").unwrap();

        let result = inject(&mut store, make_request("DueReviewToken")).unwrap();
        assert!(
            result
                .due
                .iter()
                .any(|item| item.knowledge_id == id.as_str()),
            "RFC3339 due_at written by record_access must compare as due now, got {:?}",
            result.due
        );
    }

    #[test]
    fn private_now_honors_due_equality_and_a_future_nanosecond_transition() {
        let (_d, mut store) = make_store();
        let exact_id = publish_concept(&mut store, "Exact Due Now Token", "exact due fixture");
        let future_id = publish_concept(&mut store, "Future Due Next Token", "future due fixture");
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00.500000000Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let next_tick = now + chrono::Duration::nanoseconds(1);
        for (id, due_at) in [(&exact_id, now), (&future_id, next_tick)] {
            store
                .connection()
                .execute(
                    "INSERT INTO canonical_memory_state(
                        knowledge_id,due_at,importance,created_at,updated_at
                     ) VALUES (?1,?2,0.8,?2,?2)",
                    rusqlite::params![id.as_str(), due_at.to_rfc3339()],
                )
                .unwrap();
        }
        SearchService::new(&mut store).rebuild_index().unwrap();

        let exact_hits = HashSet::from([exact_id.as_str().to_owned()]);
        assert_eq!(
            due_for_hits_with_scope(&store, &exact_hits, 2, None, now)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            due_for_hits_with_scope(&store, &exact_hits, 2, None, next_tick)
                .unwrap()
                .len(),
            1,
            "a due item stays due after its boundary"
        );
        let future_hits = HashSet::from([future_id.as_str().to_owned()]);
        assert!(due_for_hits_with_scope(&store, &future_hits, 2, None, now)
            .unwrap()
            .is_empty());
        assert_eq!(
            due_for_hits_with_scope(&store, &future_hits, 2, None, next_tick)
                .unwrap()
                .len(),
            1,
            "a future item becomes due at its exact boundary"
        );

        let (before, before_audit) = inject_compute_with_embedder_at(
            &mut store,
            make_request("Future Due Next Token"),
            None,
            now,
        )
        .unwrap();
        assert!(before_audit.is_some());
        assert!(before.due.is_empty());
        let (after, after_audit) = inject_compute_with_embedder_at(
            &mut store,
            make_request("Future Due Next Token"),
            None,
            next_tick,
        )
        .unwrap();
        assert!(after_audit.is_some());
        assert!(after
            .due
            .iter()
            .any(|item| item.knowledge_id == future_id.as_str()));
    }

    // ── 集成测试（真实 DB）────────────────────────────────────────────

    #[test]
    fn different_queries_of_equal_length_stay_independent() {
        let (_d, mut store) = make_store();
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };

        for (id, text) in [
            (
                "kno_test_cache_a_001",
                "[test > cache] 苹果香蕉橘子 果园收成",
            ),
            (
                "kno_test_cache_b_001",
                "[test > cache] 订单异常处理 退款流程",
            ),
        ] {
            CanonicalEngine::new(&mut store)
                .publish(
                    KnowledgeId::from_value(id.to_string()).unwrap(),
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

        // Same character count, different words.
        let first = "苹果香蕉橘子";
        let second = "订单异常处理";
        assert_eq!(first.chars().count(), second.chars().count());

        let a = inject(&mut store, make_request(first)).unwrap();
        let b = inject(&mut store, make_request(second)).unwrap();

        let a_text = a.injection.clone();
        let b_text = b.injection.clone();
        assert!(
            a_text.contains("苹果") || a_text.contains("果园"),
            "first query should return its own memory: {a_text}"
        );
        assert!(
            b_text.contains("订单") || b_text.contains("退款"),
            "second query must not return the first query's memory: {b_text}"
        );
    }

    #[test]
    fn repeated_unscoped_compute_executes_search_and_returns_new_audits() {
        let (_d, mut store) = make_store();
        publish_assertion(&mut store, "重复计算 审计输出 条目。");
        let mut request = make_request("重复计算 审计输出");
        request.allowlist = Some(vec![]);
        SearchService::new(&mut store).rebuild_index().unwrap();

        let (first, first_audit) =
            inject_compute_with_embedder(&mut store, request.clone(), None).unwrap();
        let (second, second_audit) =
            inject_compute_with_embedder(&mut store, request, None).unwrap();
        assert!(first_audit.is_some());
        assert!(
            second_audit.is_some(),
            "an unscoped repeated empty result must still execute Search and emit its audit"
        );
        assert_eq!(first.decision_id, second.decision_id);
        assert!(second.hits.is_empty());
        assert!(second.injection.is_empty());
    }

    #[test]
    fn a_write_is_visible_on_the_next_lookup() {
        // "Learn, then recall" must show what was just learned on the very next request.
        let (_d, mut store) = make_store();
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };

        let before = inject(&mut store, make_request("退款流程 先确认原因")).unwrap();
        assert!(
            !before.injection.contains("必须先核对订单状态"),
            "the lesson must not be visible before it is recorded"
        );

        CanonicalEngine::new(&mut store)
            .publish(
                KnowledgeId::from_value("kno_cache_invalidate_001".to_string()).unwrap(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some("[test > invalidate] 退款流程 必须先核对订单状态".into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", "cache-invalidate-1"),
            )
            .unwrap();

        let after = inject(&mut store, make_request("退款流程 先确认原因")).unwrap();
        assert!(
            after.injection.contains("必须先核对订单状态"),
            "the next lookup must not hide what was just published: {:?}",
            after.hits
        );
    }

    #[test]
    fn integration_full_pipeline_with_real_data() {
        let (_d, mut store) = make_store();
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };

        let id1 = KnowledgeId::from_value("kno_test_inject_v4_001".to_string()).unwrap();
        CanonicalEngine::new(&mut store)
            .publish(
                id1.clone(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some("[test > inject] 用户偏好 输出规范 测试记忆 v4".into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", "inject-v4-1"),
            )
            .unwrap();

        let result = inject(&mut store, make_request("用户偏好 输出规范")).unwrap();
        assert!(result.should_inject, "should find test data");
        assert!(!result.hits.is_empty());
        assert!(result.elapsed_ms < 5000);
    }

    #[test]
    fn integration_allowlist_filters_correctly() {
        let (_d, mut store) = make_store();
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };

        let id1 = KnowledgeId::from_value("kno_test_allow_v4_001".to_string()).unwrap();
        let id2 = KnowledgeId::from_value("kno_test_allow_v4_002".to_string()).unwrap();
        for (id, text) in [(&id1, "用户偏好 测试一"), (&id2, "用户偏好 测试二")] {
            CanonicalEngine::new(&mut store)
                .publish(
                    id.clone(),
                    CanonicalPayload::Assertion(AssertionPayload {
                        form: AssertionForm::Claim,
                        claim_text: Some(format!("[test > allow] {text}")),
                        relation: None,
                        valid: ValidInterval::unknown(),
                    }),
                    None,
                    CommandControl::new("test", "publish", &format!("allow-v4-{id}")),
                )
                .unwrap();
        }

        let mut req = make_request("用户偏好 测试");
        req.allowlist = Some(vec!["kno_test_allow_v4_001".to_string()]);
        let result = inject(&mut store, req).unwrap();
        for hit in &result.hits {
            assert_eq!(hit.knowledge_id, "kno_test_allow_v4_001");
        }
    }

    #[test]
    fn integration_exclude_suppresses_recent_hits() {
        // 重复疲劳防护：同一会话里刚注入过的条目，下一轮必须被排除，
        // 让位给次优候选而不是无限重复第一名。
        let (_d, mut store) = make_store();
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };

        let id1 = KnowledgeId::from_value("kno_test_excl_v4_001".to_string()).unwrap();
        let id2 = KnowledgeId::from_value("kno_test_excl_v4_002".to_string()).unwrap();
        for (id, text) in [(&id1, "防重复测试 条目一"), (&id2, "防重复测试 条目二")]
        {
            CanonicalEngine::new(&mut store)
                .publish(
                    id.clone(),
                    CanonicalPayload::Assertion(AssertionPayload {
                        form: AssertionForm::Claim,
                        claim_text: Some(format!("[test > exclude] {text}")),
                        relation: None,
                        valid: ValidInterval::unknown(),
                    }),
                    None,
                    CommandControl::new("test", "publish", &format!("excl-v4-{id}")),
                )
                .unwrap();
        }

        // 不排除：两个都在候选里。
        let baseline = inject(&mut store, make_request("防重复测试 条目")).unwrap();
        let baseline_ids: Vec<&str> = baseline
            .hits
            .iter()
            .map(|h| h.knowledge_id.as_str())
            .collect();
        assert!(baseline_ids.contains(&"kno_test_excl_v4_001"));

        // 排除第一条：它必须消失，第二条补位。
        let mut req = make_request("防重复测试 条目");
        req.exclude = Some(vec!["kno_test_excl_v4_001".to_string()]);
        let result = inject(&mut store, req).unwrap();
        for hit in &result.hits {
            assert_ne!(hit.knowledge_id, "kno_test_excl_v4_001");
        }

        // 两条都排除：检索还在，但命中清空。
        let mut req = make_request("防重复测试 条目");
        req.exclude = Some(vec![
            "kno_test_excl_v4_001".to_string(),
            "kno_test_excl_v4_002".to_string(),
        ]);
        let result = inject(&mut store, req).unwrap();
        assert!(result.hits.is_empty());
    }

    #[test]
    fn low_information_commands_do_not_inject_unrelated_screenshot_memories() {
        let (_d, mut store) = make_store();
        publish_assertion(
            &mut store,
            "截图记录：好的，继续。Trae 卸载已完成；移动 OAuth 的 :5101 embedding 端口。",
        );
        publish_assertion(
            &mut store,
            "另一张截图记录移动 OAuth 与 embedding 端口状态。",
        );

        for prompt in ["完成P4", "完成 P4", "好的", "继续"] {
            let result = inject(&mut store, make_request(prompt)).unwrap();
            assert!(
                !result.should_inject,
                "{prompt:?} must stay silent instead of injecting {:?}",
                result.hits
            );
            assert!(result.injection.is_empty());
        }
    }

    #[test]
    fn p4_context_requires_direct_evidence_for_the_p4_anchor() {
        let (_d, mut store) = make_store();
        publish_assertion(&mut store, "项目交付状态：本周文档已归档，等待后续安排。");

        let result = inject(&mut store, make_request("完成P4 交付状态")).unwrap();
        assert!(
            !result.should_inject,
            "a direct hit on generic context must not stand in for P4: {:?}",
            result.hits
        );
    }

    #[test]
    fn direct_p4_and_gs_wiki_knowledge_can_still_inject() {
        let (_d, mut store) = make_store();
        publish_concept(&mut store, "P4", "GS Wiki 第四阶段验收标识。");
        publish_assertion(&mut store, "GS Wiki P4 的交付状态包括契约测试与检索验证。");

        let exact = inject(&mut store, make_request("P4")).unwrap();
        assert!(
            exact.should_inject,
            "an exact short identifier is informative"
        );
        let contextual = inject(&mut store, make_request("完成P4 GS Wiki")).unwrap();
        assert!(
            contextual.should_inject,
            "direct GS Wiki evidence that also contains P4 should be eligible"
        );
    }

    #[test]
    fn normal_multi_anchor_queries_still_inject() {
        for (prompt, text) in [
            (
                "用户偏好 输出规范",
                "用户偏好 输出规范：结论先行并列出验证。",
            ),
            (
                "退款流程 先确认原因",
                "退款流程 先确认原因，再核对订单状态。",
            ),
        ] {
            let (_d, mut store) = make_store();
            publish_assertion(&mut store, text);
            let result = inject(&mut store, make_request(prompt)).unwrap();
            assert!(result.should_inject, "{prompt:?} should remain useful");
        }
    }

    #[test]
    fn spaced_two_char_domain_keywords_are_informative_without_enabling_commands() {
        let query = "检索 索引 预热 路由";
        assert_eq!(query.chars().count(), 11);
        assert!(prompt_is_informative(query, query.chars().count()));
        for command in ["完成 这个 任务", "好的 继续 一下", "帮我 处理 这个"] {
            assert!(
                !prompt_is_informative(command, command.chars().count()),
                "{command:?} is a conversational command, not multi-keyword retrieval"
            );
        }

        let (_d, mut store) = make_store();
        publish_assertion(
            &mut store,
            "检索路由配置教训：启动时先确保索引预热，避免检索返回空结果。",
        );
        let result = inject(&mut store, make_request(query)).unwrap();
        assert!(
            result.should_inject,
            "multi-keyword retrieval should find its lesson: {result:?}"
        );

        let (_d2, mut partial_store) = make_store();
        publish_assertion(
            &mut partial_store,
            "检索配置笔记：这里只讨论检索与索引，不涉及其他主题。",
        );
        let partial = inject(&mut partial_store, make_request(query)).unwrap();
        assert!(
            !partial.should_inject,
            "matching only 2 of 4 bigram keywords must stay silent: {partial:?}"
        );
    }

    #[test]
    fn like_only_matches_do_not_trigger_auto_injection() {
        let (_d, mut store) = make_store();
        publish_concept(&mut store, "内存宫殿", "palace");

        let result = inject(&mut store, make_request("内存 请给出足够多的上下文")).unwrap();
        assert!(
            !result.should_inject,
            "LIKE is a manual-search fallback, not automatic-injection evidence: {:?}",
            result.hits
        );
    }

    #[test]
    fn graph_expansion_cannot_rescue_a_like_only_seed() {
        let (_d, mut store) = make_store();
        let seed = publish_concept(&mut store, "内存宫殿", "palace");
        let neighbour = publish_concept(&mut store, "宫殿索引", "index");
        link_concepts(&mut store, &seed, &neighbour);

        let result = inject(&mut store, make_request("内存 请给出足够多的上下文")).unwrap();
        assert!(!result.should_inject);
        assert_eq!(result.graph_expanded, 0);
        assert!(result.hits.is_empty());
    }

    #[test]
    fn graph_expansion_applies_exclude_to_neighbors() {
        let (_d, mut store) = make_store();
        let seed = publish_concept(&mut store, "GraphSeedUnique", "graph seed summary");
        let neighbour =
            publish_concept(&mut store, "GraphNeighborUnique", "graph neighbour summary");
        link_concepts(&mut store, &seed, &neighbour);

        let baseline = inject(&mut store, make_request("GraphSeedUnique")).unwrap();
        assert!(
            baseline
                .hits
                .iter()
                .any(|hit| hit.knowledge_id == neighbour.as_str()),
            "test premise: the neighbour is attached before exclusion"
        );
        let mut request = make_request("GraphSeedUnique");
        request.exclude = Some(vec![neighbour.as_str().to_owned()]);
        let result = inject(&mut store, request).unwrap();
        assert!(
            result
                .hits
                .iter()
                .all(|hit| hit.knowledge_id != neighbour.as_str()),
            "an excluded recent id must not return through graph expansion: {:?}",
            result.hits
        );
    }

    #[test]
    fn direct_gate_ignores_indirect_rrf_and_accepts_rank15_boundary() {
        let weak = InjectHit {
            knowledge_id: "weak".into(),
            kind: "assertion".into(),
            title: "weak direct plus strong indirect".into(),
            summary: String::new(),
            score: 0.5,
            direct_relevance: Some(1.0 / 77.0),
            matched_terms: 3,
            from_graph: false,
            memory_kind: None,
            usability: None,
            match_routes: vec!["fts5".into(), "like".into(), "graph".into()],
        };
        assert!(
            weak.score >= DIRECT_RRF_MIN,
            "total RRF is above the cutoff"
        );
        assert!(
            !eligible_for_injection(&weak, &[]),
            "LIKE/graph contributions must not lift a weak direct hit over the cutoff"
        );

        let boundary = InjectHit {
            knowledge_id: "boundary".into(),
            score: DIRECT_RRF_MIN,
            direct_relevance: Some(DIRECT_RRF_MIN),
            matched_terms: 1,
            match_routes: vec!["fts5".into()],
            ..weak
        };
        assert!(
            eligible_for_injection(&boundary, &[]),
            "FTS rank 15 contributes exactly 1/76 and must be accepted"
        );
    }

    #[test]
    fn identifier_matching_uses_ascii_token_boundaries() {
        let hit = InjectHit {
            knowledge_id: "identifier".into(),
            kind: "assertion".into(),
            title: "P4: 交付".into(),
            summary: String::new(),
            score: DIRECT_RRF_MIN,
            direct_relevance: Some(DIRECT_RRF_MIN),
            matched_terms: 1,
            from_graph: false,
            memory_kind: None,
            usability: None,
            match_routes: vec!["fts5".into()],
        };
        let identifiers = query_identifiers("完成P4");
        for title in ["P40 交付", "xP4 交付", "P4x 交付"] {
            let mut candidate = hit.clone();
            candidate.title = title.into();
            assert!(
                !eligible_for_injection(&candidate, &identifiers),
                "{title:?} must not satisfy the P4 identifier"
            );
        }
        for title in ["P4: 交付", "完成P4。"] {
            let mut candidate = hit.clone();
            candidate.title = title.into();
            assert!(eligible_for_injection(&candidate, &identifiers), "{title}");
        }
    }

    #[test]
    fn injection_preserves_search_order_and_exposes_raw_relevance() {
        let (_d, mut store) = make_store();
        let first = publish_assertion(&mut store, "顺序保持 验证条目 第一项。");
        let second = publish_assertion(&mut store, "顺序保持 验证条目 第二项。");
        crate::integrity::rebuild(&store).unwrap();
        let query = gswiki_domain::QuerySpec::for_text("顺序保持 验证条目", 10);
        let initial = SearchService::new(&mut store)
            .search(query.clone())
            .unwrap();
        assert_eq!(initial.slice.items.len(), 2);
        let initial_ids: Vec<String> = initial
            .slice
            .items
            .iter()
            .map(|item| item.knowledge_id.as_str().to_owned())
            .collect();
        assert!(initial_ids.contains(&first.as_str().to_owned()));
        assert!(initial_ids.contains(&second.as_str().to_owned()));

        // Make usability oppose the retained search order. The cached chain keeps the
        // relevance order stable, so an injection-side usability sort must reverse it.
        for (id, usability) in [(&initial_ids[0], 0.01), (&initial_ids[1], 0.99)] {
            let changed = store
                .connection()
                .execute(
                    "UPDATE canonical_claim_state SET usability=?1 WHERE knowledge_id=?2",
                    rusqlite::params![usability, id],
                )
                .unwrap();
            assert_eq!(changed, 1, "the assertion must have an integrity row");
        }
        let decorated = SearchService::new(&mut store).search(query).unwrap();
        let expected_ids: Vec<String> = decorated
            .slice
            .items
            .iter()
            .map(|item| item.knowledge_id.as_str().to_owned())
            .collect();
        assert_eq!(
            expected_ids, initial_ids,
            "test premise: cached order is stable"
        );

        let result = inject(&mut store, make_request("顺序保持 验证条目")).unwrap();
        let actual_ids: Vec<String> = result
            .hits
            .iter()
            .filter(|hit| !hit.from_graph)
            .map(|hit| hit.knowledge_id.clone())
            .collect();
        assert_eq!(actual_ids, expected_ids, "do not re-sort by usability");
        for hit in result.hits.iter().filter(|hit| !hit.from_graph) {
            let item = decorated
                .slice
                .items
                .iter()
                .find(|item| item.knowledge_id.as_str() == hit.knowledge_id)
                .unwrap();
            let item_json = serde_json::to_value(item).unwrap();
            let hit_json = serde_json::to_value(hit).unwrap();
            let relevance = item_json["relevance"]
                .as_f64()
                .expect("raw relevance is required");
            assert!((hit.score - relevance).abs() < 1e-12);
            assert_eq!(hit_json["match_routes"], item_json["match_routes"]);
            assert_eq!(hit_json["direct_relevance"], item_json["direct_relevance"]);
            assert_eq!(hit_json["usability"].as_f64(), item.usability);
            let direct_routes = item_json["match_routes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|route| matches!(route.as_str(), Some("exact" | "fts5" | "vector")))
                .count();
            assert_eq!(hit.matched_terms as usize, direct_routes);
        }
    }

    #[test]
    fn direct_format_labels_match_and_raw_rrf_not_usability() {
        let hits = vec![InjectHit {
            knowledge_id: "k1".into(),
            kind: "concept".into(),
            title: "标题".into(),
            summary: "摘要".into(),
            score: 1.0 / 76.0,
            direct_relevance: Some(1.0 / 76.0),
            matched_terms: 1,
            from_graph: false,
            memory_kind: None,
            usability: Some(0.99),
            match_routes: vec!["fts5".into()],
        }];
        let text = format_injection(&hits, &[], 500).0;
        assert!(text.contains("匹配"), "{text}");
        assert!(text.contains("direct RRF 0.01316"), "{text}");
        assert!(text.contains("fts5"), "{text}");
        assert!(!text.contains("0.99"), "usability is not relevance: {text}");
        assert!(!text.contains("检索·"), "{text}");
    }
}
