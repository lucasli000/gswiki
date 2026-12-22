//! [修改内容→影响范围→验证方式]
//! 精准记忆注入引擎 v4（第一性原理重构）：委托 SearchService，只做注入格式化。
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

use crate::{memory_kind, Result, SearchService, Store};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// ── 配置常量 ──────────────────────────────────────────────────────────

pub const DEFAULT_MAX_CHARS: usize = 1200;
pub const DEFAULT_MEMORY_LIMIT: usize = 3;
pub const DEFAULT_DUE_LIMIT: usize = 2;
pub const MIN_PROMPT_CHARS: usize = 2;
pub const MAX_PROMPT_CHARS: usize = 2000;
pub const SUMMARY_CLIP_CHARS: usize = 160;
pub const MAX_TERMS: usize = 6;
pub const MAX_ALLOWLIST: usize = 1000;
/// 图扩展基础分（略低于主检索最低分）
pub const GRAPH_BASE_SCORE: f64 = 0.35;

// ── 数据结构 ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectHit {
    pub knowledge_id: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub score: f64,
    pub matched_terms: u32,
    pub from_graph: bool,
    /// 记忆类型（semantic/episodic/procedural）
    pub memory_kind: Option<String>,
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
}

// ── 注入缓存（性能优化）────────────────────────────────────────────────
//
// 同一 prompt 在短时间内重复注入是浪费。缓存最近结果，TTL 5 分钟。
// 缓存 key = prompt + memory_limit + budget（哈希化）。

struct InjectCache {
    entries: Mutex<HashMap<String, (Instant, String)>>,
    ttl: Duration,
    max_size: usize,
}

impl InjectCache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl: Duration::from_secs(300), // 5 分钟
            max_size: 100,
        }
    }

    fn get(&self, key: &str) -> Option<String> {
        let entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((timestamp, value)) = entries.get(key) {
            if timestamp.elapsed() < self.ttl {
                return Some(value.clone());
            }
        }
        None
    }

    fn put(&self, key: String, value: String) {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        // 清理过期项
        entries.retain(|_, (timestamp, _)| timestamp.elapsed() < self.ttl);
        // 限制大小
        if entries.len() >= self.max_size {
            // 移除最老的
            if let Some(oldest_key) = entries
                .iter()
                .min_by_key(|(_, (timestamp, _))| *timestamp)
                .map(|(k, _)| k.clone())
            {
                entries.remove(&oldest_key);
            }
        }
        entries.insert(key, (Instant::now(), value));
    }

    #[allow(dead_code)]
    fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

// 全局缓存实例（进程内共享）
static INJECT_CACHE: std::sync::OnceLock<InjectCache> = std::sync::OnceLock::new();

fn get_cache() -> &'static InjectCache {
    INJECT_CACHE.get_or_init(InjectCache::new)
}

