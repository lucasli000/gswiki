//! [修改内容→影响范围→验证方式]
//! M2 分池联想召回（Fact / Procedure / PolicyPref / Failure）+ 词法语义混合打分 +
//! 陈旧依赖硬过滤与校准三态弃权路由。纯函数词法打分不依赖外部 crate；向量打分复用
//! vector.rs 分池内存矩阵，无 embedder 或向量未 ready 时退化为纯词法，不写全局表、不驻留后台任务。
//! 由本文件离线 Mock 单测覆盖。

use crate::memory_event::MemoryScope;
use crate::vector::{pooled_semantic_scores, PoolVectorInput};
use crate::{EngineError, Result, Store};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Instant;

pub use crate::activation::{fit_calibration_profile, CalibrationProfile};

/// Four semantic pools recalled by associative recall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallPool {
    Fact,
    Procedure,
    PolicyPref,
    Failure,
}

/// All supported pools in canonical order.
pub const ALL: [RecallPool; 4] = RecallPool::ALL;

impl RecallPool {
    /// Canonical four pools.
    pub const ALL: [RecallPool; 4] = [Self::Fact, Self::Procedure, Self::PolicyPref, Self::Failure];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::Procedure => "procedure",
            Self::PolicyPref => "policy_pref",
            Self::Failure => "failure",
        }
    }
}

/// One candidate document loaded from a recall pool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolCandidate {
    pub knowledge_id: String,
    pub revision_id: String,
    pub title: String,
    pub body: String,
    pub kind: String,
}

/// Load active candidates belonging to exactly one pool.
pub fn load_pool_candidates(conn: &Connection, pool: RecallPool) -> Result<Vec<PoolCandidate>> {
    if pool == RecallPool::Fact {
        // Exact VectorIndex::collect_units admission: excludes bodiless concepts and
        // non-fact kinds by construction.
        return Ok(crate::vector::collect_units_on(conn)?
            .into_iter()
            .map(|unit| {
                let body = unit.text;
                let title: String = body.chars().take(80).collect();
                PoolCandidate {
                    knowledge_id: unit.knowledge_id.as_str().to_owned(),
                    revision_id: unit.revision_id.as_str().to_owned(),
                    title,
                    body,
                    kind: unit.unit_kind,
                }
            })
            .collect());
    }

    let kind_db = match pool {
        RecallPool::Fact => unreachable!(),
        RecallPool::Procedure => "procedure",
        RecallPool::PolicyPref => "policy",
        RecallPool::Failure => "failure_pattern",
    };
    let rows: Vec<(String, Option<String>, String)> = {
        let mut statement = conn.prepare(
            "SELECT ko.knowledge_id, ko.head_revision, kr.payload_json
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state='active' AND ko.kind=?1
             ORDER BY ko.knowledge_id ASC",
        )?;
        let mapped =
            statement.query_map([kind_db], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut out = Vec::with_capacity(rows.len());
    for (knowledge_id, revision_id, payload_json) in rows {
        let Some(revision_id) = revision_id else {
            continue;
        };
        let parsed: Value = serde_json::from_str(&payload_json)?;
        let value = parsed.get("value").unwrap_or(&parsed);
        let title = json_text(value, "title");
        let mut parts: Vec<String> = Vec::new();
        if !title.is_empty() {
            parts.push(title.clone());
        }
        match pool {
            RecallPool::Fact => unreachable!(),
            RecallPool::Procedure => {
                parts.extend(json_list(value, "trigger_signals", 12));
                parts.extend(json_list(value, "preconditions", 8));
                if let Some(steps) = value.get("steps").and_then(Value::as_array) {
                    for step in steps.iter().take(8) {
                        let name = json_text(step, "name");
                        let instruction = json_text(step, "instruction");
                        let line = if !name.is_empty() && !instruction.is_empty() {
                            format!("{name}: {instruction}")
                        } else if !instruction.is_empty() {
                            instruction
                        } else {
                            name
                        };
                        if !line.is_empty() {
                            parts.push(line);
                        }
                    }
                }
            }
            RecallPool::PolicyPref => {
                for field in ["condition", "statement"] {
                    let text = json_text(value, field);
                    if !text.is_empty() {
                        parts.push(text);
                    }
                }
            }
            RecallPool::Failure => {
                for field in [
                    "match_signature",
                    "precondition",
                    "bad_outcome",
                    "correction",
                ] {
                    let text = json_text(value, field);
                    if !text.is_empty() {
                        parts.push(text);
                    }
                }
            }
        }
        let body: String = parts.join("\n").chars().take(2000).collect();
        if body.trim().is_empty() {
            continue;
        }
        out.push(PoolCandidate {
            knowledge_id,
            revision_id,
            title,
            body,
            kind: kind_db.to_owned(),
        });
    }
    Ok(out)
}

fn json_text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned()
}

fn json_list(value: &Value, key: &str, max_items: usize) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(max_items)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
    )
}

fn push_token_chunk(chunk: &str, cjk: bool, out: &mut BTreeSet<String>) {
    if chunk.is_empty() {
        return;
    }
    if cjk {
        let chars: Vec<char> = chunk.chars().collect();
        if chars.len() == 1 {
            out.insert(chars[0].to_string());
        } else {
            for pair in chars.windows(2) {
                out.insert(pair.iter().collect::<String>());
            }
        }
    } else {
        let lower = chunk.to_lowercase();
        let len = lower.chars().count();
        let has_digit = lower.chars().any(|c| c.is_ascii_digit());
        if len >= 2 || has_digit {
            out.insert(lower);
        }
    }
}

/// Extract deterministic lexical tokens (ASCII words/numbers + CJK bigrams).
pub fn lexical_tokens(text: &str) -> Vec<String> {
    let mut tokens = BTreeSet::new();
    for run in text.split(|c: char| !c.is_alphanumeric()) {
        if run.is_empty() {
            continue;
        }
        let mut buf = String::new();
        let mut buf_cjk = false;
        for ch in run.chars() {
            let cjk = is_cjk_char(ch);
            if buf.is_empty() {
                buf_cjk = cjk;
                buf.push(ch);
            } else if cjk == buf_cjk {
                buf.push(ch);
            } else {
                push_token_chunk(&buf, buf_cjk, &mut tokens);
                buf.clear();
                buf_cjk = cjk;
                buf.push(ch);
            }
        }
        push_token_chunk(&buf, buf_cjk, &mut tokens);
    }
    tokens.into_iter().collect()
}

/// Weighted title/body lexical coverage in `[0.0, 1.0]`.
pub fn lexical_score(query: &str, candidate: &PoolCandidate) -> f64 {
    let tokens = lexical_tokens(query);
    if tokens.is_empty() {
        return 0.0;
    }
    let title_lower = candidate.title.to_lowercase();
    let body_lower = candidate.body.to_lowercase();
    let mut title_hits = 0_usize;
    let mut body_hits = 0_usize;
    for token in &tokens {
        if title_lower.contains(token.as_str()) {
            title_hits += 1;
        }
        if body_lower.contains(token.as_str()) {
            body_hits += 1;
        }
    }
    let n = tokens.len() as f64;
    0.6 * (title_hits as f64 / n) + 0.4 * (body_hits as f64 / n)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssocRecallRequest {
    pub query: String,
    pub pools: Vec<RecallPool>,
    pub limit: usize,
    pub scope: Option<MemoryScope>,
    pub include_stale: bool,
    pub min_score: f64,
    pub calibration: Option<CalibrationProfile>,
}

impl Default for AssocRecallRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            pools: vec![RecallPool::Fact],
            limit: 3,
            scope: None,
            include_stale: false,
            min_score: 0.15,
            calibration: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssocRecallItem {
    pub knowledge_id: String,
    pub revision_id: String,
    pub pool: RecallPool,
    pub kind: String,
    pub title: String,
    pub snippet: String,
    pub score: f64,
    pub lexical_score: f64,
    pub pointer_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbstainRoute {
    ProceedFast,
    AbstainToSlow,
    NoReliableHit,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssocRecallOutcome {
    pub route: AbstainRoute,
    pub calibrated: bool,
    pub decision_reason: String,
    pub mode: String,
    pub items: Vec<AssocRecallItem>,
    pub stale_filtered_count: u64,
    pub elapsed_us: u64,
    pub top_score: f64,
}

/// Pooled hybrid recall with stale-dependency hard filtering and three-way abstention.
pub fn recall_pooled(
    store: &Store,
    embedder: Option<&dyn crate::model::Embedder>,
    req: &AssocRecallRequest,
) -> Result<AssocRecallOutcome> {
    let started = Instant::now();
    let query = req.query.trim();
    if query.is_empty() {
        return Err(EngineError::InvalidData(
            "associative recall query must not be empty".into(),
        ));
    }
    let limit = req.limit.clamp(1, 8);
    let min_score = if req.min_score.is_finite() {
        req.min_score
    } else {
        0.15
    };
    let conn = store.connection();

    let mut seen_pools = HashSet::new();
    let mut pool_candidates: Vec<(RecallPool, Vec<PoolCandidate>)> = Vec::new();
    for &pool in &req.pools {
        if seen_pools.insert(pool) {
            pool_candidates.push((pool, load_pool_candidates(conn, pool)?));
        }
    }

    // Semantic channel requires an embedder and ready, model/dim-matching vector store.
    let mut semantic_maps: Option<Vec<HashMap<String, f64>>> = None;
    if let Some(emb) = embedder {
        let provider_model = emb.model().to_owned();
        let provider_dim = emb.dim();
        let usable = crate::vector::is_usable(store, Some((provider_model.clone(), provider_dim)))
            .unwrap_or(false);
        if usable {
            if let Ok(q_vec) = emb.embed_one(query) {
                if q_vec.len() == provider_dim && q_vec.iter().all(|v| v.is_finite()) {
                    let mut per_pool: Vec<HashMap<String, f64>> =
                        Vec::with_capacity(pool_candidates.len());
                    let mut all_ok = true;
                    for (pool, candidates) in &pool_candidates {
                        let inputs: Vec<PoolVectorInput<'_>> = candidates
                            .iter()
                            .map(|c| PoolVectorInput {
                                knowledge_id: c.knowledge_id.as_str(),
                                revision_id: c.revision_id.as_str(),
                                title: c.title.as_str(),
                                kind: c.kind.as_str(),
                                text: c.body.as_str(),
                            })
                            .collect();
                        match pooled_semantic_scores(
                            conn,
                            pool.as_str(),
                            &inputs,
                            &q_vec,
                            &provider_model,
                            provider_dim,
                            Some(emb),
                        ) {
                            Ok(map) => per_pool.push(map),
                            Err(_) => {
                                all_ok = false;
                                break;
                            }
                        }
                    }
                    if all_ok {
                        semantic_maps = Some(per_pool);
                    }
                }
            }
        }
    }

    // Uniform weights across all pools so merged scores stay comparable.
    let (mode, w_sem, w_lex) = if semantic_maps.is_some() {
        ("hybrid".to_owned(), 0.7_f64, 0.3_f64)
    } else {
        ("lexical_only".to_owned(), 0.0_f64, 1.0_f64)
    };

    struct Scored {
        pool: RecallPool,
        candidate: PoolCandidate,
        score: f64,
        lexical: f64,
    }

    let mut merged: Vec<Scored> = Vec::new();
    for (pool_idx, (pool, candidates)) in pool_candidates.into_iter().enumerate() {
        for candidate in candidates {
            let lexical = lexical_score(query, &candidate);
            let semantic = semantic_maps
                .as_ref()
                .and_then(|maps| maps[pool_idx].get(&candidate.knowledge_id).copied())
                .unwrap_or(0.0);
            let score = w_sem * semantic + w_lex * lexical;
            merged.push(Scored {
                pool,
                candidate,
                score,
                lexical,
            });
        }
    }

    // Scope-retired suppression (same neutral-when-missing semantics as search.rs).
    if let Some(scope) = &req.scope {
        let retired: HashSet<String> = {
            let mut stmt = conn.prepare(
                "SELECT knowledge_id FROM canonical_memory_access_state
                 WHERE scope_type=?1 AND scope_id=?2 AND recall_status='retired'",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![scope.scope_type.as_str(), scope.scope_id],
                |row| row.get::<_, String>(0),
            )?;
            rows.collect::<rusqlite::Result<HashSet<_>>>()?
        };
        if !retired.is_empty() {
            merged.retain(|item| !retired.contains(&item.candidate.knowledge_id));
        }
    }

    merged.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.candidate.knowledge_id.cmp(&b.candidate.knowledge_id))
            .then_with(|| a.pool.as_str().cmp(b.pool.as_str()))
    });

    // Hard stale-dependency filter BEFORE truncating to limit.
    let mut stale_filtered_count = 0_u64;
    if !req.include_stale && !merged.is_empty() {
        let ids: Vec<String> = merged
            .iter()
            .map(|item| item.candidate.knowledge_id.clone())
            .collect();
        let stale = crate::dependencies::list_stale_knowledge_ids(conn, &ids)?;
        if !stale.is_empty() {
            let before = merged.len();
            merged.retain(|item| !stale.contains(&item.candidate.knowledge_id));
            stale_filtered_count = (before - merged.len()) as u64;
        }
    }

    let top_score = merged.first().map(|item| item.score).unwrap_or(0.0);
    let mut items: Vec<AssocRecallItem> = merged
        .iter()
        .take(limit)
        .map(|item| AssocRecallItem {
            knowledge_id: item.candidate.knowledge_id.clone(),
            revision_id: item.candidate.revision_id.clone(),
            pool: item.pool,
            kind: item.candidate.kind.clone(),
            title: item.candidate.title.clone(),
            snippet: item.candidate.body.chars().take(180).collect(),
            score: item.score,
            lexical_score: item.lexical,
            pointer_only: false,
        })
        .collect();

    let mark_pointer_only = |items: &mut [AssocRecallItem]| {
        for item in items.iter_mut() {
            item.pointer_only = true;
            item.snippet.clear();
        }
    };

    let (route, calibrated, decision_reason): (AbstainRoute, bool, String) = if let Some(profile) =
        req.calibration
            .as_ref()
            .filter(|profile| profile.validate().is_ok())
    {
        // 校准样本不足30条时不宣称统计覆盖（calibrated=false），但仍遵守其不可自动放行阈值。
        let calibrated = profile.sample_count >= crate::activation::MIN_CALIBRATION_SAMPLES;
        if items.is_empty() {
            (
                AbstainRoute::NoReliableHit,
                calibrated,
                format!(
                    "无达到校准下限的可靠知识，已避免强行注入（无过滤后候选，theta_low={:.4}）",
                    profile.theta_low
                ),
            )
        } else if top_score >= profile.theta_high {
            (
                    AbstainRoute::ProceedFast,
                    calibrated,
                    format!(
                        "校准 profile 判定放行：top_score={top_score:.4} >= theta_high={:.4}（calibrated={calibrated}）",
                        profile.theta_high
                    ),
                )
        } else if top_score >= profile.theta_low {
            mark_pointer_only(&mut items);
            (
                    AbstainRoute::AbstainToSlow,
                    calibrated,
                    format!(
                        "分数处于校准不确定带（{:.4} <= top_score={top_score:.4} < theta_high={:.4}），仅返回指针交慢路径核验（calibrated={calibrated}）",
                        profile.theta_low, profile.theta_high
                    ),
                )
        } else {
            (
                    AbstainRoute::NoReliableHit,
                    calibrated,
                    format!(
                        "无达到校准下限的可靠知识，已避免强行注入（top_score={top_score:.4} < theta_low={:.4}）",
                        profile.theta_low
                    ),
                )
        }
    } else {
        let prefix = if req.calibration.is_some() {
            "校准 profile 校验未通过，改用保守默认规则"
        } else {
            "未提供校准 profile，按保守默认阈值规则（非统计校准）"
        };
        if items.is_empty() {
            (
                AbstainRoute::NoReliableHit,
                false,
                format!("{prefix}：无达到下限的可靠知识，已避免强行注入（无候选）"),
            )
        } else if top_score >= min_score {
            (
                AbstainRoute::ProceedFast,
                false,
                format!("{prefix}：top_score={top_score:.4} >= min_score={min_score:.4}"),
            )
        } else if top_score >= min_score * 0.5 && top_score > 0.0 {
            mark_pointer_only(&mut items);
            (
                    AbstainRoute::AbstainToSlow,
                    false,
                    format!(
                        "{prefix}：top_score={top_score:.4} 处于默认不确定带（[{:.4}, {min_score:.4})），仅返回指针",
                        min_score * 0.5
                    ),
                )
        } else {
            (
                AbstainRoute::NoReliableHit,
                false,
                format!("{prefix}：top_score={top_score:.4} 过低，已避免强行注入不可靠知识"),
            )
        }
    };

    if route == AbstainRoute::NoReliableHit {
        items.clear();
    }

    let elapsed_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
    Ok(AssocRecallOutcome {
        route,
        calibrated,
        decision_reason,
        mode,
        items,
        stale_filtered_count,
        elapsed_us,
        top_score,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::CommandControl;
    use crate::model::Embedder;
    use crate::vector::VectorIndex;
    use crate::CanonicalEngine;
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, ContentHash, FailurePatternPayload,
        KnowledgeId, OriginTrust, PolicyEnforcement, PolicyPayload, PolicyScopeKind, ProcedureMode,
        ProcedurePayload, ProcedureStep, ValidInterval,
    };

    const KW_VOCAB: [&str; 8] = [
        "数据库",
        "回滚",
        "连接池",
        "超时",
        "蛋糕",
        "烘焙",
        "支付",
        "红线",
    ];

    struct KeywordEmbedder {
        model_name: String,
        dim: usize,
    }

    impl KeywordEmbedder {
        fn new(model_name: &str, dim: usize) -> Self {
            Self {
                model_name: model_name.to_owned(),
                dim,
            }
        }

        fn vec_for(&self, text: &str) -> Vec<f32> {
            let mut v = vec![0.0_f32; self.dim];
            for (i, kw) in KW_VOCAB.iter().enumerate() {
                v[i] = text.matches(kw).count() as f32;
            }
            v
        }
    }

    impl crate::model::Embedder for KeywordEmbedder {
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|t| self.vec_for(t)).collect())
        }

        fn model(&self) -> &str {
            &self.model_name
        }

        fn dim(&self) -> usize {
            self.dim
        }
    }

    fn publish_payload(store: &mut Store, tag: &str, payload: CanonicalPayload) -> String {
        let receipt = CanonicalEngine::new(store)
            .publish_with_trust(
                KnowledgeId::new(),
                payload,
                None,
                CommandControl::new("assoc-test", "publish", tag),
                OriginTrust::HumanAsserted,
            )
            .unwrap();
        receipt.affected_objects[0].as_str().to_owned()
    }

    fn procedure_payload(title: &str, trigger: &str, step: &str) -> CanonicalPayload {
        CanonicalPayload::Procedure(ProcedurePayload {
            title: title.to_owned(),
            trigger_signals: vec![trigger.to_owned()],
            preconditions: vec!["已确认影响面".to_owned()],
            mode: ProcedureMode::WorkflowHint,
            steps: vec![ProcedureStep {
                name: "执行步骤".to_owned(),
                instruction: step.to_owned(),
                expected_state: None,
            }],
            param_schema: serde_json::json!({}),
            divergence_rules: vec![],
            verifier_ref: None,
            valid_env_hash: None,
        })
    }

    fn seed_fact_vectors(store: &Store, embedder: &KeywordEmbedder) {
        let conn = store.connection();
        for (k, v) in [
            ("vector_model", embedder.model().to_owned()),
            ("vector_dim", embedder.dim().to_string()),
            ("vector_state", "ready".to_owned()),
        ] {
            conn.execute(
                "INSERT INTO canonical_search_meta(key,value) VALUES (?1,?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                rusqlite::params![k, v],
            )
            .unwrap();
        }
        let index = VectorIndex::new(store);
        index.rebuild_units().unwrap();
        let rows: Vec<(String, String, String)> = conn
            .prepare("SELECT knowledge_id, revision_id, content_hash FROM canonical_vector_unit")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let units = index.collect_units().unwrap();
        for u in &units {
            let embedding = embedder.vec_for(&u.text);
            let hash: String = rows
                .iter()
                .find(|(k, _, _)| k == u.knowledge_id.as_str())
                .map(|(_, _, h)| h.clone())
                .unwrap();
            index
                .upsert_embedding(
                    &u.knowledge_id,
                    &u.revision_id,
                    &embedding,
                    &ContentHash::from_value(hash).unwrap(),
                    embedder.model(),
                )
                .unwrap();
        }
    }

    #[test]
    fn pools_are_isolated_and_fact_excludes_bodiless_shells() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();

        let shell_id = publish_payload(
            &mut store,
            "shell",
            CanonicalPayload::Concept {
                name: "空壳导航名词".into(),
                aliases: vec![],
                summary: String::new(),
            },
        );
        let fact_id = publish_payload(
            &mut store,
            "fact",
            CanonicalPayload::Concept {
                name: "连接池容量".into(),
                aliases: vec![],
                summary: "数据库连接池容量规划需要结合峰值并发与慢查询占比综合评估。".into(),
            },
        );
        let assertion_id = publish_payload(
            &mut store,
            "assertion",
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some("连接池耗尽会导致请求排队并引发级联超时现象。".into()),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
        );

        let mut proc_ids = Vec::new();
        for i in 0..2 {
            proc_ids.push(publish_payload(
                &mut store,
                &format!("proc-{i}"),
                procedure_payload(
                    &format!("数据库回滚流程{i}"),
                    "回滚失败触发告警",
                    "切回上一版本镜像并核对健康检查",
                ),
            ));
        }
        let mut policy_ids = Vec::new();
        for i in 0..2 {
            policy_ids.push(publish_payload(
                &mut store,
                &format!("policy-{i}"),
                CanonicalPayload::Policy(PolicyPayload {
                    title: format!("支付审批红线{i}"),
                    scope_kind: PolicyScopeKind::SafetyRedline,
                    condition: "涉及资金支付".into(),
                    statement: "未经人工确认不得执行扣款".into(),
                    rule_expr: None,
                    priority: 100,
                    enforcement: PolicyEnforcement::HardGate,
                }),
            ));
        }
        let mut fail_ids = Vec::new();
        for i in 0..2 {
            fail_ids.push(publish_payload(
                &mut store,
                &format!("fail-{i}"),
                CanonicalPayload::FailurePattern(FailurePatternPayload {
                    title: format!("数据库锁冲突模式{i}"),
                    match_signature: "database is locked".into(),
                    precondition: "并发写入同一行".into(),
                    bad_outcome: "写事务超时回滚".into(),
                    root_cause_class: Some("lock_contention".into()),
                    correction: "缩短事务并串行化写操作".into(),
                    severity: "high".into(),
                }),
            ));
        }

        assert_eq!(RecallPool::ALL.len(), 4);
        assert_eq!(ALL, RecallPool::ALL);
        assert_eq!(RecallPool::Fact.as_str(), "fact");
        assert_eq!(RecallPool::Procedure.as_str(), "procedure");
        assert_eq!(RecallPool::PolicyPref.as_str(), "policy_pref");
        assert_eq!(RecallPool::Failure.as_str(), "failure");

        let def = AssocRecallRequest::default();
        assert_eq!(def.pools, vec![RecallPool::Fact]);
        assert_eq!(def.limit, 3);
        assert!(!def.include_stale);
        assert!((def.min_score - 0.15).abs() < 1e-12);
        assert!(def.scope.is_none() && def.calibration.is_none());

        let partial: AssocRecallRequest =
            serde_json::from_str(r#"{"query":"rollback","limit":5}"#).unwrap();
        assert_eq!(partial.query, "rollback");
        assert_eq!(partial.limit, 5);
        assert_eq!(partial.pools, vec![RecallPool::Fact]);
        assert!(!partial.include_stale);
        assert!((partial.min_score - 0.15).abs() < 1e-12);
        let pool_wire = serde_json::to_string(&RecallPool::PolicyPref).unwrap();
        assert_eq!(pool_wire, "\"policy_pref\"");

        let facts = load_pool_candidates(store.connection(), RecallPool::Fact).unwrap();
        let fact_ids: Vec<&str> = facts.iter().map(|c| c.knowledge_id.as_str()).collect();
        assert!(fact_ids.contains(&fact_id.as_str()));
        assert!(fact_ids.contains(&assertion_id.as_str()));
        assert!(
            !fact_ids.contains(&shell_id.as_str()),
            "空壳 concept 不得进 Fact 池"
        );
        assert!(facts.iter().all(|c| !proc_ids.contains(&c.knowledge_id)
            && !policy_ids.contains(&c.knowledge_id)
            && !fail_ids.contains(&c.knowledge_id)));
        assert!(facts.iter().all(|c| c.title.chars().count() <= 80));

        let procs = load_pool_candidates(store.connection(), RecallPool::Procedure).unwrap();
        assert_eq!(procs.len(), 2);
        assert!(procs
            .iter()
            .all(|c| c.kind == "procedure" && proc_ids.contains(&c.knowledge_id)));
        assert!(procs.iter().all(|c| c.body.contains("切回上一版本镜像")
            && c.body.contains("回滚失败触发告警")
            && c.body.chars().count() <= 2000));

        let pols = load_pool_candidates(store.connection(), RecallPool::PolicyPref).unwrap();
        assert_eq!(pols.len(), 2);
        assert!(pols
            .iter()
            .all(|c| c.kind == "policy" && policy_ids.contains(&c.knowledge_id)));
        assert!(pols.iter().all(
            |c| c.body.contains("涉及资金支付") && c.body.contains("未经人工确认不得执行扣款")
        ));

        let fails = load_pool_candidates(store.connection(), RecallPool::Failure).unwrap();
        assert_eq!(fails.len(), 2);
        assert!(fails
            .iter()
            .all(|c| c.kind == "failure_pattern" && fail_ids.contains(&c.knowledge_id)));
        assert!(fails.iter().all(|c| c.body.contains("database is locked")
            && c.body.contains("写事务超时回滚")
            && c.body.contains("缩短事务并串行化写操作")));
    }

    #[test]
    fn lexical_tokens_and_scores_cover_cjk_bigrams_and_title_weight() {
        let toks = lexical_tokens("数据库 deploy x 42");
        assert!(toks.contains(&"数据".to_owned()));
        assert!(toks.contains(&"据库".to_owned()));
        assert!(toks.contains(&"deploy".to_owned()));
        assert!(toks.contains(&"42".to_owned()));
        assert!(!toks.contains(&"x".to_owned()), "单字母无数字 token 应过滤");

        let title_hit = PoolCandidate {
            knowledge_id: "a".into(),
            revision_id: "r".into(),
            title: "rollback procedure".into(),
            body: "deploy guide".into(),
            kind: "procedure".into(),
        };
        let body_hit = PoolCandidate {
            knowledge_id: "b".into(),
            revision_id: "r".into(),
            title: "deploy guide".into(),
            body: "how to rollback".into(),
            kind: "procedure".into(),
        };
        let s_title = lexical_score("rollback", &title_hit);
        let s_body = lexical_score("rollback", &body_hit);
        assert!(
            (s_title - 0.6).abs() < 1e-12,
            "title-only hit must weight 0.6, got {s_title}"
        );
        let body_only = PoolCandidate {
            body: "rollback only here".into(),
            ..body_hit.clone()
        };
        assert!((lexical_score("rollback", &body_only) - 0.4).abs() < 1e-12);
        assert!(s_title > s_body);
        assert!((lexical_score("蛋糕烘焙", &body_hit)).abs() < 1e-12);
        for s in [s_title, s_body, lexical_score("a", &title_hit)] {
            assert!(s.is_finite() && (0.0..=1.0).contains(&s));
        }
    }

    #[test]
    fn recall_pooled_validates_query_clamps_limit_and_isolates_pools() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        let mut ids = Vec::new();
        for i in 0..10 {
            ids.push(publish_payload(
                &mut store,
                &format!("limit-{i}"),
                procedure_payload("canaryrelease checklist", "canaryrelease", "verify canary"),
            ));
        }
        let _ = ids;
        let empty_req = AssocRecallRequest {
            query: "   ".into(),
            ..Default::default()
        };
        assert!(recall_pooled(&store, None, &empty_req).is_err());

        let req = AssocRecallRequest {
            query: "canaryrelease".into(),
            pools: vec![RecallPool::Procedure],
            limit: 50,
            min_score: 0.0,
            ..Default::default()
        };
        let out = recall_pooled(&store, None, &req).unwrap();
        assert_eq!(out.items.len(), 8, "limit must clamp to <= 8");
        assert!(out.items.iter().all(|i| i.kind == "procedure"));
        assert_eq!(out.mode, "lexical_only");

        let zero_limit = AssocRecallRequest {
            limit: 0,
            ..req.clone()
        };
        let out0 = recall_pooled(&store, None, &zero_limit).unwrap();
        assert_eq!(out0.items.len(), 1, "limit 0 must clamp to 1");
    }

    #[test]
    fn hybrid_and_lexical_modes_and_model_mismatch_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        let embedder = KeywordEmbedder::new("assoc-kw-model", 32);

        let db_id = publish_payload(
            &mut store,
            "concept-db",
            CanonicalPayload::Concept {
                name: "数据库连接池".into(),
                aliases: vec![],
                summary: "数据库连接池容量规划与超时治理原则，覆盖高并发事务场景。".into(),
            },
        );
        let cake_id = publish_payload(
            &mut store,
            "concept-cake",
            CanonicalPayload::Concept {
                name: "蛋糕烘焙".into(),
                aliases: vec![],
                summary: "蛋糕烘焙中烤箱温度与发酵时长的配比经验，风味松软香甜。".into(),
            },
        );
        seed_fact_vectors(&store, &embedder);

        let req = AssocRecallRequest {
            query: "数据库连接池".into(),
            pools: vec![RecallPool::Fact],
            limit: 3,
            min_score: 0.15,
            ..Default::default()
        };
        let hyb = recall_pooled(&store, Some(&embedder), &req).unwrap();
        assert_eq!(
            hyb.mode, "hybrid",
            "ready matching vectors must enable hybrid"
        );
        assert!(!hyb.items.is_empty());
        assert_eq!(hyb.items[0].knowledge_id, db_id, "{:?}", hyb.items);
        assert!(
            hyb.items[0].score
                > hyb
                    .items
                    .iter()
                    .find(|i| i.knowledge_id == cake_id)
                    .map_or(0.0, |i| i.score)
        );

        let lex = recall_pooled(&store, None, &req).unwrap();
        assert_eq!(lex.mode, "lexical_only");
        assert!(lex
            .items
            .iter()
            .all(|i| (i.score - i.lexical_score).abs() < 1e-12));

        let wrong_model = KeywordEmbedder::new("different-model", 32);
        let stale = recall_pooled(&store, Some(&wrong_model), &req).unwrap();
        assert_eq!(
            stale.mode, "lexical_only",
            "model mismatch must fall back to lexical"
        );

        crate::vector::mark_stale(&store).unwrap();
        let stale_flag = recall_pooled(&store, Some(&embedder), &req).unwrap();
        assert_eq!(
            stale_flag.mode, "lexical_only",
            "vector_state != ready must fall back to lexical"
        );
    }

    #[test]
    fn stale_dependencies_filtered_before_taking_top_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        let s1 = publish_payload(
            &mut store,
            "stale-1",
            procedure_payload(
                "rollback timeout full match",
                "rollback timeout",
                "handle rollback timeout",
            ),
        );
        let s2 = publish_payload(
            &mut store,
            "stale-2",
            procedure_payload(
                "rollback timeout playbook",
                "rollback timeout",
                "retry rollback timeout",
            ),
        );
        let fresh = publish_payload(
            &mut store,
            "fresh",
            procedure_payload("rollback canary", "rollback canary", "verify rollback"),
        );
        for (idx, kid) in [&s1, &s2].iter().enumerate() {
            store
                .connection()
                .execute(
                    "INSERT INTO cognitive_dependencies(knowledge_id,dependency_type,locator,expected_hash,is_stale,last_checked_at)
                     VALUES (?1,'file_sha256',?2,'hash-1',1,'2026-12-29T00:00:00Z')",
                    rusqlite::params![kid, format!("/tmp/dep-{idx}.rs")],
                )
                .unwrap();
        }

        let req = AssocRecallRequest {
            query: "rollback timeout".into(),
            pools: vec![RecallPool::Procedure],
            limit: 2,
            include_stale: false,
            min_score: 0.0,
            ..Default::default()
        };
        let filtered = recall_pooled(&store, None, &req).unwrap();
        assert_eq!(filtered.stale_filtered_count, 2, "{filtered:?}");
        assert_eq!(
            filtered.items.len(),
            1,
            "must backfill from beyond stale top slots"
        );
        assert_eq!(filtered.items[0].knowledge_id, fresh);

        let kept = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                include_stale: true,
                ..req
            },
        )
        .unwrap();
        assert_eq!(kept.stale_filtered_count, 0);
        assert_eq!(kept.items.len(), 2);
        assert!(kept
            .items
            .iter()
            .all(|i| i.knowledge_id == s1 || i.knowledge_id == s2));
    }

    #[test]
    fn three_way_routing_pointer_only_and_empty_items() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        publish_payload(
            &mut store,
            "route-proc",
            procedure_payload("rollback timeout", "deploy canary", "handle failure"),
        );
        let profile = CalibrationProfile {
            theta_high: 0.8,
            theta_low: 0.3,
            sample_count: 120,
            min_coverage_target: 0.5,
        };

        // Partial title hit (2/4 tokens) -> lexical ~0.5 in [theta_low, theta_high).
        let mid = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                query: "rollback timeout deploy canary".into(),
                pools: vec![RecallPool::Procedure],
                calibration: Some(profile.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(mid.route, AbstainRoute::AbstainToSlow, "{mid:?}");
        assert!(mid.calibrated);
        assert!(!mid.items.is_empty());
        assert!(mid
            .items
            .iter()
            .all(|i| i.pointer_only && i.snippet.is_empty()));

        // Below theta_low -> NoReliableHit with empty items.
        let low = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                query: "rollback unrelatedword1 unrelatedword2 unrelatedword3".into(),
                pools: vec![RecallPool::Procedure],
                calibration: Some(CalibrationProfile {
                    theta_high: 0.9,
                    theta_low: 0.45,
                    ..profile.clone()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(low.route, AbstainRoute::NoReliableHit, "{low:?}");
        assert!(low.items.is_empty());
        assert!(low.top_score > 0.0);
        assert!(low.decision_reason.contains("校准") || low.decision_reason.contains("避免"));

        // Full title match -> ProceedFast with snippet.
        let high = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                query: "rollback timeout".into(),
                pools: vec![RecallPool::Procedure],
                calibration: Some(profile),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(high.route, AbstainRoute::ProceedFast, "{high:?}");
        assert!(high
            .items
            .iter()
            .all(|i| !i.pointer_only && !i.snippet.is_empty() && i.snippet.chars().count() <= 180));

        // No calibration -> conservative default (calibrated=false, min_score=0.15).
        let uncal = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                query: "rollback timeout".into(),
                pools: vec![RecallPool::Procedure],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(uncal.route, AbstainRoute::ProceedFast);
        assert!(!uncal.calibrated);
        assert!(uncal.decision_reason.contains("默认") || uncal.decision_reason.contains("校准"));

        // Invalid calibration profile -> calibrated=false, conservative default rule.
        let invalid = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                query: "rollback timeout".into(),
                pools: vec![RecallPool::Procedure],
                calibration: Some(CalibrationProfile {
                    theta_high: f64::NAN,
                    theta_low: 0.1,
                    sample_count: 50,
                    min_coverage_target: 0.5,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!invalid.calibrated);
        assert!(serde_json::to_string(&high).is_ok());

        // Insufficient-sample conservative profile never auto-passes even at score 1.0.
        let tiny = fit_calibration_profile(&[(0.9, true); 5], 0.1, 0.5);
        let tiny_out = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                query: "rollback timeout".into(),
                pools: vec![RecallPool::Procedure],
                calibration: Some(tiny),
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(tiny_out.route, AbstainRoute::ProceedFast, "{tiny_out:?}");
        assert!(!tiny_out.calibrated);

        // Empty candidate pool -> NoReliableHit, never ProceedFast.
        let none_hit = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                query: "zzz_no_such_token_qqq".into(),
                pools: vec![RecallPool::Fact],
                calibration: Some(CalibrationProfile {
                    theta_high: 0.8,
                    theta_low: 0.3,
                    sample_count: 100,
                    min_coverage_target: 0.5,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(none_hit.route, AbstainRoute::NoReliableHit);
        assert!(none_hit.items.is_empty());
    }

    #[test]
    fn scope_retired_rows_suppress_only_for_matching_scope() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        let kid = publish_payload(
            &mut store,
            "scope-proc",
            procedure_payload("rollback timeout", "rollback timeout", "run rollback"),
        );
        let now = chrono::Utc::now().to_rfc3339();
        store.connection().execute(
            "INSERT INTO canonical_memory_access_state(knowledge_id,scope_type,scope_id,recall_status,created_at,updated_at)
             VALUES (?1,'agent','agent-a','retired',?2,?2)",
            rusqlite::params![kid, now],
        ).unwrap();

        let base = AssocRecallRequest {
            query: "rollback timeout".into(),
            pools: vec![RecallPool::Procedure],
            min_score: 0.0,
            ..Default::default()
        };
        let in_scope = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                scope: Some(MemoryScope::agent("agent-a").unwrap()),
                ..base.clone()
            },
        )
        .unwrap();
        assert!(in_scope.items.iter().all(|i| i.knowledge_id != kid));

        let other_scope = recall_pooled(
            &store,
            None,
            &AssocRecallRequest {
                scope: Some(MemoryScope::agent("agent-b").unwrap()),
                ..base
            },
        )
        .unwrap();
        assert!(other_scope.items.iter().any(|i| i.knowledge_id == kid));
    }

    /// Manual benchmark (offline Mock embedder):
    /// `cargo test -p gswiki-engine --lib assoc_recall::tests::bench_pooled_recall_latency -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_pooled_recall_latency() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        let embedder = KeywordEmbedder::new("bench-assoc-model", 32);

        for i in 0..60 {
            publish_payload(
                &mut store,
                &format!("bench-fact-{i}"),
                CanonicalPayload::Concept {
                    name: format!("数据库连接池主题 {i}"),
                    aliases: vec![],
                    summary: format!(
                        "第 {i} 条关于数据库连接池与超时治理的正文摘要，覆盖高并发容量规划。"
                    ),
                },
            );
            publish_payload(
                &mut store,
                &format!("bench-proc-{i}"),
                procedure_payload(
                    &format!("数据库回滚步骤流程 {i}"),
                    "数据库回滚超时触发",
                    "执行回滚脚本并校验连接池状态",
                ),
            );
            if i < 40 {
                publish_payload(
                    &mut store,
                    &format!("bench-pol-{i}"),
                    CanonicalPayload::Policy(PolicyPayload {
                        title: format!("支付红线规则 {i}"),
                        scope_kind: PolicyScopeKind::SafetyRedline,
                        condition: "支付金额超过阈值".into(),
                        statement: "必须人工审批不得自动支付".into(),
                        rule_expr: None,
                        priority: 100,
                        enforcement: PolicyEnforcement::HardGate,
                    }),
                );
                publish_payload(
                    &mut store,
                    &format!("bench-fail-{i}"),
                    CanonicalPayload::FailurePattern(FailurePatternPayload {
                        title: format!("数据库回滚失败模式 {i}"),
                        match_signature: "rollback timeout".into(),
                        precondition: "长事务占用连接池".into(),
                        bad_outcome: "事务回滚超时导致雪崩".into(),
                        root_cause_class: None,
                        correction: "分批回滚并释放连接".into(),
                        severity: "high".into(),
                    }),
                );
            }
        }
        seed_fact_vectors(&store, &embedder);

        let queries = ["数据库回滚", "连接池超时", "支付红线", "回滚失败"];
        let make_req = |q: &str| AssocRecallRequest {
            query: q.to_owned(),
            pools: RecallPool::ALL.to_vec(),
            limit: 8,
            min_score: 0.0,
            ..Default::default()
        };

        let cold_t0 = std::time::Instant::now();
        let cold_hyb = recall_pooled(&store, Some(&embedder), &make_req(queries[0])).unwrap();
        let cold_hyb_ms = cold_t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(cold_hyb.mode, "hybrid");

        let mut hyb_us = Vec::with_capacity(200);
        let mut lex_us = Vec::with_capacity(200);
        for i in 0..200 {
            let q = queries[i % queries.len()];
            let t0 = std::time::Instant::now();
            let out_h = recall_pooled(&store, Some(&embedder), &make_req(q)).unwrap();
            hyb_us.push(t0.elapsed().as_micros() as u64);
            assert_eq!(out_h.mode, "hybrid");

            let t1 = std::time::Instant::now();
            let out_l = recall_pooled(&store, None, &make_req(q)).unwrap();
            lex_us.push(t1.elapsed().as_micros() as u64);
            assert_eq!(out_l.mode, "lexical_only");
        }

        // Determinism check on warm cached matrices.
        let r1 = recall_pooled(&store, Some(&embedder), &make_req("数据库回滚")).unwrap();
        let r2 = recall_pooled(&store, Some(&embedder), &make_req("数据库回滚")).unwrap();
        assert_eq!(r1.items.len(), r2.items.len());
        for (a, b) in r1.items.iter().zip(r2.items.iter()) {
            assert_eq!(a.knowledge_id, b.knowledge_id);
            assert_eq!(a.score.to_bits(), b.score.to_bits());
        }

        fn summarize(v: &mut [u64]) -> (u64, u64, u64) {
            v.sort_unstable();
            let p50 = v[v.len() / 2];
            let p95 = v[(v.len() * 95) / 100];
            let mean = v.iter().sum::<u64>() / v.len() as u64;
            (p50, p95, mean)
        }
        let (h50, h95, hm) = summarize(&mut hyb_us);
        let (l50, l95, lm) = summarize(&mut lex_us);
        eprintln!("=== bench_pooled_recall_latency (200 candidates across 4 pools) ===");
        eprintln!("cold_hybrid_first_call_ms : {cold_hyb_ms:.3}");
        eprintln!("warm_hybrid_us  p50={h50} p95={h95} mean={hm}");
        eprintln!("warm_lexical_us p50={l50} p95={l95} mean={lm}");
    }
}