fn cache_key(
    store: &Store,
    request: &InjectRequest,
    memory_limit: usize,
    budget: usize,
    has_embedder: bool,
) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    // Everything that changes what a lookup returns must be part of the key:
    // the query, the budget, the due window, the allowlist, which store this is,
    // whether the semantic channel participates, and whether the content changed.
    // Missing any one of these returns another query's memories, or a version of
    // this one that no longer matches the store.
    request.prompt.trim().hash(&mut hasher);
    memory_limit.hash(&mut hasher);
    budget.hash(&mut hasher);
    request.due_limit.hash(&mut hasher);
    // Sorted and deduplicated: the same set in a different order is the same query.
    match &request.allowlist {
        Some(ids) => {
            let mut sorted: Vec<&str> = ids.iter().map(String::as_str).collect();
            sorted.sort_unstable();
            sorted.dedup();
            1u8.hash(&mut hasher);
            sorted.hash(&mut hasher);
        }
        None => 0u8.hash(&mut hasher),
    }
    // exclude 改变返回内容，必须进 key：否则排除前的缓存会被排除后的查询命中。
    match &request.exclude {
        Some(ids) => {
            let mut sorted: Vec<&str> = ids.iter().map(String::as_str).collect();
            sorted.sort_unstable();
            sorted.dedup();
            1u8.hash(&mut hasher);
            sorted.hash(&mut hasher);
        }
        None => 0u8.hash(&mut hasher),
    }
    store.root().hash(&mut hasher);
    has_embedder.hash(&mut hasher);
    crate::store::write_generation().hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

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
    let start = std::time::Instant::now();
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

    let max_chars = request.max_chars.unwrap_or(DEFAULT_MAX_CHARS);
    let memory_limit = request.memory_limit.unwrap_or(DEFAULT_MEMORY_LIMIT).min(20);
    let due_limit = request.due_limit.unwrap_or(DEFAULT_DUE_LIMIT).min(10);

    // 缓存命中检查。Key 由真正参与检索的取值算出，因此先解析预算再查缓存；
    // 少纳入任何一个字段都会把别的查询的结果返回给这一条。
    let cache_key_str = cache_key(store, &request, memory_limit, max_chars, embedder.is_some());
    if let Some(cached) = get_cache().get(&cache_key_str) {
        if let Ok(result) = serde_json::from_str::<InjectResult>(&cached) {
            return Ok((result, None));
        }
    }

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

    // 1. 委托 SearchService：FTS5 + BM25 + 六维评分
    //    不再自建 LIKE 检索和评分
    let spec = gswiki_domain::QuerySpec::for_text(prompt, (memory_limit * 4) as u32);
    let mut service = SearchService::new(store);
    if let Some(emb) = embedder {
        service = service.with_embedder(emb);
    }
    let (outcome, search_audit) = service.search_compute(spec)?;

    // 2. 转换为 InjectHit（保留 search 的评分）
    let mut candidates: Vec<InjectHit> = outcome
        .slice
        .items
        .iter()
        .map(|item| InjectHit {
            knowledge_id: item.knowledge_id.as_str().to_owned(),
            kind: format!("{:?}", item.kind).to_lowercase(),
            title: item.title.clone(),
            summary: item.summary.clone(),
            score: item.usability.unwrap_or(0.5),
            matched_terms: 0,
            from_graph: false,
            memory_kind: None,
        })
        .collect();

    // 3. 白名单过滤
    if let Some(allowed) = &allowlist {
        candidates.retain(|c| allowed.contains(&c.knowledge_id));
    }

    // 3.5 防重复：排除调用方声明的最近注入项。放在图扩展之前，
    // 被排除的条目既不能直接命中，也不作为扩展的种子。
    if let Some(excluded) = &request.exclude {
        if !excluded.is_empty() {
            let blocked: HashSet<&str> = excluded.iter().map(String::as_str).collect();
            candidates.retain(|c| !blocked.contains(c.knowledge_id.as_str()));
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
        let expanded = graph_expand_fast(store, &primary_ids, memory_limit)?;
        for mut hit in expanded {
            if seen.insert(hit.knowledge_id.clone()) {
                if let Some(allowed) = &allowlist {
                    if !allowed.contains(&hit.knowledge_id) {
                        continue;
                    }
                }
                hit.from_graph = true;
                candidates.push(hit);
                graph_expanded += 1;
            }
        }
    }

    // 5. 排序 + 截断
    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut hits: Vec<InjectHit> = candidates.into_iter().take(memory_limit).collect();

    if hits.is_empty() {
        return Ok((empty_result(), Some(search_audit)));
    }

    // 6. 到期复习（只取命中项内的）
    let hit_ids: HashSet<String> = hits.iter().map(|h| h.knowledge_id.clone()).collect();
    let due = due_for_hits(store, &hit_ids, due_limit)?;

    // 7. 标记记忆类型
    for hit in &mut hits {
        hit.memory_kind = memory_kind::get_kind(store, &hit.knowledge_id)
            .ok()
            .flatten()
            .map(|k| k.as_str().to_string());
    }

    // 8. 格式化（按行截断）
    let injection = format_injection(&hits, &due, max_chars);

    // 缓存完整结果（只缓存非空结果）
    if !injection.is_empty() {
        if let Ok(json) = serde_json::to_string(&InjectResult {
            should_inject: true,
            injection: injection.clone(),
            hits: hits.clone(),
            due: due.clone(),
            candidates: seen.len(),
            graph_expanded,
            elapsed_ms: 0,
        }) {
            get_cache().put(cache_key_str, json);
        }
    }

    Ok((
        InjectResult {
            should_inject: true,
            injection,
            hits,
            due,
            candidates: seen.len(),
            graph_expanded,
            elapsed_ms: start.elapsed().as_millis() as u64,
        },
        Some(search_audit),
    ))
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
    }
}

// ── 图扩展（relation_participant 索引表）────────────────────────────────
//
// 用 relation_participant 表（有 target_id 索引），不用 JSON 解析。
// 1 跳：找与 seed 相连的 relation，返回非 seed 端实体。

fn graph_expand_fast(store: &Store, seed_ids: &[String], limit: usize) -> Result<Vec<InjectHit>> {
    if seed_ids.is_empty() {
        return Ok(vec![]);
    }

    let placeholders = seed_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT DISTINCT ko.knowledge_id, ko.kind,
                COALESCE(json_extract(kr.payload_json,'$.value.name'),
                         json_extract(kr.payload_json,'$.value.claim_text'),'') AS title,
                substr(COALESCE(json_extract(kr.payload_json,'$.value.claim_text'),
                         json_extract(kr.payload_json,'$.value.summary'),''),1,300) AS summary
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.state = 'active'
           AND ko.knowledge_id IN (
             SELECT rp.target_id FROM relation_participant rp
             WHERE rp.target_id IS NOT NULL
               AND rp.revision_id IN (
                 SELECT DISTINCT rp2.revision_id FROM relation_participant rp2
                 WHERE rp2.target_id IN ({placeholders})
               )
               AND rp.target_id NOT IN ({placeholders})
           )
           AND ko.knowledge_id NOT IN ({placeholders})
         LIMIT ?"
    );

    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    for id in seed_ids {
        params.push(Box::new(id.clone()));
    }
    for id in seed_ids {
        params.push(Box::new(id.clone()));
    }
    for id in seed_ids {
        params.push(Box::new(id.clone()));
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
            matched_terms: 0,
            from_graph: true,
            memory_kind: None,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

// ── 到期复习（精确查询）──────────────────────────────────────────────

fn due_for_hits(store: &Store, hit_ids: &HashSet<String>, limit: usize) -> Result<Vec<DueItem>> {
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
         WHERE ms.due_at <= ?1
           AND ms.knowledge_id IN ({placeholders})
         ORDER BY ms.due_at, ms.importance DESC
         LIMIT ?"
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
        Ok(DueItem {
            knowledge_id: row.get(0)?,
            due_at: row.get(1)?,
            importance: row.get(2)?,
            title: row.get(3)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

// ── 格式化（按行截断）─────────────────────────────────────────────────

fn format_injection(hits: &[InjectHit], due: &[DueItem], max_chars: usize) -> String {
    let prefix = "[GS Wiki 记忆 · 精准注入]\n";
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

    let mut lines: Vec<String> = Vec::new();
    for hit in hits {
        let title = hit.title.replace(['\n', '\r'], " ");
        let summary: String = hit
            .summary
            .replace(['\n', '\r'], " ")
            .chars()
            .take(SUMMARY_CLIP_CHARS)
            .collect();
        let source = if hit.from_graph {
            "图扩展"
        } else {
            "检索"
        };
        lines.push(format!(
            "- [{}] **{}** ({}) [{}·{:.2}]\n  {}",
            hit.kind, title, hit.knowledge_id, source, hit.score, summary
        ));
    }
    let context = lines.join("\n");
    let budget = max_chars
        .saturating_sub(prefix.len() + due_block.len())
        .max(80);

    let mut truncated = String::new();
    let mut used = 0;
    for line in context.split('\n') {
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

    format!("{}{}{}", prefix, truncated, due_block)
        .trim_end()
        .to_owned()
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
            prompt: prompt.into(),
            max_chars: None,
            memory_limit: None,
            due_limit: None,
            allowlist: None,
            exclude: None,
        }
    }

    // ── 边界 ──────────────────────────────────────────────────────────

    #[test]
    fn short_prompt_is_skipped() {
        let (_d, mut store) = make_store();
        let result = inject(&mut store, make_request("hi")).unwrap();
        assert!(!result.should_inject);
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
                matched_terms: 3,
                from_graph: false,
                memory_kind: None,
            },
            InjectHit {
                knowledge_id: "k2".into(),
                kind: "assertion".into(),
                title: "第二行标题".into(),
                summary: "第二行摘要".into(),
                score: 0.8,
                matched_terms: 2,
                from_graph: false,
                memory_kind: None,
            },
        ];
        let text = format_injection(&hits, &[], 100);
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
            matched_terms: 3,
            from_graph: false,
            memory_kind: None,
        }];
        let due = vec![DueItem {
            knowledge_id: "k1".into(),
            title: "t".into(),
            due_at: "2026-01-01".into(),
            importance: 0.8,
        }];
        let text = format_injection(&hits, &due, 200);
        assert!(text.chars().count() <= 350);
        assert!(text.contains("到期复习"));
    }

    #[test]
    fn format_shows_source() {
        let hits = vec![InjectHit {
            knowledge_id: "k1".into(),
            kind: "concept".into(),
            title: "标题".into(),
            summary: "摘要".into(),
            score: 0.9,
            matched_terms: 2,
            from_graph: true,
            memory_kind: None,
        }];
        let text = format_injection(&hits, &[], 500);
        assert!(text.contains("图扩展"));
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
                matched_terms: terms.len() as u32,
                from_graph: false,
                memory_kind: None,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    // ── 图扩展 ────────────────────────────────────────────────────────

    #[test]
    fn graph_expand_returns_empty_for_no_seed() {
        let (_d, store) = make_store();
        let result = graph_expand_fast(&store, &[], 5).unwrap();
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

    // ── 集成测试（真实 DB）────────────────────────────────────────────

    #[test]
    fn cache_does_not_leak_across_queries_of_equal_length() {
        // The cache key used to be the prompt's character count, so two different
        // questions of the same length returned each other's memories.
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
    fn cache_key_distinguishes_every_input_that_changes_the_answer() {
        // The cache is process-global, so a key that omits an input serves one
        // query's memories to another. Each field below changes what comes back.
        let (_d, store) = make_store();
        let req = |prompt: &str,
                   memory_limit: Option<usize>,
                   max_chars: Option<usize>,
                   due_limit: Option<usize>,
                   allowlist: Option<Vec<String>>|
         -> InjectRequest {
            InjectRequest {
                prompt: prompt.to_owned(),
                memory_limit,
                max_chars,
                due_limit,
                allowlist,
                exclude: None,
            }
        };

        let base =
            |prompt: &str| cache_key(&store, &req(prompt, None, None, None, None), 3, 1200, false);

        // Different prompts, same length.
        assert_ne!(base("苹果香蕉橘子"), base("订单异常处理"));

        // Same prompt, different budgets and due windows.
        assert_ne!(
            cache_key(
                &store,
                &req("同样的问题", Some(3), Some(1200), None, None),
                3,
                1200,
                false
            ),
            cache_key(
                &store,
                &req("同样的问题", Some(4), Some(1200), None, None),
                4,
                1200,
                false
            )
        );
        assert_ne!(
            cache_key(
                &store,
                &req("同样的问题", None, None, None, None),
                3,
                1200,
                false
            ),
            cache_key(
                &store,
                &req("同样的问题", None, None, None, None),
                3,
                2400,
                false
            )
        );
        assert_ne!(
            cache_key(
                &store,
                &req("同样的问题", None, None, Some(1), None),
                3,
                1200,
                false
            ),
            cache_key(
                &store,
                &req("同样的问题", None, None, Some(2), None),
                3,
                1200,
                false
            )
        );

        // An allowlist changes the result set entirely.
        let restricted = cache_key(
            &store,
            &req("同样的问题", None, None, None, Some(vec!["kno_a".into()])),
            3,
            1200,
            false,
        );
        assert_ne!(
            base("同样的问题"),
            restricted,
            "with and without an allowlist"
        );
        assert_ne!(
            restricted,
            cache_key(
                &store,
                &req("同样的问题", None, None, None, Some(vec!["kno_b".into()])),
                3,
                1200,
                false
            )
        );

        // The same set in a different order is the same query.
        assert_eq!(
            cache_key(
                &store,
                &req(
                    "同样的问题",
                    None,
                    None,
                    None,
                    Some(vec!["kno_a".into(), "kno_b".into()])
                ),
                3,
                1200,
                false
            ),
            cache_key(
                &store,
                &req(
                    "同样的问题",
                    None,
                    None,
                    None,
                    Some(vec!["kno_b".into(), "kno_a".into()])
                ),
                3,
                1200,
                false
            ),
            "allowlist order must not change the identity of a query"
        );

        // The semantic channel changes the candidate set.
        assert_ne!(
            cache_key(
                &store,
                &req("同样的问题", None, None, None, None),
                3,
                1200,
                false
            ),
            cache_key(
                &store,
                &req("同样的问题", None, None, None, None),
                3,
                1200,
                true
            )
        );
    }

    #[test]
    fn a_write_invalidates_cached_lookups() {
        // "Learn, then recall" must show what was just learned. Without invalidation
        // the second lookup returns the pre-write result for the length of the TTL.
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
            "a cached lookup must not hide what was just published: {:?}",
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
}
