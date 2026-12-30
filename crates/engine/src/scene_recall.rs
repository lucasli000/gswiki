//! [修改内容→影响范围→验证方式]
//! 场景感知四池校准召回（M2 四池与校准弃权接入日常注入链，桥显式 `scene_recall: true` 开启）。
//! 候选池按 `allowlist` 直接按 ID 分块加载（无白名单时有界加载 ≤3800 条），不再先向全库取 top-12
//! 再过滤；打分前完成 exclude / scoped retired-dormant / stale dependency 硬过滤；纯词法与向量
//! 混合两种模式分别使用 `fit_calibration_profile` 离线拟合的静态 profile 做三态弃权路由。
//! 只读计算（不持有全局状态句柄、不写库、不驻留后台任务）；`OnceLock` 仅缓存进程内不可变校准阈值。
//! 验证方式：本文件 `#[cfg(test)]` 单元测试 + `msp::` 测试 + clippy `-D warnings`。

use crate::activation::{fit_calibration_profile, MIN_CALIBRATION_SAMPLES};
use crate::assoc_recall::{
    lexical_score, lexical_tokens, AbstainRoute, CalibrationProfile, PoolCandidate, RecallPool,
};
use crate::dependencies::list_stale_knowledge_ids;
use crate::domain::{batch_domains, domains_from_text};
use crate::memory_event::{MemoryScope, MemoryScopeType};
use crate::memory_inject::{
    due_for_hits_with_scope, format_injection, prompt_is_informative, render_items_for_ids,
    InjectHit, InjectResult, MAX_ALLOWLIST, MAX_PROMPT_CHARS, MIN_PROMPT_CHARS, SUMMARY_CLIP_CHARS,
};
use crate::memory_kind::kinds_for;
use crate::model::Embedder;
use crate::vector::{is_usable, pooled_semantic_scores, PoolVectorInput};
use crate::{EngineError, Result, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneKind {
    CodingEdit,
    TradingExec,
    RiskConfigUi,
    MemoryOps,
    BrowserAutomation,
    General,
}

impl SceneKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CodingEdit => "coding_edit",
            Self::TradingExec => "trading_exec",
            Self::RiskConfigUi => "risk_config_ui",
            Self::MemoryOps => "memory_ops",
            Self::BrowserAutomation => "browser_automation",
            Self::General => "general",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SceneRecallOptions {
    pub prompt: String,
    pub max_chars: usize,
    pub memory_limit: usize,
    pub due_limit: usize,
    pub allowlist: Option<Vec<String>>,
    pub exclude: Option<Vec<String>>,
    pub memory_scope: Option<MemoryScope>,
    pub session_id: Option<String>,
    pub include_stale: bool,
}

impl Default for SceneRecallOptions {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            max_chars: 800,
            memory_limit: 3,
            due_limit: 0,
            allowlist: None,
            exclude: None,
            memory_scope: None,
            session_id: None,
            include_stale: false,
        }
    }
}

#[derive(Debug)]
pub struct SceneRecallOutcome {
    pub result: InjectResult,
    pub route: AbstainRoute,
    pub calibrated: bool,
    pub scene: SceneKind,
    pub decision_reason: String,
    pub top_score: f64,
    pub candidate_count: usize,
    pub mode: String,
}

// ── 场景路由 ──────────────────────────────────────────────────────────

/// “下…订单”（如“下风控订单”“下一笔港股订单”）窗口匹配，限制在同一句短距离内避免跨句误判。
fn contains_order_submission(lower: &str) -> bool {
    if lower.contains("下单")
        || lower.contains("下风控订单")
        || lower.contains("订单提交")
        || lower.contains("提交订单")
    {
        return true;
    }
    let chars: Vec<char> = lower.chars().collect();
    for (i, ch) in chars.iter().enumerate() {
        if *ch != '下' {
            continue;
        }
        let end = (i + 8).min(chars.len());
        let mut j = i + 1;
        while j + 1 < end {
            let c = chars[j];
            if c == '，' || c == '。' || c == '；' || c == ',' || c == ';' {
                break;
            }
            if c == '订' && chars[j + 1] == '单' {
                return true;
            }
            j += 1;
        }
    }
    false
}

/// 场景分类优先级：RiskConfigUi > TradingExec > CodingEdit > MemoryOps > BrowserAutomation > General。
pub fn classify_scene(query: &str) -> SceneKind {
    let lower = query.trim().to_lowercase();
    if lower.is_empty() {
        return SceneKind::General;
    }

    // 1. RiskConfigUi：条件树 / 界面画布 / 规则配置场景优先于下单。
    let direct_ui = [
        "条件树",
        "条件容器",
        "or 容器",
        "or容器",
        "画布",
        "节点连线",
        "riskconfig",
    ];
    if direct_ui.iter().any(|kw| lower.contains(kw)) {
        return SceneKind::RiskConfigUi;
    }
    let config_phrase = lower.contains("风控配置") || lower.contains("规则配置");
    let config_companion = [
        "截图",
        "界面",
        "条件",
        "因子配置",
        "edit-rule",
        "add-rule",
        "wf-",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    if (config_phrase && config_companion)
        || (lower.contains("截图") && (lower.contains("规则") || lower.contains("条件")))
    {
        return SceneKind::RiskConfigUi;
    }

    // 2. TradingExec：真实交易下单 / 委托 / 撤平仓执行。
    if contains_order_submission(&lower)
        || ["撤单", "平仓", "开仓", "委托"]
            .iter()
            .any(|kw| lower.contains(kw))
    {
        return SceneKind::TradingExec;
    }

    // 3. CodingEdit：代码 / 脚本 / 编辑修改（泛词“文件”需配合修改编辑类动词）。
    let coding_direct = [
        "代码",
        "脚本",
        "编辑",
        "修改文件",
        "修改 skill",
        "edit",
        "write",
        "read before edit",
        "rust",
        "cargo",
        "编译",
        "单元测试",
    ];
    if coding_direct.iter().any(|kw| lower.contains(kw)) {
        return SceneKind::CodingEdit;
    }
    if lower.contains("skill")
        && ["修改", "改", "edit", "write", "read"]
            .iter()
            .any(|kw| lower.contains(kw))
    {
        return SceneKind::CodingEdit;
    }
    if lower.contains("文件")
        && ["修改", "编辑", "代码", "脚本", "skill"]
            .iter()
            .any(|kw| lower.contains(kw))
    {
        return SceneKind::CodingEdit;
    }
    if lower.contains("报错")
        && [
            "编程",
            "程序",
            "代码",
            "脚本",
            "函数",
            "panic",
            "error",
            "栈",
            "异常栈",
            "命令行",
        ]
        .iter()
        .any(|kw| lower.contains(kw))
    {
        return SceneKind::CodingEdit;
    }

    // 4. MemoryOps：记忆宫殿 / 沉淀结算 / 注入 / SM2 复习（不含单独“记忆”以免“凭记忆改代码”误判）。
    if ["记忆宫殿", "沉淀", "记忆结算", "白名单注入", "sm2", "复习"]
        .iter()
        .any(|kw| lower.contains(kw))
    {
        return SceneKind::MemoryOps;
    }

    // 5. BrowserAutomation。
    if [
        "浏览器",
        "网页",
        "页面元素",
        "点击按钮",
        "octopus",
        "playwright",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return SceneKind::BrowserAutomation;
    }

    SceneKind::General
}

// ── 池归属与文本提取（纯函数）─────────────────────────────────────────

fn contains_xian_zai(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for (i, ch) in chars.iter().enumerate() {
        if *ch != '先' {
            continue;
        }
        let end = (i + 32).min(chars.len());
        for item in chars.iter().take(end).skip(i + 2) {
            if *item == '。' || *item == '；' || *item == '\n' {
                break;
            }
            if *item == '再' {
                return true;
            }
        }
    }
    false
}

/// 池归属映射：新三类 kind 直接映射；旧 topic/assertion/concept 按教训 > 偏好规则 > 流程步骤 > 事实判池。
fn classify_pool(ko_kind: &str, title: &str, body: &str, memory_kind: Option<&str>) -> RecallPool {
    match ko_kind {
        "procedure" => return RecallPool::Procedure,
        "policy" => return RecallPool::PolicyPref,
        "failure_pattern" => return RecallPool::Failure,
        _ => {}
    }
    let text = format!("{title}\n{body}");
    let lower = text.to_lowercase();
    if [
        "【坑",
        "【用户纠正",
        "[用户纠正",
        "教训",
        "根因",
        "踩坑",
        "误区",
        "bad_outcome",
        "坑",
    ]
    .iter()
    .any(|kw| text.contains(kw) || lower.contains(&kw.to_lowercase()))
    {
        return RecallPool::Failure;
    }
    if ["偏好", "红线", "禁止", "严禁", "必须", "优先", "规则"]
        .iter()
        .any(|kw| text.contains(kw))
    {
        return RecallPool::PolicyPref;
    }
    if memory_kind == Some("procedural")
        || ["步骤", "流程", "SOP", "domain: workflow"]
            .iter()
            .any(|kw| text.contains(kw) || lower.contains(&kw.to_lowercase()))
        || contains_xian_zai(&text)
    {
        return RecallPool::Procedure;
    }
    RecallPool::Fact
}

fn json_text<'a>(value: &'a Value, fallback: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .or_else(|| fallback.get(key).and_then(Value::as_str))
        .unwrap_or("")
        .trim()
}

fn push_json_field_text(value: &Value, fallback: &Value, key: &str, out: &mut Vec<String>) {
    let field = value.get(key).or_else(|| fallback.get(key));
    match field {
        Some(Value::String(s)) => {
            let t = s.trim();
            if !t.is_empty() {
                out.push(t.to_owned());
            }
        }
        Some(Value::Array(arr)) => {
            for item in arr.iter().take(12) {
                match item {
                    Value::String(s) if !s.trim().is_empty() => out.push(s.trim().to_owned()),
                    Value::Object(_) => {
                        let name = item
                            .get("name")
                            .or_else(|| item.get("title"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        let instr = item
                            .get("instruction")
                            .or_else(|| item.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if !name.is_empty() && !instr.is_empty() {
                            out.push(format!("{name}: {instr}"));
                        } else if !instr.is_empty() {
                            out.push(instr.to_owned());
                        } else if !name.is_empty() {
                            out.push(name.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn assertion_title(body: &str) -> String {
    let first = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let first_len = first.chars().count();
    if (6..=60).contains(&first_len) {
        first.to_owned()
    } else {
        body.chars().take(48).collect()
    }
}

/// 从 payload_json 提取 `(title, body)`；topic 读 `value.name/description`（缺 `value` 容错读顶层），
/// assertion 读 `claim_text/statement/summary/text`，新三类拼接结构化字段，原始正文保留在 `body`。
fn extract_title_body(ko_kind: &str, payload_json: &str) -> (String, String) {
    let parsed: Value = match serde_json::from_str(payload_json) {
        Ok(v) => v,
        Err(_) => return (String::new(), String::new()),
    };
    let value = parsed
        .get("value")
        .filter(|v| v.is_object())
        .unwrap_or(&parsed);
    match ko_kind {
        "topic" => {
            let description = json_text(value, &parsed, "description");
            let body_raw = if !description.is_empty() {
                description.to_owned()
            } else {
                let summary = json_text(value, &parsed, "summary");
                if !summary.is_empty() {
                    summary.to_owned()
                } else {
                    json_text(value, &parsed, "claim_text").to_owned()
                }
            };
            let name = json_text(value, &parsed, "name");
            let title = if !name.is_empty() {
                name.to_owned()
            } else {
                body_raw.chars().take(40).collect()
            };
            (title, body_raw)
        }
        "concept" => {
            let name = json_text(value, &parsed, "name");
            let summary = json_text(value, &parsed, "summary");
            let description = json_text(value, &parsed, "description");
            let body_raw = if !summary.is_empty() {
                summary
            } else {
                description
            };
            let body_raw = if body_raw.is_empty() {
                json_text(value, &parsed, "claim_text")
            } else {
                body_raw
            };
            let title = if !name.is_empty() {
                name.to_owned()
            } else {
                assertion_title(body_raw)
            };
            (title, body_raw.to_owned())
        }
        "procedure" => {
            let title_raw = json_text(value, &parsed, "title");
            let title_raw = if title_raw.is_empty() {
                json_text(value, &parsed, "name")
            } else {
                title_raw
            };
            let mut parts = Vec::new();
            if !title_raw.is_empty() {
                parts.push(title_raw.to_owned());
            }
            for key in [
                "trigger_signals",
                "preconditions",
                "steps",
                "condition",
                "description",
                "statement",
            ] {
                push_json_field_text(value, &parsed, key, &mut parts);
            }
            let body_raw = parts.join("\n");
            let title = if !title_raw.is_empty() {
                title_raw.to_owned()
            } else {
                body_raw.chars().take(40).collect()
            };
            (title, body_raw)
        }
        "policy" => {
            let title_raw = json_text(value, &parsed, "title");
            let title_raw = if title_raw.is_empty() {
                json_text(value, &parsed, "name")
            } else {
                title_raw
            };
            let mut parts = Vec::new();
            if !title_raw.is_empty() {
                parts.push(title_raw.to_owned());
            }
            for key in [
                "condition",
                "statement",
                "rule_expr",
                "trigger_signals",
                "description",
            ] {
                push_json_field_text(value, &parsed, key, &mut parts);
            }
            let body_raw = parts.join("\n");
            let title = if !title_raw.is_empty() {
                title_raw.to_owned()
            } else {
                body_raw.chars().take(40).collect()
            };
            (title, body_raw)
        }
        "failure_pattern" => {
            let title_raw = json_text(value, &parsed, "title");
            let title_raw = if title_raw.is_empty() {
                json_text(value, &parsed, "name")
            } else {
                title_raw
            };
            let mut parts = Vec::new();
            if !title_raw.is_empty() {
                parts.push(title_raw.to_owned());
            }
            for key in [
                "match_signature",
                "precondition",
                "bad_outcome",
                "correction",
                "root_cause_class",
                "statement",
                "description",
            ] {
                push_json_field_text(value, &parsed, key, &mut parts);
            }
            let body_raw = parts.join("\n");
            let title = if !title_raw.is_empty() {
                title_raw.to_owned()
            } else {
                body_raw.chars().take(40).collect()
            };
            (title, body_raw)
        }
        _ => {
            let body_raw = ["claim_text", "statement", "summary", "text", "description"]
                .iter()
                .map(|key| json_text(value, &parsed, key))
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .to_owned();
            let title_raw = json_text(value, &parsed, "title");
            let title = if !title_raw.is_empty() {
                title_raw.to_owned()
            } else {
                assertion_title(&body_raw)
            };
            (title, body_raw)
        }
    }
}

fn clean_summary_clip(body: &str) -> String {
    let trimmed = body.trim_start();
    let mut content = trimmed;
    if trimmed.starts_with("[context]") {
        if let Some(idx) = trimmed.find("\n\n") {
            content = trimmed[idx + 2..].trim_start();
        } else if let Some(idx) = trimmed.find("\r\n\r\n") {
            content = trimmed[idx + 4..].trim_start();
        }
    }
    let collapsed = content.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(SUMMARY_CLIP_CHARS).collect()
}

fn merge_domains(body: &str, canonical: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in canonical {
        let t = d.trim();
        if !t.is_empty() && !out.iter().any(|existing| existing == t) {
            out.push(t.to_owned());
        }
    }
    for line in body.lines().take(15) {
        let t = line.trim();
        let lower = t.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("domain:") {
            for token in rest.split([',', ';', '，', '、', ' ', '\t']) {
                let token = token.trim();
                if (2..=40).contains(&token.chars().count())
                    && token
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                    && !out.iter().any(|existing| existing == token)
                {
                    out.push(token.to_owned());
                }
            }
        }
    }
    for d in domains_from_text(body) {
        if !out.iter().any(|existing| existing == d) {
            out.push(d.to_owned());
        }
    }
    out
}

// ── 打分与场景亲和/防串（纯函数）─────────────────────────────────────

const GENERIC_QUERY_BIGRAMS: &[&str] = &[
    "哪些", "什么", "怎么", "怎样", "如何", "注意", "准备", "请问", "一下", "这个", "那个", "为啥",
    "是否", "有啥", "东西", "情况", "之前", "之后",
];

fn preferred_pools(scene: SceneKind) -> &'static [RecallPool] {
    match scene {
        SceneKind::CodingEdit => &[
            RecallPool::Procedure,
            RecallPool::PolicyPref,
            RecallPool::Failure,
        ],
        SceneKind::TradingExec => &[
            RecallPool::PolicyPref,
            RecallPool::Procedure,
            RecallPool::Failure,
        ],
        SceneKind::RiskConfigUi => &[
            RecallPool::Procedure,
            RecallPool::Failure,
            RecallPool::PolicyPref,
        ],
        SceneKind::MemoryOps => &[
            RecallPool::PolicyPref,
            RecallPool::Procedure,
            RecallPool::Failure,
        ],
        SceneKind::BrowserAutomation => &[RecallPool::Procedure, RecallPool::Failure],
        SceneKind::General => &[],
    }
}

fn is_ui_condition_tree_card(text_lower: &str) -> bool {
    [
        "条件树",
        "or 容器",
        "or容器",
        "条件容器",
        "画布",
        "节点连线",
        "容器节点",
    ]
    .iter()
    .any(|kw| text_lower.contains(kw))
}

fn has_real_order_exec(text_lower: &str) -> bool {
    [
        "下单",
        "撤单",
        "成交",
        "委托执行",
        "order",
        "提交订单",
        "平仓",
        "开仓",
    ]
    .iter()
    .any(|kw| text_lower.contains(kw))
}

fn has_engineering_words(text_lower: &str) -> bool {
    [
        "代码", "脚本", "文件", "edit", "skill", "命令", "终端", "rust", "cargo", "编译", "write",
    ]
    .iter()
    .any(|kw| text_lower.contains(kw))
}

fn is_pure_trade_biz_without_eng(text_lower: &str) -> bool {
    let trade_biz = [
        "风控",
        "交易",
        "下单",
        "撤单",
        "灰度",
        "券商",
        "审批流",
        "条件树",
        "期权",
    ]
    .iter()
    .any(|kw| text_lower.contains(kw));
    trade_biz && !has_engineering_words(text_lower)
}

fn is_pure_risk_order_without_memory(text_lower: &str) -> bool {
    let risk_or_order = ["条件树", "下单", "撤单", "风控规则", "交易执行", "委托"]
        .iter()
        .any(|kw| text_lower.contains(kw));
    let has_memory = ["记忆", "偏好", "沉淀"]
        .iter()
        .any(|kw| text_lower.contains(kw));
    risk_or_order && !has_memory
}

fn is_pure_order_without_ui_cfg(text_lower: &str) -> bool {
    let order_flow = ["下单", "撤单", "平仓", "开仓", "委托"]
        .iter()
        .any(|kw| text_lower.contains(kw));
    let has_ui_cfg = ["条件树", "规则配置", "因子配置", "riskconfig", "风控配置"]
        .iter()
        .any(|kw| text_lower.contains(kw));
    order_flow && !has_ui_cfg
}

/// 跨场景硬惩罚乘子（1.0 表示未触发跨场景惩罚）；触发时清空亲和加分。
fn cross_scene_factor(scene: SceneKind, text_lower: &str) -> (f64, bool) {
    match scene {
        SceneKind::TradingExec
            if is_ui_condition_tree_card(text_lower) && !has_real_order_exec(text_lower) =>
        {
            (0.12, true)
        }
        SceneKind::CodingEdit if is_pure_trade_biz_without_eng(text_lower) => (0.25, true),
        SceneKind::MemoryOps if is_pure_risk_order_without_memory(text_lower) => (0.2, true),
        SceneKind::RiskConfigUi if is_pure_order_without_ui_cfg(text_lower) => (0.3, true),
        _ => (1.0, false),
    }
}

struct ScoreBreakdown {
    score: f64,
    matched_terms: u32,
    cross_penalized: bool,
}

/// 统一打分公式：
/// - `lex = lexical_score(query, candidate)`；`lexical_base = clamp(0.8*lex + 0.2*content_cov, 0, 1)`；
/// - 基础分 `base`：lexical_only 时 `= lexical_base`；hybrid 时 `= clamp(0.6*semantic + 0.4*lexical_base, 0, 1)`；
/// - `factor = domain_factor * cross_scene_factor`（`domain_factor`：双方领域都明确且无交集时 0.85，否则 1.0）；
/// - `bonus`：未触发跨场景惩罚时 `= pool_bonus(命中偏好池 0.06) + domain_bonus(领域交集 0.10)`，触发跨场景惩罚时为 0；
/// - `score = clamp(base * factor + bonus, 0.0, 1.0)`。
fn score_loaded_candidate(
    query: &str,
    candidate: &PoolCandidate,
    pool: RecallPool,
    cand_domains: &[String],
    semantic: Option<f64>,
) -> ScoreBreakdown {
    let scene = classify_scene(query);
    let text_lower = format!("{}\n{}", candidate.title, candidate.body).to_lowercase();
    let lex = lexical_score(query, candidate).clamp(0.0, 1.0);

    let tokens = lexical_tokens(query);
    let content_tokens: Vec<&String> = tokens
        .iter()
        .filter(|t| !GENERIC_QUERY_BIGRAMS.contains(&t.as_str()))
        .collect();
    let title_lower = candidate.title.to_lowercase();
    let body_lower = candidate.body.to_lowercase();
    let mut matched = 0_usize;
    for t in &tokens {
        if title_lower.contains(t.as_str()) || body_lower.contains(t.as_str()) {
            matched += 1;
        }
    }
    let content_cov = if content_tokens.is_empty() {
        0.0
    } else {
        let hits = content_tokens
            .iter()
            .filter(|t| title_lower.contains(t.as_str()) || body_lower.contains(t.as_str()))
            .count();
        hits as f64 / content_tokens.len() as f64
    };
    let lexical_base = (0.8 * lex + 0.2 * content_cov).clamp(0.0, 1.0);
    let base = match semantic {
        Some(raw_sem) => (0.6 * raw_sem.clamp(0.0, 1.0) + 0.4 * lexical_base).clamp(0.0, 1.0),
        None => lexical_base,
    };

    let q_domains: Vec<String> = domains_from_text(query)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let domain_overlap = !q_domains.is_empty()
        && cand_domains
            .iter()
            .any(|d| q_domains.iter().any(|qd| qd == d));
    let domain_factor = if !q_domains.is_empty() && !cand_domains.is_empty() && !domain_overlap {
        0.85
    } else {
        1.0
    };

    let (cross_factor, cross_penalized) = cross_scene_factor(scene, &text_lower);
    let factor = domain_factor * cross_factor;
    let bonus = if cross_penalized {
        0.0
    } else {
        let pool_bonus = if preferred_pools(scene).contains(&pool) {
            0.06
        } else {
            0.0
        };
        let domain_bonus = if domain_overlap { 0.10 } else { 0.0 };
        pool_bonus + domain_bonus
    };
    let score = (base * factor + bonus).clamp(0.0, 1.0);
    ScoreBreakdown {
        score,
        matched_terms: u32::try_from(matched).unwrap_or(u32::MAX).max(1),
        cross_penalized,
    }
}

// ── 真实拟合的 Calibration Profile（样本由本文件真实打分函数生成）────────

// [拟合参数说明]
// 样本定义见 `CALIBRATION_PAIRS`（正负各 60 条均衡、含同词跨场景难分负样本），共 120 条。
// 生成方式与日期：2026-12-30 本机离线生成：
// - lexical 样本：`score_loaded_candidate(..., None)`（与 `compute_scene_recall(embedder=None)` 单候选
//   `top_score` 完全一致，由测试 `lexical_calibration_samples_recompute_consistently` 与
//   `db_lexical_scores_match_calibration_constants` 双重验证偏差 < 1e-6）；
// - hybrid 样本：本机 5101 `qwen3-embedding-0.6b`（dim=1024）embedder，样本正文发布到临时 Store 并经
//   `VectorIndex::refresh_with` 建向量后，调真实 `compute_scene_recall(Some(&emb), allowlist=[id])`
//   读取 `top_score` 写入常量（可用本文件 `#[ignore]` 测试离线重算复核，不在 CI 强制依赖 5101）。
const LEX_TARGET_RISK: f64 = 0.25;
const LEX_MIN_COVERAGE: f64 = 0.25;
const HYB_TARGET_RISK: f64 = 0.25;
const HYB_MIN_COVERAGE: f64 = 0.25;

const CALIBRATION_SAMPLES_LEXICAL: &[(f64, bool)] = &[
    (0.8236363636363637, true),
    (0.5800000000000001, true),
    (0.7294444444444445, true),
    (0.3933333333333333, true),
    (0.8781818181818184, true),
    (0.6314285714285715, true),
    (0.9000000000000001, true),
    (0.5298412698412698, true),
    (0.7773076923076924, true),
    (0.7163636363636364, true),
    (0.2644444444444445, true),
    (0.7, true),
    (0.8433333333333334, true),
    (0.8090909090909092, true),
    (0.7963636363636365, true),
    (1.0, true),
    (0.8127472527472529, true),
    (0.801818181818182, true),
    (0.6527272727272728, true),
    (0.9228571428571428, true),
    (0.7402197802197802, true),
    (0.801818181818182, true),
    (0.5090909090909091, true),
    (0.5236363636363637, true),
    (0.6163636363636364, true),
    (0.4457142857142858, true),
    (0.5236363636363637, true),
    (0.5800000000000001, true),
    (0.43090909090909096, true),
    (0.6371428571428572, true),
    (0.40087912087912086, true),
    (0.5653333333333334, true),
    (0.81, true),
    (0.5236363636363637, true),
    (0.6963636363636365, true),
    (0.935, true),
    (0.7636363636363638, true),
    (0.6490909090909092, true),
    (0.6, true),
    (0.5563636363636364, true),
    (0.4444444444444445, true),
    (0.4000000000000001, true),
    (0.8955555555555557, true),
    (0.40888888888888897, true),
    (0.30666666666666664, true),
    (0.7742857142857145, true),
    (0.6054545454545455, true),
    (0.6666666666666666, true),
    (0.7777777777777778, true),
    (1.0, true),
    (0.8600000000000001, true),
    (0.6666666666666666, true),
    (0.7742857142857145, true),
    (0.7266666666666666, true),
    (1.0, true),
    (0.5555555555555556, true),
    (0.7142857142857144, true),
    (1.0, true),
    (0.685, true),
    (0.685, true),
    (0.009384615384615384, false),
    (0.011127272727272729, false),
    (0.039999999999999994, false),
    (0.01090909090909091, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.06, false),
    (0.06, false),
    (0.0, false),
    (0.02272727272727273, false),
    (0.2509090909090909, false),
    (0.3788811188811189, false),
    (0.02857142857142857, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.4066666666666667, false),
    (0.021212121212121213, false),
    (0.31641025641025644, false),
    (0.10636363636363637, false),
    (0.06, false),
    (0.06, false),
    (0.06, false),
    (0.06, false),
    (0.1738888888888889, false),
    (0.06, false),
    (0.06, false),
    (0.04285714285714285, false),
    (0.13252747252747252, false),
    (0.06, false),
    (0.01854545454545455, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.0, false),
    (0.36069930069930073, false),
    (0.21944055944055946, false),
    (0.2536111111111111, false),
    (0.4236363636363637, false),
    (0.1782051282051282, false),
    (0.14285714285714285, false),
    (0.2727272727272727, false),
    (0.14285714285714285, false),
    (0.2781818181818182, false),
    (0.31714285714285717, false),
    (0.20505494505494504, false),
    (0.40888888888888897, false),
    (0.2781818181818182, false),
    (0.30666666666666664, false),
    (0.24285714285714285, false),
];
const CALIBRATION_SAMPLES_HYBRID: &[(f64, bool)] = &[
    (0.8993371789789391, true),
    (0.7533190802521048, true),
    (0.9040370304937322, true),
    (0.6591116248044719, true),
    (0.9362466409277332, true),
    (0.7539802633802419, true),
    (0.885725204959848, true),
    (0.7631040551304529, true),
    (0.9294567830076941, true),
    (0.9207932474694063, true),
    (0.564196477507459, true),
    (0.803251139036542, true),
    (0.9606660371261467, true),
    (0.9197166740339865, true),
    (0.9285310519271529, true),
    (1.0, true),
    (0.9107661919177404, true),
    (0.8117847055188467, true),
    (0.8180474830360696, true),
    (0.8767426442086026, true),
    (0.8917262450690931, true),
    (0.8210934547636863, true),
    (0.7193536142354802, true),
    (0.7598608431568612, true),
    (0.7397851434645581, true),
    (0.7307623317917116, true),
    (0.749925452059947, true),
    (0.7181777827092954, true),
    (0.7200916962514916, true),
    (0.7635823086716065, true),
    (0.6479431973099372, true),
    (0.7761754843538211, true),
    (0.8646274869879189, true),
    (0.6345581321308023, true),
    (0.8417097924031591, true),
    (0.9555058180955611, true),
    (0.8676931897189858, true),
    (0.6954095440345303, true),
    (0.6941040025842605, true),
    (0.7053308148924174, true),
    (0.5637637348261197, true),
    (0.6312328210759103, true),
    (0.9438442477455486, true),
    (0.6061536468807958, true),
    (0.6024282961512503, true),
    (0.8230227086726372, true),
    (0.7567378359182719, true),
    (0.7680183184261122, true),
    (0.8271746837689364, true),
    (1.0, true),
    (0.8866563231312687, true),
    (0.7543220810436262, true),
    (0.860647579530567, true),
    (0.8696302871674291, true),
    (0.9686287539784192, true),
    (0.6511460621127779, true),
    (0.7051117378070635, true),
    (0.9838361502703291, true),
    (0.7947803826112523, true),
    (0.7810788699157631, true),
    (0.04049200306782823, false),
    (0.04472968855875284, false),
    (0.05623757726880651, false),
    (0.03922468278864854, false),
    (0.050240219881347935, false),
    (0.0705439139781888, false),
    (0.05872927723717247, false),
    (0.30012770513968695, false),
    (0.289649290705996, false),
    (0.06058657397778718, false),
    (0.08313459319028965, false),
    (0.4917862731174313, false),
    (0.6067204864724622, false),
    (0.05767271970454886, false),
    (0.04211823003465489, false),
    (0.058313457054159794, false),
    (0.19028686992494837, false),
    (0.208112526629393, false),
    (0.22811397180238974, false),
    (0.042164948834620936, false),
    (0.05763860632090633, false),
    (0.49311700328025626, false),
    (0.08138432036563625, false),
    (0.5649269768598674, false),
    (0.3055303554371668, false),
    (0.25119672708599305, false),
    (0.29504361349097163, false),
    (0.2788522404362453, false),
    (0.2864539126543379, false),
    (0.354869777592475, false),
    (0.3167638369696489, false),
    (0.323970442838261, false),
    (0.12063017297257808, false),
    (0.3456724593440657, false),
    (0.33094775294683354, false),
    (0.0606867102029278, false),
    (0.04730431191139413, false),
    (0.14861048257040257, false),
    (0.19607753733062555, false),
    (0.25609133161825154, false),
    (0.10828224837087624, false),
    (0.2491764903679353, false),
    (0.15631952473237284, false),
    (0.12777728515719777, false),
    (0.1953147784661297, false),
    (0.5590270219911226, false),
    (0.3719735281046935, false),
    (0.45823210218066934, false),
    (0.5781903366607668, false),
    (0.4688238845779378, false),
    (0.395053054798495, false),
    (0.5386303734614946, false),
    (0.39146869554107566, false),
    (0.574095671715104, false),
    (0.5557816429904916, false),
    (0.39349910886026096, false),
    (0.5268223154526642, false),
    (0.45841726186042125, false),
    (0.419561525539128, false),
    (0.4993838419523339, false),
];

/// `(query, card_body, is_relevant)` 标注样本对（assertion 语义，title 由真实 `assertion_title` 派生）。
/// 生成脚本逻辑：`score_calibration_pair(case.0, case.1, semantic)` 逐对计算后按精确 f64 写回本常量上方数组。
#[cfg(test)]
const CALIBRATION_PAIRS: &[(&str, &str, bool)] = &[
    ("修改 skill 脚本文件前要注意 read edit 规则", "【规则】修改 skill 或配置脚本文件前必须先 read 再 edit/write，禁止凭记忆覆盖", true),
    ("修改 skill 文件注意啥", "【规则】修改 skill 或配置脚本文件前必须先 read 再 edit/write，禁止凭记忆覆盖", true),
    ("rust cargo 编译报错怎么排查", "Rust 编译报错处理步骤：先读 cargo check 首个 error 定位文件与行号，再修类型不匹配并重新编译", true),
    ("修改代码前要不要先看上下文", "【用户规则】修改任何代码文件前必须先读上下文与调用方，禁止只凭片段猜测直接 edit", true),
    ("单元测试失败修改代码规则", "单元测试失败时修改代码的规则：先复现失败断言并定位根因，再改实现而不是删断言，改完跑全量测试", true),
    ("脚本参数修改流程", "修改部署脚本参数的 SOP：先备份原脚本并 grep 所有引用处，再统一修改变量并做语法检查", true),
    ("编辑 rust 文件 borrow 报错", "Rust borrow 检查报错经验：编辑持有可变引用的代码块时缩短借用生命周期，避免跨 await 持有锁", true),
    ("write 覆盖文件前注意什么", "使用 write 覆盖已有文件前必须先 read 原文件并保留用户改动，禁止凭空重写整文件", true),
    ("准备给港股账户下风控订单，提交前核对哪些风险配置和因子规则", "港股交易下单规则：准备给港股账户下风控订单时，提交订单前必须核对风控额度、账户购买力、标的价格与因子规则", true),
    ("港股下单前要核对哪些风险", "港股下单前必须核对账户风险等级、保证金占用与单笔限额，确认风控通过再提交委托", true),
    ("撤单操作流程和注意事项", "订单撤单流程：先按委托编号查询订单状态，未成交部分才可撤单，撤单后核对回报状态", true),
    ("平仓和开仓委托检查清单", "交易执行开仓与平仓委托前检查清单：确认方向、数量、价格类型与可用仓位，避免超量下单", true),
    ("下单价格偏离怎么核对", "下单价格偏离核对步骤：先取按盘价与昨收基准价，计算偏离幅度是否超阈值，再决定是否提交订单", true),
    ("提交订单被拒单了怎么处理", "提交订单被拒单处理经验：先看柜台返回错误码与拒绝原因，核对资金或持仓再重试，禁止盲目连续下单", true),
    ("下订单前风险额度校验规则", "下订单前风险校验红线：单笔委托金额不得超过账户设定的风控额度上限，超额必须拦截", true),
    ("按需求单截图构造风控规则条件树", "【用户纠正】场景：按需求单截图构造风控规则条件树。误区：漏读 OR 容器节点把子组直接挂到 AND 下；做法：逐层核对容器父子关系与标记层级", true),
    ("风控规则条件树截图里 OR 容器怎么配", "【用户纠正】场景：按需求单截图构造风控规则条件树，第一层挂 OR 容器节点，禁止跳层折叠把子组当叶子，先展开条件容器核对语义", true),
    ("条件树画布节点连线怎么连", "风控配置界面条件树画布节点连线步骤：先选中条件容器，再拖拽连线到叶子因子节点，检查 AND/OR 连接词", true),
    ("riskconfig 因子配置枚举值填 label 还是 value", "【坑经验】riskconfig 因子配置误区：枚举型因子常量必须存 enum value 而非 label，否则条件树回显与计算异常", true),
    ("edit-rule cond 条件树 children 报错", "【坑经验】riskconfig edit-rule 提交条件树时报错根因：从 API 读回的 opCond.children 必须改回 opCond.cond 再提交", true),
    ("风控配置界面截图里规则怎么核对", "按界面截图核对风控配置规则：先看截图中的规则组与条件关系，再在 riskconfig 页面逐节点比对因子和阈值", true),
    ("条件容器嵌套层级怎么检查", "检查条件容器嵌套层级的 SOP：先画出等价布尔表达式，再核对每个条件树节点的父子包含关系", true),
    ("add-rule 新建规则界面条件怎么填", "add-rule 新建规则配置步骤：先选场景与规则组，再在条件树添加因子条件，最后 pre-view-rule 校验语法", true),
    ("记忆宫殿沉淀规则怎么把握", "记忆宫殿沉淀偏好：一条一事不超过 250 字并带可迁移规律，优先写用户纠正与踩坑教训，禁止流水账", true),
    ("记忆结算队列积压怎么处理", "记忆结算流程：侧车暂存队列积压超过阈值时启动 consolidation 合并去重，把 corroborated 条目提升入 Canonical", true),
    ("SM2 到期复习怎么安排", "SM2 复习规则：只对本轮命中且到期的记忆做 memory_review，按 quality 0..5 反馈调度下次复习间隔", true),
    ("白名单注入怎么避免串场景", "白名单注入规则：场景召回必须按场景与相关性过滤白名单记忆，禁止把无关规则硬塞进 prompt", true),
    ("记忆 capture 后如何沉淀", "记忆沉淀步骤：先用 memory_capture 记录观察， corroboration 达标后 memory_consolidate 结算，禁止直接改 Canonical", true),
    ("记忆宫殿偏好哪些条目该记", "记忆宫殿用户偏好：必须记录用户显式纠正、关键决策与可复用坑经验，临时性闲聊不要写入记忆", true),
    ("记忆复习接口 quality 参数", "记忆复习 SOP：调 memory_review 传 knowledge_id 与 quality 参数，按 SM2 算法更新到期时间", true),
    ("浏览器页面元素点击按钮怎么定位", "浏览器自动化点击按钮 SOP：先用 browser_snapshot 拿 aria-ref，优先语义定位再点击，避免脆弱 CSS 选择器", true),
    ("octopus 操作网页弹窗怎么处理", "octopus 浏览器网页弹窗处理经验：弹窗阻塞时先 browser_handle_dialog 或快照确认弹窗类型，再继续操作", true),
    ("playwright 网页表单填写流程", "Playwright 网页表单填写步骤：先等待输入框可见，fill 清空原值再输入，提交后校验网络响应", true),
    ("浏览器下拉框选不中怎么办", "【坑经验】浏览器下拉框点击无反应误区：自定义下拉需先点展开再选选项文本，直接 fill 不触发 Vue 状态更新", true),
    ("网页元素截图核对页面状态", "网页元素核对流程：操作后重新获取页面快照与截图，核对目标状态文案出现再判定步骤完成", true),
    ("playwright 页面元素超时根因", "【坑经验】playwright 等待页面元素超时的根因：元素在 iframe 或 shadow DOM 内，主页面选择器查不到，需切换 frame 定位", true),
    ("浏览器自动化会话失效怎么办", "浏览器自动化会话失效处理：先检查 session 是否过期，重新加载已保存 auth session 再导航目标网页", true),
    ("需要用户做决策时怎么提问", "【用户偏好】需要用户做决策时优先调 ask_user_question 弹窗给 2-4 个选项，推荐项放第一，开放问题再用纯文本", true),
    ("中英文混排要不要加空格", "【用户偏好】中英文混排时英文前后不加空格，保持紧凑排版，不遵循盘古之白惯例", true),
    ("研究报告默认输出什么形式", "研究报告默认简洁输出偏好：默认只输出结论与策略总结，完整长报告需用户明确指令", true),
    ("写操作前授权弹窗规则", "【用户规则】涉及凭据授权登录操作前必须显式请求用户确认，禁止读到 fix 提示就自动执行登录", true),
    ("任务结束要不要总结经验", "任务结束固定协议：每次任务完结后输出执行问题、用户纠错与可复用经验摘要，并询问是否写入经验层", true),
    ("补强知识文件前先做什么", "补强知识文件前先摸底系统现状：先扫描已有实现再决定补什么，避免堆通用内容与实际脱节", true),
    ("数据汇总怎么保证可追溯", "数据汇总交付规则：汇总表必须展开到明细底表并附链接，不能只给聚合数字，保证每条可回溯", true),
    ("标的简称有歧义怎么处理", "标的简称消歧规则：用户用简称或代码提标的时先确认主体全名、代码与市场再分析，禁止直接联想", true),
    ("read edit 修改顺序规则", "修改代码与规则文件顺序：必须先 read 读取原内容再 edit 修改，禁止跳过阅读直接写", true),
    ("浏览器点击按钮不踩坑方法", "浏览器自动化点击按钮防踩坑做法：先 snapshot 获取按钮 aria-ref 再 click，避免坐标盲点", true),
    ("用户决策弹窗提问偏好", "【用户偏好】用户做决策时的提问偏好：具体选项决策优先弹窗选择，开放问题再文本补充", true),
    ("任务结束经验总结回顾", "任务结束固定经验总结协议：收尾必须写执行问题、用户纠错和可复用经验回顾", true),
    ("港股下单风控额度核对", "港股下单风控规则：提交订单前必须核对账户风控额度与可用资金，超限禁止下单", true),
    ("修改代码文件先备份规则", "修改代码文件前的备份规则：先确认版本控制干净或留备份，再编辑保存改动", true),
    ("条件树 OR 与 AND 区别", "风控条件树逻辑说明：OR 条件容器表示任一子条件命中即满足，AND 容器要求同时满足", true),
    ("记忆沉淀字数限制", "记忆沉淀字数规则：每条沉淀记忆控制在一事一议两百五十字内，写清触发场景与规律", true),
    ("playwright 按钮点击等待", "playwright 点击按钮等待策略：先 wait_for_selector 等按钮可见可点击再 click，防竞态", true),
    ("octopus 浏览器会话超时", "octopus 浏览器会话超时处理：会话闲置过期后重新创建 session 并恢复登录态再继续点击", true),
    ("研究报告结论先行规则", "研究报告写作规则：结论与建议必须放在最前面，细节论证放后面，避免淹没重点", true),
    ("凭据文件权限红线", "凭据安全红线：token 与密钥文件权限必须为 600，禁止打印凭据值到日志或对话", true),
    ("港股期权拒单排查步骤", "港股期权拒单排查步骤：先查错误码，再核对价格偏离与保证金规则，最后确认交易时段", true),
    ("代码评审前自测要求", "提交代码评审前的自测规则：先跑通单元测试与 clippy 检查，确认无新增告警再提 MR", true),
    ("画布规则条件组展开", "规则配置画布操作：复杂条件组先展开条件容器逐层查看子节点，不要只看折叠摘要", true),
    ("准备给港股账户下风控订单，提交前核对哪些风险配置和因子规则", "【用户纠正】场景：按需求单截图构造风控规则条件树，OR 容器节点嵌套子组，禁止跳层折叠", false),
    ("准备给港股账户下风控订单，提交前核对哪些风险和规则", "【用户纠正】场景：按需求单截图构造风控规则条件树。误区：第一层挂 OR 容器节点，应先展开条件容器", false),
    ("港股账户下单前核对风控规则", "画布上配置风控规则条件容器与节点连线，截图转写时核对每个 OR 容器的层级", false),
    ("下风控订单提交前检查规则", "条件树界面里添加 OR 条件容器并连接因子节点，按截图核对规则表达式", false),
    ("风控规则条件树截图里 OR 容器怎么配", "港股下单委托执行步骤流程：先确认账户资金与标的，再提交订单并核对成交回报，撤单需查委托状态", false),
    ("按截图配置规则条件树", "交易下单执行 SOP：开盘前先检查隔夜委托与持仓风险敞口，盘中下单后立即查成交回报", false),
    ("riskconfig 条件容器界面操作", "平仓开仓委托下单流程：确认方向与手数后提交订单，撤单时核对剩余可撤数量", false),
    ("条件树 OR 容器父子关系核对", "记忆宫殿 SM2 复习排期规则：到期条目按 SM2 算法重排间隔，优先复习高重要度卡片", false),
    ("画布节点连线规则配置", "中英文混排不加空格的用户排版偏好说明，英文单词与中文直接相连", false),
    ("修改代码脚本文件前要注意什么", "交易风控规则：单笔下单金额不得超过账户净资产百分之五，超过风控红线必须拦截", false),
    ("修改代码里的风控阈值逻辑", "港股期权交易风控规则：卖出开仓前必须检查保证金占用率，超过警戒线禁止开仓委托", false),
    ("编辑脚本里的下单规则说明", "交易规则要求：收盘前十五分钟禁止新开仓，已有持仓只做平仓了结", false),
    ("修改记忆宫殿文件注意什么规则", "【坑经验】记忆宫殿沉淀踩坑：先写侧车再结算，不要直接修改 Canonical 表", false),
    ("记忆沉淀 SM2 复习规则", "按截图构造条件树并提交风控规则下单审批的条件节点配置规范", false),
    ("记忆宫殿沉淀规则", "港股账户下单委托执行与撤单操作流程步骤说明", false),
    ("白名单注入与记忆结算", "交易下单风控额度超限拦截规则与拒单处理", false),
    ("浏览器点击按钮元素定位", "港股账户下单前必须核对的风险额度与资金规则", false),
    ("浏览器网页表单填写", "记忆宫殿 SM2 复习排期与沉淀去重流程规则", false),
    ("octopus playwright 自动化", "风控规则条件树截图转写与容器嵌套说明", false),
    ("修改 rust 代码编译报错", "港股账户保证金风控规则与平仓线计算说明", false),
    ("cargo 单元测试失败排查", "风控配置界面条件树画布节点怎么连线", false),
    ("修改 skill 文件注意啥", "【规则】所有输出文档的文件命名规则必须统一，禁止修改已有目录结构", false),
    ("修改 skill 脚本文件前要注意 read edit 规则", "【规则】风控规则文档编写规范：所有风控条目必须编号归档，禁止口语化表述", false),
    ("准备给港股账户下风控订单，提交前核对哪些风险配置和因子规则", "风控规则研究：市场监察视角下旧规则迁移与风险因子分类汇总，重事前轻事后", false),
    ("准备给港股账户下风控订单，提交前核对哪些风险和规则", "【用户偏好】撰写研究报告时优先给结论，规则类附录用表格汇总，不要长篇大论", false),
    ("港股下单前要核对哪些风险", "客服话术风格要求：禁止甩锅监管，优先安抚用户情绪，合规表达", false),
    ("撤单操作流程和注意事项", "【坑经验】子代理 web_search 不可用的教训：委派检索前先确认工具权限", false),
    ("平仓和开仓委托检查清单", "设计方案文档交付规范：卡片与大按钮必须给尺寸参数，不能只写形容词", false),
    ("下单价格偏离怎么核对", "规则引擎迁移方案：按业务不变量归类规则，区分门禁基座与实时计算域", false),
    ("rust cargo 编译报错怎么排查", "【坑经验】riskconfig 灰度规则修改报错：灰度锁定时 edit-rule 死锁，先查 gray-task-list", false),
    ("修改代码前要不要先看上下文", "研究报告默认简洁输出规则：先给结论，完整报告需要用户明确指令", false),
    ("单元测试失败修改代码规则", "记忆宫殿任务结束协议：每次完结必须输出执行问题与用户纠错摘要", false),
    ("按需求单截图构造风控规则条件树", "港股账户下单委托风控检查规则：提交订单前核对额度与购买力", false),
    ("风控规则条件树截图里 OR 容器怎么配", "修改代码脚本前必须先 read 再 edit 的工程规则", false),
    ("riskconfig 因子配置枚举值填 label 还是 value", "【用户偏好】需要用户拍板时优先弹窗选择，少问开放问题", false),
    ("记忆宫殿沉淀规则怎么把握", "交易下单前核对风险因子与仓位规则清单", false),
    ("SM2 到期复习怎么安排", "下单委托成交后核对回报与持仓变动步骤", false),
    ("浏览器页面元素点击按钮怎么定位", "风控规则阈值调整审批流程与合规要求", false),
    ("playwright 网页表单填写流程", "记忆结算侧车队列提升 Canonical 的规则说明", false),
    ("需要用户做决策时怎么提问", "数据库连接池容量规划与慢查询治理技术方案", false),
    ("中英文混排要不要加空格", "订单簿盘口 LOB 深度与买卖价差做市策略研究", false),
    ("研究报告默认输出什么形式", "单元测试覆盖率门禁与 CI 流水线构建配置说明", false),
    ("写操作前授权弹窗规则", "蛋糕烘焙烤箱温度与发酵时长配比经验分享", false),
    ("补强知识文件前先做什么", "港股期权 OTP-C 持续交易时段竞价限价盘撮合规则", false),
    ("数据汇总怎么保证可追溯", "Rust 所有权与借用检查器生命周期标注示例代码", false),
    ("修改代码脚本文件前要注意什么", "修改风控后台脚本文档注意事项：说明文案要准确，禁止夸大规则拦截效果", false),
    ("修改代码脚本文件前要注意什么", "代码审查会议记录模板：记录修改人、评审人与遗留问题，不涉及操作规则", false),
    ("rust cargo 编译报错怎么排查", "Cargo 包发布流程与 crates.io 版本号命名规范说明，未涉及编译错误定位", false),
    ("单元测试失败修改代码规则", "单元测试覆盖率统计报表生成规则：按模块汇总行覆盖率与分支覆盖率百分比", false),
    ("准备给港股账户下风控订单，提交前核对哪些风险配置和因子规则", "风控因子字典字段命名规范：因子英文名采用驼峰命名并附中文描述", false),
    ("按需求单截图构造风控规则条件树", "需求单审批流状态说明：草稿、审批中、已发布状态流转图与字段含义", false),
    ("riskconfig 因子配置枚举值填 label 还是 value", "riskconfig 系统菜单权限与角色分配说明，不涉及因子取值配置", false),
    ("edit-rule cond 条件树 children 报错", "JSON 数据结构嵌套说明：children 数组与兄弟节点字段通用文档", false),
    ("记忆宫殿沉淀规则怎么把握", "记忆宫殿软件界面布局介绍：左侧导航树与右侧卡片区功能分区说明", false),
    ("SM2 到期复习怎么安排", "SM2 算法论文公式推导笔记：EF 因子与间隔天数数学定义，非复习操作规则", false),
    ("浏览器页面元素点击按钮怎么定位", "浏览器渲染原理笔记：DOM 树构建与 CSSOM 样式计算流程概述", false),
    ("octopus 操作网页弹窗怎么处理", "网页弹窗广告拦截插件原理介绍，不涉及自动化弹窗处理方法", false),
    ("研究报告默认输出什么形式", "研究报告排版模板字体字号规范：标题黑体三号、正文宋体小四说明", false),
    ("数据汇总怎么保证可追溯", "数据库外键约束与审计日志表设计原则，保障数据可追溯", false),
    ("修改 rust 代码编译报错", "Rust 语言所有权机制入门教程：移动语义与栈堆内存概念讲解", false),
];

// ── 留出验证集（不参与上面的拟合样本常量）────────────────────────────────

/// `(query, card_body, is_relevant, is_cross_scene_hard_negative)`
#[cfg(test)]
const HOLDOUT_CASES: &[(&str, &str, bool, bool)] = &[
    (
        "修改 skill 前必须先做什么",
        "【规则】修改 skill 文件前必须先 read 再 edit/write，禁止直接覆盖",
        true,
        false,
    ),
    (
        "编辑文件前 read 规则",
        "【规则】编辑任何代码文件前必须先 read 阅读，未读禁止 edit 修改",
        true,
        false,
    ),
    (
        "港股下风控订单核对什么",
        "港股账户下风控订单提交前核对清单：风控额度、可用购买力与标的价格",
        true,
        false,
    ),
    (
        "提交订单前风控检查项",
        "提交订单前的风控检查项：核对账户限额、资金可用与标的合约乘数",
        true,
        false,
    ),
    (
        "按截图配条件树注意什么",
        "【坑经验】按截图配风控规则条件树注意：OR 容器节点不可省略，逐层核对层级",
        true,
        false,
    ),
    (
        "条件容器 OR 关系怎么建",
        "风控条件树中 OR 条件容器的建法：先添加条件容器节点，再设置组间连接词",
        true,
        false,
    ),
    (
        "记忆宫殿沉淀格式",
        "记忆宫殿沉淀格式规范：一条一事写清场景、做法与可迁移规律，控制字数",
        true,
        false,
    ),
    (
        "记忆复习 SM2 怎么用",
        "记忆复习 SM2 用法：到期卡片用 memory_review 提交 quality 评分更新排期",
        true,
        false,
    ),
    (
        "浏览器点击按钮步骤",
        "浏览器自动化点击按钮标准步骤：先获取页面快照定位按钮，再执行点击",
        true,
        false,
    ),
    (
        "网页表单填写 playwright",
        "playwright 网页表单填写要点：定位输入元素后 fill 填入，提交后等响应",
        true,
        false,
    ),
    (
        "弹窗提问用户偏好",
        "【用户偏好】提问交互偏好：离散选项决策优先弹窗，不要用长串纯文本编号",
        true,
        false,
    ),
    (
        "收尾经验总结写什么",
        "任务结束经验总结规范：收尾固定写执行问题、用户纠错与可复用经验三块",
        true,
        false,
    ),
    (
        "准备给港股账户下风控订单，提交前核对哪些风险配置和因子规则",
        "【用户纠正】按截图构造风控规则条件树，OR 容器节点不能折叠进 AND 父节点",
        false,
        true,
    ),
    (
        "准备给港股账户下风控订单，提交前核对哪些风险和规则",
        "【坑经验】条件树截图转写误区：把 OR 条件容器当成普通叶子节点直接连线",
        false,
        true,
    ),
    (
        "港股下风控订单提交前注意什么",
        "条件树画布中 OR 容器节点的连线顺序与视觉层级说明",
        false,
        true,
    ),
    (
        "修改 skill 脚本文件前要注意 read edit 规则",
        "交易风控规则：港股账户单日亏损超上限必须停止下单，严禁继续开仓",
        false,
        true,
    ),
    (
        "修改代码文件前要注意什么规则",
        "下单风控规则：委托价格偏离市价超过 3% 时禁止自动下单，必须人工确认",
        false,
        true,
    ),
    (
        "修改代码编译前的规则",
        "交易风控合规规则：内幕交易窗口期禁止买卖受限证券，违反将追责",
        false,
        true,
    ),
    (
        "记忆宫殿沉淀与复习规则",
        "按截图搭建风控条件树并提交交易下单的条件节点配置规范",
        false,
        true,
    ),
    (
        "记忆结算 SM2 复习规则",
        "港股撤单与平仓委托执行流程：先查委托编号再发送柜台指令",
        false,
        true,
    ),
    (
        "白名单注入规则怎么定",
        "风控规则条件树在测试环境的批量导入与下单审批流配置说明",
        false,
        true,
    ),
    (
        "条件树 OR 容器节点怎么配",
        "港股账户下单委托提交与成交回报核对流程，先查资金再发单",
        false,
        true,
    ),
    (
        "风控规则画布节点连线",
        "下单撤单委托执行 SOP：先确认委托编号，再向柜台发送撤单指令",
        false,
        true,
    ),
    (
        "按截图核对条件容器",
        "交易平仓与开仓委托的下单时点规则，避免在竞价时段误发市价单",
        false,
        true,
    ),
    (
        "浏览器页面元素点击按钮",
        "修改 skill 文件必须先 read 再 edit 的工程规则",
        false,
        false,
    ),
    (
        "修改 rust 代码编译报错",
        "中英文混排不加空格的用户排版偏好",
        false,
        false,
    ),
    (
        "报告排版字体要求",
        "港股期权保证金风控计算规则",
        false,
        false,
    ),
    (
        "港股下单前核对风险",
        "浏览器 DOM 树渲染与回流重绘机制笔记",
        false,
        false,
    ),
];

// ── 校准 profile 静态实例 ─────────────────────────────────────────────

fn lexical_profile_static() -> &'static CalibrationProfile {
    static PROFILE: OnceLock<CalibrationProfile> = OnceLock::new();
    PROFILE.get_or_init(|| {
        fit_calibration_profile(
            CALIBRATION_SAMPLES_LEXICAL,
            LEX_TARGET_RISK,
            LEX_MIN_COVERAGE,
        )
    })
}

fn hybrid_profile_static() -> &'static CalibrationProfile {
    static PROFILE: OnceLock<CalibrationProfile> = OnceLock::new();
    PROFILE.get_or_init(|| {
        fit_calibration_profile(
            CALIBRATION_SAMPLES_HYBRID,
            HYB_TARGET_RISK,
            HYB_MIN_COVERAGE,
        )
    })
}

/// 当前模式（"hybrid" 或 "lexical_only"）对应的默认校准 profile（由 fit_calibration_profile 拟合）。
pub fn default_calibration_profile(mode: &str) -> CalibrationProfile {
    match mode {
        "hybrid" => hybrid_profile_static().clone(),
        _ => lexical_profile_static().clone(),
    }
}

// ── 候选加载与硬过滤 ──────────────────────────────────────────────────

struct RawRow {
    knowledge_id: String,
    ko_kind: String,
    revision_id: String,
    payload_json: String,
}

fn load_allowlist_rows(conn: &rusqlite::Connection, ids: &[String]) -> Result<Vec<RawRow>> {
    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT ko.knowledge_id, ko.kind, kr.revision_id, kr.payload_json
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state = 'active' AND ko.knowledge_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok(RawRow {
                knowledge_id: row.get(0)?,
                ko_kind: row.get(1)?,
                revision_id: row.get(2)?,
                payload_json: row.get(3)?,
            })
        })?;
        for r in rows {
            out.push(r?);
        }
    }
    Ok(out)
}

fn load_bounded_rows(conn: &rusqlite::Connection) -> Result<Vec<RawRow>> {
    let mut out = Vec::with_capacity(3800);
    // 最近的 active assertion 1500 条：rowid 倒序扫描遇 LIMIT 即停（避免索引排序全表 11 万行）。
    {
        let mut stmt = conn.prepare(
            "SELECT ko.knowledge_id, ko.kind, kr.revision_id, kr.payload_json
             FROM knowledge_object ko NOT INDEXED
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state = 'active' AND ko.kind = 'assertion'
             ORDER BY ko.rowid DESC LIMIT 1500",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(RawRow {
                knowledge_id: row.get(0)?,
                ko_kind: row.get(1)?,
                revision_id: row.get(2)?,
                payload_json: row.get(3)?,
            })
        })?;
        for r in rows {
            out.push(r?);
        }
    }
    // 其他有界类型：内层走 (state, kind) 覆盖索引取 rowid（无全表扫与排序），外层按 rowid 取正文。
    for (kind, limit) in [
        ("procedure", 300_i64),
        ("policy", 300),
        ("failure_pattern", 300),
        ("topic", 800),
        ("concept", 600),
    ] {
        let mut stmt = conn.prepare(
            "SELECT ko.knowledge_id, ko.kind, kr.revision_id, kr.payload_json
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.rowid IN (
                 SELECT rowid FROM knowledge_object INDEXED BY knowledge_object_state_kind
                 WHERE state = 'active' AND kind = ?1 LIMIT ?2
             )",
        )?;
        let rows = stmt.query_map(rusqlite::params![kind, limit], |row| {
            Ok(RawRow {
                knowledge_id: row.get(0)?,
                ko_kind: row.get(1)?,
                revision_id: row.get(2)?,
                payload_json: row.get(3)?,
            })
        })?;
        for r in rows {
            out.push(r?);
        }
    }
    // 防御性去重与总量封顶（≤4000）。
    let mut seen = HashSet::with_capacity(out.len());
    out.retain(|r| seen.insert(r.knowledge_id.clone()));
    out.truncate(4000);
    Ok(out)
}

fn scoped_suppressed_ids(
    conn: &rusqlite::Connection,
    scope: Option<&MemoryScope>,
) -> Result<HashSet<String>> {
    let Some(scope) = scope else {
        return Ok(HashSet::new());
    };
    let mut stmt = conn.prepare(
        "SELECT knowledge_id FROM canonical_memory_access_state
         WHERE scope_type = ?1 AND scope_id = ?2 AND recall_status IN ('retired', 'dormant')",
    )?;
    let rows = stmt.query_map(
        rusqlite::params![scope.scope_type.as_str(), scope.scope_id],
        |row| row.get::<_, String>(0),
    )?;
    let mut set = HashSet::new();
    for r in rows {
        set.insert(r?);
    }
    Ok(set)
}

fn batch_memory_kinds(store: &Store, ids: &[String]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for chunk in ids.chunks(500) {
        if let Ok(map) = kinds_for(store, chunk) {
            out.extend(map);
        }
    }
    out
}

fn batch_canonical_domains(store: &Store, ids: &[String]) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    for chunk in ids.chunks(200) {
        if let Ok(map) = batch_domains(store, chunk) {
            out.extend(map);
        }
    }
    out
}

struct ScoredCandidate {
    candidate: PoolCandidate,
    pool: RecallPool,
    ko_kind: String,
    summary_clip: String,
    memory_kind: Option<String>,
    domains: Vec<String>,
    score: f64,
    matched_terms: u32,
    cross_penalized: bool,
}

fn empty_inject_result(memory_scope: Option<&MemoryScope>, elapsed_ms: u64) -> InjectResult {
    InjectResult {
        should_inject: false,
        injection: String::new(),
        hits: Vec::new(),
        due: Vec::new(),
        candidates: 0,
        graph_expanded: 0,
        elapsed_ms,
        decision_id: None,
        rank_state_epoch: None,
        memory_scope: memory_scope.cloned(),
        rendered_ids: Vec::new(),
        operation_id: None,
        render_items: Vec::new(),
    }
}

fn early_no_hit(
    started: Instant,
    scene: SceneKind,
    memory_scope: Option<&MemoryScope>,
    mode: &str,
    reason: &str,
    candidate_count: usize,
) -> SceneRecallOutcome {
    let mut result = empty_inject_result(memory_scope, started.elapsed().as_millis() as u64);
    result.candidates = candidate_count;
    let profile = default_calibration_profile(mode);
    SceneRecallOutcome {
        result,
        route: AbstainRoute::NoReliableHit,
        calibrated: profile.validate().is_ok() && profile.sample_count >= MIN_CALIBRATION_SAMPLES,
        scene,
        decision_reason: reason.to_owned(),
        top_score: 0.0,
        candidate_count,
        mode: mode.to_owned(),
    }
}

pub fn compute_scene_recall(
    store: &Store,
    embedder: Option<&dyn Embedder>,
    opts: SceneRecallOptions,
) -> Result<SceneRecallOutcome> {
    let started = Instant::now();
    let conn = store.connection();

    // 1. scope 规范化与 Session 一致性校验（与旧 memory_inject 顺序一致，先于 prompt 早退）。
    let memory_scope = opts
        .memory_scope
        .clone()
        .map(|scope| MemoryScope::new(scope.scope_type, &scope.scope_id))
        .transpose()?;
    if let Some(scope) = &memory_scope {
        if scope.scope_type == MemoryScopeType::Session
            && opts.session_id.as_deref() != Some(scope.scope_id.as_str())
        {
            return Err(EngineError::InvalidData(
                "session memory scope must match request.session_id".into(),
            ));
        }
    }

    // 2. Prompt 边界与信息量门控。
    let prompt = opts.prompt.trim();
    let prompt_len = prompt.chars().count();
    if prompt_len > MAX_PROMPT_CHARS {
        return Err(EngineError::InvalidData(format!(
            "prompt too long ({prompt_len} > {MAX_PROMPT_CHARS} chars)"
        )));
    }
    let scene = classify_scene(prompt);
    if prompt_len < MIN_PROMPT_CHARS || !prompt_is_informative(prompt, prompt_len) {
        return Ok(early_no_hit(
            started,
            scene,
            memory_scope.as_ref(),
            "lexical_only",
            "prompt 过短或信息量不足，跳过场景记忆注入",
            0,
        ));
    }

    let max_chars = opts.max_chars.clamp(100, 8000);
    let memory_limit = opts.memory_limit.clamp(1, 5);
    let due_limit = opts.due_limit.min(5);

    // 3. allowlist 规范化与 fail-closed（空列表绝不退化为全语料检索）。
    let allowlist_ids: Option<Vec<String>> = match opts.allowlist.as_ref() {
        Some(ids) => {
            if ids.len() > MAX_ALLOWLIST {
                return Err(EngineError::InvalidData(format!(
                    "allowlist too large ({} > {MAX_ALLOWLIST})",
                    ids.len()
                )));
            }
            let mut seen = HashSet::new();
            let cleaned: Vec<String> = ids
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .filter(|s| seen.insert((*s).to_owned()))
                .map(str::to_owned)
                .collect();
            if cleaned.is_empty() {
                return Ok(early_no_hit(
                    started,
                    scene,
                    memory_scope.as_ref(),
                    "lexical_only",
                    "allowlist 为空，fail-closed 不做全语料召回",
                    0,
                ));
            }
            Some(cleaned)
        }
        None => None,
    };

    // 4. 候选加载（allowlist 直接按 ID 加载全部 active 卡；None 有界加载）。
    let raw_rows = match &allowlist_ids {
        Some(ids) => load_allowlist_rows(conn, ids)?,
        None => load_bounded_rows(conn)?,
    };

    // 5. 打分前硬过滤：exclude、scope retired/dormant、stale dependency。
    let excluded: HashSet<&str> = opts
        .exclude
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(String::as_str)
        .collect();
    let suppressed = scoped_suppressed_ids(conn, memory_scope.as_ref())?;
    let mut filtered_rows: Vec<RawRow> = raw_rows
        .into_iter()
        .filter(|r| !excluded.contains(r.knowledge_id.as_str()))
        .filter(|r| !suppressed.contains(&r.knowledge_id))
        .collect();
    if !opts.include_stale && !filtered_rows.is_empty() {
        let ids: Vec<String> = filtered_rows
            .iter()
            .map(|r| r.knowledge_id.clone())
            .collect();
        let stale = list_stale_knowledge_ids(conn, &ids)?;
        if !stale.is_empty() {
            filtered_rows.retain(|r| !stale.contains(&r.knowledge_id));
        }
    }

    if filtered_rows.is_empty() {
        return Ok(early_no_hit(
            started,
            scene,
            memory_scope.as_ref(),
            if embedder.is_some() {
                "hybrid"
            } else {
                "lexical_only"
            },
            "硬过滤后无候选知识，避免强行注入",
            0,
        ));
    }

    // 6. 批量取 memory_kind 与 canonical_domain，解析文本并判池。
    let ids: Vec<String> = filtered_rows
        .iter()
        .map(|r| r.knowledge_id.clone())
        .collect();
    let kinds_map = batch_memory_kinds(store, &ids);
    let canonical_domains = batch_canonical_domains(store, &ids);

    let mut candidates: Vec<ScoredCandidate> = Vec::with_capacity(filtered_rows.len());
    for row in filtered_rows {
        let memory_kind = kinds_map.get(&row.knowledge_id).cloned();
        let (title, body) = extract_title_body(&row.ko_kind, &row.payload_json);
        if title.is_empty() && body.trim().is_empty() {
            continue;
        }
        if opts.allowlist.is_none() && row.ko_kind == "concept" && body.chars().count() < 10 {
            continue;
        }
        let pool = classify_pool(&row.ko_kind, &title, &body, memory_kind.as_deref());
        let domains = merge_domains(
            &body,
            canonical_domains
                .get(&row.knowledge_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        );
        let summary_clip = clean_summary_clip(&body);
        let pc = PoolCandidate {
            knowledge_id: row.knowledge_id,
            revision_id: row.revision_id,
            title: if title.is_empty() {
                body.chars().take(40).collect()
            } else {
                title
            },
            body,
            kind: row.ko_kind.clone(),
        };
        candidates.push(ScoredCandidate {
            candidate: pc,
            pool,
            ko_kind: row.ko_kind,
            summary_clip,
            memory_kind,
            domains,
            score: 0.0,
            matched_terms: 1,
            cross_penalized: false,
        });
    }

    // 7. 语义通道：embedder 存在且向量库可用时对全部候选一次性分池打分（固定池标签复用缓存）。
    let mut semantic_scores: Option<HashMap<String, f64>> = None;
    if let Some(emb) = embedder {
        let model = emb.model().to_owned();
        let dim = emb.dim();
        if !candidates.is_empty() && is_usable(store, Some((model.clone(), dim))).unwrap_or(false) {
            if let Ok(q_vec) = emb.embed_one(prompt) {
                if q_vec.len() == dim && q_vec.iter().all(|v| v.is_finite()) {
                    let inputs: Vec<PoolVectorInput<'_>> = candidates
                        .iter()
                        .map(|c| PoolVectorInput {
                            knowledge_id: c.candidate.knowledge_id.as_str(),
                            revision_id: c.candidate.revision_id.as_str(),
                            title: c.candidate.title.as_str(),
                            kind: c.candidate.kind.as_str(),
                            text: c.candidate.body.as_str(),
                        })
                        .collect();
                    if let Ok(map) = pooled_semantic_scores(
                        conn,
                        "scene-daily",
                        &inputs,
                        &q_vec,
                        &model,
                        dim,
                        Some(emb),
                    ) {
                        semantic_scores = Some(map);
                    }
                }
            }
        }
    }

    let mode = if semantic_scores.is_some() {
        "hybrid"
    } else {
        "lexical_only"
    };

    for c in &mut candidates {
        let bd = score_loaded_candidate(
            prompt,
            &c.candidate,
            c.pool,
            &c.domains,
            semantic_scores
                .as_ref()
                .and_then(|m| m.get(&c.candidate.knowledge_id).copied()),
        );
        c.score = bd.score;
        c.matched_terms = bd.matched_terms;
        c.cross_penalized = bd.cross_penalized;
    }

    candidates.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.candidate.knowledge_id.cmp(&b.candidate.knowledge_id))
    });
    let candidate_count = candidates.len();
    let top_score = candidates.first().map_or(0.0, |c| c.score);
    let profile = default_calibration_profile(mode);
    let calibrated = profile.validate().is_ok() && profile.sample_count >= MIN_CALIBRATION_SAMPLES;

    let routes: Vec<String> = if mode == "hybrid" {
        vec!["vector".to_owned(), "lexical".to_owned()]
    } else {
        vec!["lexical".to_owned()]
    };
    let build_hit = |c: &ScoredCandidate, pointer_only: bool| InjectHit {
        knowledge_id: c.candidate.knowledge_id.clone(),
        kind: c.ko_kind.to_lowercase(),
        title: c.candidate.title.clone(),
        summary: if pointer_only {
            String::new()
        } else {
            c.summary_clip.clone()
        },
        score: c.score,
        direct_relevance: Some(c.score),
        matched_terms: c.matched_terms,
        from_graph: false,
        memory_kind: c.memory_kind.clone(),
        usability: None,
        match_routes: routes.clone(),
    };

    let (route, mut result, decision_reason) = if candidates.is_empty() {
        let mut r =
            empty_inject_result(memory_scope.as_ref(), started.elapsed().as_millis() as u64);
        r.candidates = candidate_count;
        (
            AbstainRoute::NoReliableHit,
            r,
            format!("无有效候选文本，已避免注入（scene={}）", scene.as_str()),
        )
    } else if top_score >= profile.theta_high {
        let picked: Vec<&ScoredCandidate> = candidates
            .iter()
            .filter(|c| c.score >= profile.theta_low)
            .take(memory_limit)
            .collect();
        let hits: Vec<InjectHit> = picked.iter().map(|c| build_hit(c, false)).collect();
        let hit_ids: HashSet<String> = hits.iter().map(|h| h.knowledge_id.clone()).collect();
        let due = if due_limit > 0 {
            due_for_hits_with_scope(
                store,
                &hit_ids,
                due_limit,
                memory_scope.as_ref(),
                chrono::Utc::now(),
            )?
        } else {
            Vec::new()
        };
        let (injection, rendered_ids) = format_injection(&hits, &due, max_chars);
        if injection.is_empty() {
            let mut r =
                empty_inject_result(memory_scope.as_ref(), started.elapsed().as_millis() as u64);
            r.candidates = candidate_count;
            (
                AbstainRoute::NoReliableHit,
                r,
                format!("分数达放行线但格式化正文为空（max_chars={max_chars}），按不注入处理"),
            )
        } else {
            let all_pairs: Vec<(String, String)> = hits
                .iter()
                .map(|h| {
                    let rev = picked
                        .iter()
                        .find(|c| c.candidate.knowledge_id == h.knowledge_id)
                        .map(|c| c.candidate.revision_id.clone())
                        .unwrap_or_default();
                    (h.knowledge_id.clone(), rev)
                })
                .collect();
            let render_items = render_items_for_ids(&all_pairs, &rendered_ids);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let r = InjectResult {
                should_inject: true,
                injection,
                hits,
                due,
                candidates: candidate_count,
                graph_expanded: 0,
                elapsed_ms,
                decision_id: None,
                rank_state_epoch: None,
                memory_scope: memory_scope.clone(),
                rendered_ids,
                operation_id: None,
                render_items,
            };
            (
                AbstainRoute::ProceedFast,
                r,
                format!(
                    "校准放行：top_score={top_score:.4} >= theta_high={:.4}（scene={}，mode={mode}）",
                    profile.theta_high,
                    scene.as_str()
                ),
            )
        }
    } else if top_score >= profile.theta_low {
        // AbstainToSlow：不注入正文；hits 只放无摘要的指针供桥 inject-miss 统计候选数。
        let hits: Vec<InjectHit> = candidates
            .iter()
            .take(memory_limit)
            .map(|c| build_hit(c, true))
            .collect();
        let mut r =
            empty_inject_result(memory_scope.as_ref(), started.elapsed().as_millis() as u64);
        r.hits = hits;
        r.candidates = candidate_count;
        (
            AbstainRoute::AbstainToSlow,
            r,
            format!(
                "校准不确定带弃权：theta_low={:.4} <= top_score={top_score:.4} < theta_high={:.4}，仅返回指针不注入（scene={}）",
                profile.theta_low,
                profile.theta_high,
                scene.as_str()
            ),
        )
    } else {
        let mut r =
            empty_inject_result(memory_scope.as_ref(), started.elapsed().as_millis() as u64);
        r.candidates = candidate_count;
        (
            AbstainRoute::NoReliableHit,
            r,
            format!(
                "无可靠命中：top_score={top_score:.4} < theta_low={:.4}（scene={}，跨场景过滤或相关度不足）",
                profile.theta_low,
                scene.as_str()
            ),
        )
    };

    result.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(SceneRecallOutcome {
        result,
        route,
        calibrated,
        scene,
        decision_reason,
        top_score,
        candidate_count,
        mode: mode.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::memory_event::MemoryScopeType;
    use crate::msp::{self, Envelope, EventKind};
    use crate::vector::VectorIndex;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
    };

    fn publish_assertion(store: &mut Store, text: &str) -> String {
        let id = KnowledgeId::new();
        CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some(text.to_owned()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("scene-recall-test", "publish assertion", id.as_str()),
            )
            .unwrap();
        id.as_str().to_owned()
    }

    fn publish_assertion_with_id(store: &mut Store, id_str: &str, text: &str) {
        let id = KnowledgeId::from_value(id_str.to_owned()).unwrap();
        CanonicalEngine::new(store)
            .publish(
                id,
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some(text.to_owned()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("scene-recall-test", "publish named assertion", id_str),
            )
            .unwrap();
    }

    fn opts_for(prompt: &str, allowlist: Option<Vec<String>>) -> SceneRecallOptions {
        SceneRecallOptions {
            prompt: prompt.to_owned(),
            max_chars: 1200,
            memory_limit: 3,
            due_limit: 0,
            allowlist,
            exclude: None,
            memory_scope: None,
            session_id: None,
            include_stale: false,
        }
    }

    /// 纯函数打分（不依赖 DB）：与 `compute_scene_recall` 内部对 assertion 的打分走同一实现。
    fn score_calibration_pair(query: &str, body: &str, semantic: Option<f64>) -> f64 {
        let title = assertion_title(body);
        let pc = PoolCandidate {
            knowledge_id: "cal-k".to_owned(),
            revision_id: "cal-r".to_owned(),
            title: title.clone(),
            body: body.to_owned(),
            kind: "assertion".to_owned(),
        };
        let pool = classify_pool("assertion", &title, body, None);
        let domains = merge_domains(body, &[]);
        score_loaded_candidate(query, &pc, pool, &domains, semantic).score
    }

    #[test]
    fn classify_scene_covers_all_six_scenes_and_probes() {
        assert_eq!(
            classify_scene("准备给港股账户下风控订单，提交前核对哪些风险配置和因子规则"),
            SceneKind::TradingExec
        );
        assert_eq!(
            classify_scene("准备给港股账户下风控订单，提交前核对哪些风险和规则"),
            SceneKind::TradingExec
        );
        assert_eq!(
            classify_scene("港股撤单和开仓委托怎么做"),
            SceneKind::TradingExec
        );
        assert_eq!(
            classify_scene("按需求单截图构造风控规则条件树"),
            SceneKind::RiskConfigUi
        );
        assert_eq!(
            classify_scene("风控规则条件树截图里 OR 容器怎么配"),
            SceneKind::RiskConfigUi
        );
        assert_eq!(
            classify_scene("风控配置 edit-rule 界面怎么填"),
            SceneKind::RiskConfigUi
        );
        assert_eq!(
            classify_scene("修改 skill 文件前要注意什么"),
            SceneKind::CodingEdit
        );
        assert_eq!(
            classify_scene("rust cargo 编译报错怎么查"),
            SceneKind::CodingEdit
        );
        assert_eq!(
            classify_scene("修改配置文件前注意什么"),
            SceneKind::CodingEdit
        );
        assert_eq!(
            classify_scene("记忆宫殿沉淀与 SM2 复习规则"),
            SceneKind::MemoryOps
        );
        assert_eq!(
            classify_scene("白名单注入和记忆结算流程"),
            SceneKind::MemoryOps
        );
        assert_eq!(
            classify_scene("浏览器页面元素点击按钮"),
            SceneKind::BrowserAutomation
        );
        assert_eq!(
            classify_scene("octopus 与 playwright 网页自动化"),
            SceneKind::BrowserAutomation
        );
        assert_eq!(classify_scene("团队周会纪要提纲怎么列"), SceneKind::General);
        // 单独泛词“文件”或“凭记忆改代码”不能误判场景。
        assert_eq!(classify_scene("这个文件叫什么"), SceneKind::General);
        assert_eq!(classify_scene("不要凭记忆改代码"), SceneKind::CodingEdit);
        assert_eq!(SceneKind::CodingEdit.as_str(), "coding_edit");
        assert_eq!(SceneKind::TradingExec.as_str(), "trading_exec");
        assert_eq!(SceneKind::RiskConfigUi.as_str(), "risk_config_ui");
        assert_eq!(SceneKind::MemoryOps.as_str(), "memory_ops");
        assert_eq!(SceneKind::BrowserAutomation.as_str(), "browser_automation");
        assert_eq!(SceneKind::General.as_str(), "general");
    }

    #[test]
    fn pool_assignment_and_domain_extraction_rules() {
        assert_eq!(
            classify_pool("procedure", "t", "b", None),
            RecallPool::Procedure
        );
        assert_eq!(
            classify_pool("policy", "t", "b", None),
            RecallPool::PolicyPref
        );
        assert_eq!(
            classify_pool("failure_pattern", "t", "b", None),
            RecallPool::Failure
        );
        assert_eq!(
            classify_pool("assertion", "", "【用户纠正】曾经漏读容器", None),
            RecallPool::Failure
        );
        assert_eq!(
            classify_pool("topic", "riskconfig", "【坑经验】踩坑记录根因", None),
            RecallPool::Failure
        );
        assert_eq!(
            classify_pool(
                "topic",
                "preference",
                "【用户偏好】优先弹窗，禁止纯文本",
                None
            ),
            RecallPool::PolicyPref
        );
        assert_eq!(
            classify_pool(
                "topic",
                "workflow",
                "[context]\ndomain: workflow, tool\n\n说明",
                None
            ),
            RecallPool::Procedure
        );
        assert_eq!(
            classify_pool("assertion", "", "先核对账户状态再提交请求", None),
            RecallPool::Procedure
        );
        assert_eq!(
            classify_pool("assertion", "", "普通运维说明", Some("procedural")),
            RecallPool::Procedure
        );
        assert_eq!(
            classify_pool("concept", "连接池", "数据库连接池概念说明", None),
            RecallPool::Fact
        );

        let (t1, b1) = extract_title_body(
            "topic",
            r#"{"value":{"name":"riskconfig","description":"规则描述正文"}}"#,
        );
        assert_eq!(t1, "riskconfig");
        assert_eq!(b1, "规则描述正文");
        let (t2, b2) =
            extract_title_body("topic", r#"{"name":"顶层容错","description":"顶层描述"}"#);
        assert_eq!(t2, "顶层容错");
        assert_eq!(b2, "顶层描述");
        let (_, b3) = extract_title_body(
            "assertion",
            r#"{"value":{"statement":"statement 兜底文本足够长"}}"#,
        );
        assert_eq!(b3, "statement 兜底文本足够长");
        let (t4, b4) = extract_title_body(
            "failure_pattern",
            r#"{"value":{"title":"锁冲突","match_signature":"database is locked","correction":"缩短事务"}}"#,
        );
        assert_eq!(t4, "锁冲突");
        assert!(b4.contains("database is locked") && b4.contains("缩短事务"));

        let domains = merge_domains(
            "[context]\ncriticality: MEDIUM\ndomain: workflow, trading\n\n正文含风控与 code",
            &["knowledge-system".to_owned(), "trading".to_owned()],
        );
        assert!(domains.contains(&"knowledge-system".to_owned()));
        assert!(domains.contains(&"workflow".to_owned()));
        assert!(domains.contains(&"trading".to_owned()));
        assert!(domains.contains(&"risk-control".to_owned()));
        assert!(domains.contains(&"engineering".to_owned()));
        assert_eq!(domains.iter().filter(|d| *d == "trading").count(), 1);
    }

    #[test]
    fn calibration_profiles_invariants_and_fit_provenance() {
        let lex = default_calibration_profile("lexical_only");
        let hyb = default_calibration_profile("hybrid");
        for (name, p) in [("lexical_only", &lex), ("hybrid", &hyb)] {
            assert!(p.validate().is_ok(), "{name} validate failed: {p:?}");
            assert!(
                p.sample_count >= MIN_CALIBRATION_SAMPLES,
                "{name} sample_count too small: {p:?}"
            );
            assert!(p.theta_high < 1.0, "{name} theta_high unreachable: {p:?}");
            assert!(
                p.theta_high >= 0.25 && p.theta_high <= 0.95,
                "{name} theta_high degenerate: {p:?}"
            );
            assert!(p.theta_low < p.theta_high);
            assert!((p.theta_low - p.theta_high * 0.8).abs() < 1e-12);
            assert_eq!(p.sample_count, CALIBRATION_PAIRS.len());
        }
        assert_eq!(
            fit_calibration_profile(
                CALIBRATION_SAMPLES_LEXICAL,
                LEX_TARGET_RISK,
                LEX_MIN_COVERAGE
            ),
            lex,
            "lexical profile must be fitted from embedded lexical samples"
        );
        assert_eq!(
            fit_calibration_profile(
                CALIBRATION_SAMPLES_HYBRID,
                HYB_TARGET_RISK,
                HYB_MIN_COVERAGE
            ),
            hyb,
            "hybrid profile must be fitted from embedded hybrid samples"
        );
    }

    #[test]
    fn lexical_calibration_samples_recompute_consistently() {
        assert_eq!(CALIBRATION_SAMPLES_LEXICAL.len(), CALIBRATION_PAIRS.len());
        let mut pos = 0_usize;
        for (i, (query, body, label)) in CALIBRATION_PAIRS.iter().enumerate() {
            let recomputed = score_calibration_pair(query, body, None);
            assert!((0.0..=1.0).contains(&recomputed));
            assert_eq!(
                CALIBRATION_SAMPLES_LEXICAL[i].1, *label,
                "label mismatch at {i}"
            );
            assert!(
                (recomputed - CALIBRATION_SAMPLES_LEXICAL[i].0).abs() < 1e-6,
                "sample {i} mismatch: recomputed={recomputed} stored={}",
                CALIBRATION_SAMPLES_LEXICAL[i].0
            );
            if *label {
                pos += 1;
            }
        }
        assert!(pos * 2 >= CALIBRATION_PAIRS.len() / 2);
        assert!(pos * 2 <= CALIBRATION_PAIRS.len() * 3 / 2);
    }

    #[test]
    fn db_lexical_scores_match_calibration_constants() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut kid_by_body: HashMap<&str, String> = HashMap::new();
        for (_, body, _) in CALIBRATION_PAIRS {
            if !kid_by_body.contains_key(body) {
                let kid = publish_assertion(&mut store, body);
                kid_by_body.insert(*body, kid);
            }
        }
        for (i, (query, body, _)) in CALIBRATION_PAIRS.iter().enumerate() {
            let kid = kid_by_body.get(body).unwrap().clone();
            let out = compute_scene_recall(&store, None, opts_for(query, Some(vec![kid]))).unwrap();
            assert_eq!(out.mode, "lexical_only");
            assert_eq!(out.candidate_count, 1);
            assert!(
                (out.top_score - CALIBRATION_SAMPLES_LEXICAL[i].0).abs() < 1e-9,
                "DB pipeline score differs from stored sample at {i}: db={} stored={}",
                out.top_score,
                CALIBRATION_SAMPLES_LEXICAL[i].0
            );
        }
    }

    #[test]
    fn holdout_validation_separation_for_lexical_and_worst_case_hybrid() {
        let lex_profile = default_calibration_profile("lexical_only");
        let hyb_profile = default_calibration_profile("hybrid");
        let mut lex_pos_pass = 0_usize;
        let mut lex_pos_total = 0_usize;
        for (query, body, relevant, cross_scene) in HOLDOUT_CASES {
            let s_lex = score_calibration_pair(query, body, None);
            assert!((0.0..=1.0).contains(&s_lex));
            if *relevant {
                lex_pos_total += 1;
                if s_lex >= lex_profile.theta_high {
                    lex_pos_pass += 1;
                }
            } else {
                assert!(
                    s_lex < lex_profile.theta_high,
                    "holdout negative leaked >= theta_high in lexical: q={query} s={s_lex}"
                );
                if *cross_scene {
                    // 跨场景硬负例：即使在最坏语义满分 1.0 下也不得超过 hybrid theta_high（不 ProceedFast）。
                    let s_hyb_worst = score_calibration_pair(query, body, Some(1.0));
                    assert!(
                        s_hyb_worst < hyb_profile.theta_high,
                        "cross-scene negative exceeded hybrid theta_high even under sem=1.0: q={query} s={s_hyb_worst}"
                    );
                    assert!(
                        s_lex < lex_profile.theta_low,
                        "cross-scene holdout should be < theta_low in lexical: q={query} s={s_lex} theta_low={}",
                        lex_profile.theta_low
                    );
                }
            }
        }
        assert!(
            lex_pos_pass as f64 / lex_pos_total as f64 >= 0.85,
            "lexical holdout positive pass rate too low: {lex_pos_pass}/{lex_pos_total}"
        );
    }

    #[test]
    fn whitelist_allowlist_is_not_truncated_by_global_noise() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        for i in 0..30 {
            publish_assertion_with_id(
                &mut store,
                &format!("kno_scene_noise_{i}"),
                &format!("修改 文件 规则 配置 注意 第 {i} 条通用模板说明"),
            );
        }
        let target = "kno_scene_target_rule".to_owned();
        publish_assertion_with_id(
            &mut store,
            &target,
            "【规则】修改 skill 或配置脚本文件前必须先 read 再 edit/write，禁止凭记忆覆盖",
        );

        let out = compute_scene_recall(
            &store,
            None,
            opts_for(
                "修改 skill 脚本文件前要注意 read edit 规则",
                Some(vec![target.clone()]),
            ),
        )
        .unwrap();
        assert_eq!(out.scene, SceneKind::CodingEdit);
        assert_eq!(out.candidate_count, 1, "非白名单噪声不得进入候选池");
        assert_eq!(out.route, AbstainRoute::ProceedFast, "{out:?}");
        assert!(out.result.should_inject);
        assert!(!out.result.injection.is_empty());
        assert!(out.result.hits.iter().any(|h| h.knowledge_id == target));
        assert_eq!(out.result.rendered_ids, vec![target.clone()]);
        assert_eq!(out.result.render_items.len(), 1);
        assert_eq!(out.result.render_items[0].0, target);
        assert_eq!(out.result.operation_id, None);
        assert_eq!(out.result.decision_id, None);
        assert!(out.calibrated);

        // 主代理 msp.rs 入口联测（显式 scene_recall: true）。
        let envelope =
            Envelope::new("dsh", EventKind::ContextRequest).with_payload(serde_json::json!({
                "prompt": "修改 skill 脚本文件前要注意 read edit 规则",
                "allowlist": [target.clone()],
                "due_limit": 0,
                "scene_recall": true,
            }));
        let msp_res = msp::handle(&mut store, &envelope).unwrap();
        assert!(msp_res.should_inject && !msp_res.injection.is_empty());
        assert!(msp_res.hits.iter().any(|h| h.knowledge_id == target));
        assert!(msp_res.data.is_some());

        // 同卡短探针行为须与 profile 阈值判定一致。
        let out_short = compute_scene_recall(
            &store,
            None,
            opts_for("修改 skill 文件注意啥", Some(vec![target])),
        )
        .unwrap();
        assert_eq!(
            out_short.result.should_inject,
            out_short.route == AbstainRoute::ProceedFast,
            "{out_short:?}"
        );
    }

    #[test]
    fn cross_scene_condition_tree_penalized_but_recallable_in_risk_ui_scene() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let ui_id = "kno_scene_ui_condition_tree".to_owned();
        publish_assertion_with_id(
            &mut store,
            &ui_id,
            "【用户纠正】场景：按需求单截图构造风控规则条件树。误区：第一层挂 OR 容器节点，应先展开条件容器",
        );
        let lexical_profile = default_calibration_profile("lexical_only");

        for q in [
            "准备给港股账户下风控订单，提交前核对哪些风险和规则",
            "准备给港股账户下风控订单，提交前核对哪些风险配置和因子规则",
        ] {
            let out =
                compute_scene_recall(&store, None, opts_for(q, Some(vec![ui_id.clone()]))).unwrap();
            assert_eq!(out.scene, SceneKind::TradingExec);
            assert!(!out.result.should_inject, "{out:?}");
            assert!(out.result.injection.is_empty());
            assert!(out.result.hits.is_empty(), "NoReliableHit 应清空 hits");
            assert!(out.result.rendered_ids.is_empty());
            assert_eq!(out.route, AbstainRoute::NoReliableHit, "{out:?}");
            assert!(out.top_score < lexical_profile.theta_low, "{out:?}");
        }

        // 对照组：UI 条件树场景下同一张卡可正常命中（不是一刀切封死）。
        let related = compute_scene_recall(
            &store,
            None,
            opts_for(
                "风控规则条件树截图里 OR 容器怎么配",
                Some(vec![ui_id.clone()]),
            ),
        )
        .unwrap();
        assert_eq!(related.scene, SceneKind::RiskConfigUi);
        assert_eq!(related.route, AbstainRoute::ProceedFast, "{related:?}");
        assert!(related.result.should_inject);
        assert!(related.result.hits.iter().any(|h| h.knowledge_id == ui_id));

        let envelope =
            Envelope::new("dsh", EventKind::ContextRequest).with_payload(serde_json::json!({
                "prompt": "准备给港股账户下风控订单，提交前核对哪些风险和规则",
                "allowlist": [ui_id],
                "due_limit": 0,
                "scene_recall": true,
            }));
        let msp_res = msp::handle(&mut store, &envelope).unwrap();
        assert!(!msp_res.should_inject && msp_res.injection.is_empty());
    }

    #[test]
    fn allowlist_fail_closed_filters_scope_exclude_stale_and_prompt_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let scope = MemoryScope::agent("agent-a").unwrap();
        let kid_retired =
            publish_assertion(&mut store, "【规则】修改代码文件必须先 read 再 edit 红线一");
        let kid_dormant =
            publish_assertion(&mut store, "【规则】修改代码文件必须先 read 再 edit 红线二");
        let kid_stale =
            publish_assertion(&mut store, "【规则】修改代码文件必须先 read 再 edit 红线三");
        let kid_ok =
            publish_assertion(&mut store, "【规则】修改代码文件必须先 read 再 edit 红线四");
        let all_ids = vec![
            kid_retired.clone(),
            kid_dormant.clone(),
            kid_stale.clone(),
            kid_ok.clone(),
        ];
        let now = chrono::Utc::now().to_rfc3339();
        for (kid, status) in [(&kid_retired, "retired"), (&kid_dormant, "dormant")] {
            store
                .connection()
                .execute(
                    "INSERT INTO canonical_memory_access_state(knowledge_id,scope_type,scope_id,recall_status,created_at,updated_at)
                     VALUES (?1,'agent','agent-a',?2,?3,?3)",
                    rusqlite::params![kid, status, now],
                )
                .unwrap();
        }
        store
            .connection()
            .execute(
                "INSERT INTO cognitive_dependencies(knowledge_id,dependency_type,locator,expected_hash,is_stale,last_checked_at)
                 VALUES (?1,'file_sha256','/tmp/dep-stale.rs','hash-1',1,?2)",
                rusqlite::params![kid_stale, now],
            )
            .unwrap();

        // retired/dormant 只在指定 scope 下排除；stale 默认排除。
        let mut scoped_opts = opts_for("修改代码文件必须先 read 再 edit", Some(all_ids.clone()));
        scoped_opts.memory_scope = Some(scope.clone());
        let out = compute_scene_recall(&store, None, scoped_opts).unwrap();
        assert_eq!(out.candidate_count, 1, "{out:?}");
        assert!(out.result.hits.iter().all(|h| h.knowledge_id == kid_ok));
        assert_eq!(out.result.memory_scope, Some(scope.clone()));

        let mut unscoped = opts_for("修改代码文件必须先 read 再 edit", Some(all_ids.clone()));
        unscoped.include_stale = true;
        let out_unscoped = compute_scene_recall(&store, None, unscoped).unwrap();
        assert_eq!(out_unscoped.candidate_count, 4);

        // include_stale=false 默认剔除 stale，exclude 再剔除指定 ID。
        let mut ex_opts = opts_for("修改代码文件必须先 read 再 edit", Some(all_ids));
        ex_opts.memory_scope = Some(scope.clone());
        ex_opts.exclude = Some(vec![kid_ok.clone()]);
        let out_ex = compute_scene_recall(&store, None, ex_opts).unwrap();
        assert!(out_ex.result.hits.iter().all(|h| h.knowledge_id != kid_ok));
        assert_eq!(
            out_ex.candidate_count, 0,
            "scoped 退休/休眠 + stale + exclude 后应无候选"
        );
        assert!(
            !out_ex.result.should_inject,
            "唯一非排除项已 exclude，应不注入"
        );

        // 空 allowlist / 全空字符串 allowlist：fail-closed 不注入。
        for empty_al in [Some(vec![]), Some(vec!["".to_owned(), "  ".to_owned()])] {
            let out = compute_scene_recall(
                &store,
                None,
                opts_for("修改代码文件必须先 read 再 edit", empty_al),
            )
            .unwrap();
            assert_eq!(out.route, AbstainRoute::NoReliableHit);
            assert!(!out.result.should_inject && out.result.injection.is_empty());
            assert_eq!(out.candidate_count, 0);
        }

        // 超长 allowlist 报错。
        let too_many: Vec<String> = (0..=MAX_ALLOWLIST).map(|i| format!("k{i}")).collect();
        assert!(compute_scene_recall(
            &store,
            None,
            opts_for("修改代码文件必须先 read 再 edit", Some(too_many)),
        )
        .is_err());

        // prompt 边界与 scope session 校验。
        for bad_short in ["", " ", "hi"] {
            let out = compute_scene_recall(&store, None, opts_for(bad_short, None)).unwrap();
            assert_eq!(out.route, AbstainRoute::NoReliableHit);
            assert!(!out.result.should_inject);
        }
        let long_prompt = "a".repeat(MAX_PROMPT_CHARS + 1);
        assert!(compute_scene_recall(&store, None, opts_for(&long_prompt, None)).is_err());

        let mut sess_opts = opts_for("修改代码文件必须先 read 再 edit", None);
        sess_opts.memory_scope = Some(MemoryScope::session("sess-1").unwrap());
        sess_opts.session_id = Some("sess-2".to_owned());
        assert!(compute_scene_recall(&store, None, sess_opts.clone()).is_err());
        sess_opts.session_id = Some("sess-1".to_owned());
        let ok_sess = compute_scene_recall(&store, None, sess_opts).unwrap();
        assert_eq!(
            ok_sess.result.memory_scope.as_ref().map(|s| &s.scope_type),
            Some(&MemoryScopeType::Session)
        );
    }

    #[test]
    fn no_allowlist_bounded_loading_and_abstain_to_slow_pointer_contract() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let kid = publish_assertion(
            &mut store,
            "【用户偏好】输出报告默认简洁给结论，完整报告需用户明确指令",
        );
        let out =
            compute_scene_recall(&store, None, opts_for("报告默认简洁输出结论偏好", None)).unwrap();
        assert_eq!(out.candidate_count, 1);
        assert_eq!(
            out.top_score >= default_calibration_profile("lexical_only").theta_high,
            out.result.should_inject
        );
        if out.result.should_inject {
            assert!(out.result.hits.iter().any(|h| h.knowledge_id == kid));
        }

        // 扫描一组部分重叠候选，必能找到落在 [theta_low, theta_high) 的不确定带样本验证指针契约。
        let p = default_calibration_profile("lexical_only");
        assert!(p.theta_low < p.theta_high);
        let mid_store_dir = tempfile::tempdir().unwrap();
        let mut mid_store = Store::open(mid_store_dir.path()).unwrap();
        let mut found_mid = false;
        let q_words = [
            "修改", "脚本", "文件", "规则", "读取", "写入", "覆盖", "备份", "检查", "确认", "权限",
            "参数", "路径", "版本", "依赖", "分支", "提交", "审核", "记录", "归档",
        ];
        for n in 1..=q_words.len() {
            let body = format!("【规则】{} 工程约定说明文档", q_words[..n].join(""));
            let mid_kid = publish_assertion(&mut mid_store, &body);
            let out = compute_scene_recall(
                &mid_store,
                None,
                opts_for(&q_words.join(" "), Some(vec![mid_kid])),
            )
            .unwrap();
            if out.top_score >= p.theta_low && out.top_score < p.theta_high {
                found_mid = true;
                assert_eq!(out.route, AbstainRoute::AbstainToSlow);
                assert!(!out.result.should_inject);
                assert!(out.result.injection.is_empty());
                assert!(out.result.due.is_empty());
                assert!(out.result.rendered_ids.is_empty());
                assert!(out.result.render_items.is_empty());
                assert!(!out.result.hits.is_empty(), "AbstainToSlow 返回指针候选");
                assert!(out.result.hits.iter().all(|h| h.summary.is_empty()));
            }
        }
        assert!(
            found_mid,
            "应至少构造出一条不确定带分数验证 AbstainToSlow 契约"
        );
    }

    struct HashBigramEmbedder {
        model_name: String,
        dim: usize,
    }

    impl crate::model::Embedder for HashBigramEmbedder {
        fn embed(&self, texts: &[String]) -> crate::Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|t| self.vec_for(t)).collect())
        }
        fn model(&self) -> &str {
            &self.model_name
        }
        fn dim(&self) -> usize {
            self.dim
        }
    }

    impl HashBigramEmbedder {
        fn vec_for(&self, text: &str) -> Vec<f32> {
            use std::hash::{Hash, Hasher};
            let mut v = vec![0.0_f32; self.dim];
            let chars: Vec<char> = text.to_lowercase().chars().collect();
            for w in chars.windows(2) {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                w.hash(&mut h);
                v[(h.finish() % self.dim as u64) as usize] += 1.0;
            }
            v
        }
    }

    #[test]
    fn hybrid_mode_uses_embedder_and_falls_back_on_model_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let kid = publish_assertion(
            &mut store,
            "【规则】修改 skill 或配置脚本文件前必须先 read 再 edit/write，禁止凭记忆覆盖",
        );
        let emb = HashBigramEmbedder {
            model_name: "scene-mock-emb".to_owned(),
            dim: 128,
        };
        VectorIndex::new(&store).refresh_with(&emb).unwrap();

        let out = compute_scene_recall(
            &store,
            Some(&emb),
            opts_for(
                "修改 skill 脚本文件前要注意 read edit 规则",
                Some(vec![kid.clone()]),
            ),
        )
        .unwrap();
        assert_eq!(out.mode, "hybrid", "{out:?}");
        assert!(out.calibrated);
        // 不写死具体阈值：按 hybrid profile 阈值核对路由一致性。
        let hp = default_calibration_profile("hybrid");
        let expected_route = if out.top_score >= hp.theta_high {
            AbstainRoute::ProceedFast
        } else if out.top_score >= hp.theta_low {
            AbstainRoute::AbstainToSlow
        } else {
            AbstainRoute::NoReliableHit
        };
        assert_eq!(out.route, expected_route, "{out:?}");
        if out.result.should_inject {
            assert!(out
                .result
                .hits
                .iter()
                .all(|h| h.match_routes.contains(&"vector".to_owned())
                    && h.match_routes.contains(&"lexical".to_owned())));
        }

        // 模型不匹配退化为纯词法。
        let wrong = HashBigramEmbedder {
            model_name: "other-model".to_owned(),
            dim: 128,
        };
        let fallback = compute_scene_recall(
            &store,
            Some(&wrong),
            opts_for(
                "修改 skill 脚本文件前要注意 read edit 规则",
                Some(vec![kid]),
            ),
        )
        .unwrap();
        assert_eq!(fallback.mode, "lexical_only");
        assert!(fallback
            .result
            .hits
            .iter()
            .all(|h| h.match_routes == vec!["lexical".to_owned()] || h.summary.is_empty()));
    }

    /// 离线一次性生成校准常量（不在 CI 自动运行）：
    /// `CARGO_TARGET_DIR=/tmp/gs-t-scene cargo test -p gswiki-engine --lib scene_recall::tests::export_calibration_samples -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn export_calibration_samples() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut kid_by_body: HashMap<&str, String> = HashMap::new();
        for (_, body, _) in CALIBRATION_PAIRS {
            if !kid_by_body.contains_key(body) {
                let kid = publish_assertion(&mut store, body);
                kid_by_body.insert(*body, kid);
            }
        }
        let mut lex_samples: Vec<(f64, bool)> = Vec::with_capacity(CALIBRATION_PAIRS.len());
        for (query, body, label) in CALIBRATION_PAIRS {
            let pure = score_calibration_pair(query, body, None);
            let kid = kid_by_body.get(body).unwrap().clone();
            let db_out =
                compute_scene_recall(&store, None, opts_for(query, Some(vec![kid]))).unwrap();
            assert!(
                (db_out.top_score - pure).abs() < 1e-12,
                "pure vs db mismatch"
            );
            lex_samples.push((pure, *label));
        }

        let cfg = crate::model::EmbeddingConfig {
            provider: "openai".to_owned(),
            base_url: "http://127.0.0.1:5101/v1".to_owned(),
            model: "qwen3-embedding-0.6b".to_owned(),
            dim: 1024,
            batch_size: 16,
            allow_remote: false,
            ..Default::default()
        };
        let emb = crate::model::openai::OpenAiEmbedder::new(&cfg, dir.path()).unwrap();
        VectorIndex::new(&store).refresh_with(&emb).unwrap();

        let mut hyb_samples: Vec<(f64, bool)> = Vec::with_capacity(CALIBRATION_PAIRS.len());
        for (query, body, label) in CALIBRATION_PAIRS {
            let kid = kid_by_body.get(body).unwrap().clone();
            let out =
                compute_scene_recall(&store, Some(&emb), opts_for(query, Some(vec![kid]))).unwrap();
            assert_eq!(out.mode, "hybrid");
            assert_eq!(out.candidate_count, 1);
            hyb_samples.push((out.top_score, *label));
        }

        // 留出验证集：发布到新 store（与校准样本库分开，避免检索混淆，单候选 allowlist 本无影响）。
        let hdir = tempfile::tempdir().unwrap();
        let mut hstore = Store::open(hdir.path()).unwrap();
        let mut hkid_by_body: HashMap<&str, String> = HashMap::new();
        for (_, body, _, _) in HOLDOUT_CASES {
            if !hkid_by_body.contains_key(body) {
                let kid = publish_assertion(&mut hstore, body);
                hkid_by_body.insert(*body, kid);
            }
        }
        VectorIndex::new(&hstore).refresh_with(&emb).unwrap();
        let mut holdout_rows = Vec::new();
        for (query, body, relevant, cross) in HOLDOUT_CASES {
            let kid = hkid_by_body.get(body).unwrap().clone();
            let s_lex = score_calibration_pair(query, body, None);
            let hout = compute_scene_recall(&hstore, Some(&emb), opts_for(query, Some(vec![kid])))
                .unwrap();
            assert_eq!(hout.mode, "hybrid");
            holdout_rows.push((query.to_string(), s_lex, hout.top_score, *relevant, *cross));
        }

        let fmt_arr = |arr: &[(f64, bool)]| -> String {
            let mut out = String::from("[\n");
            for chunk in arr.chunks(4) {
                let line: Vec<String> =
                    chunk.iter().map(|(v, l)| format!("({v:?}, {l})")).collect();
                out.push_str(&format!("    {},\n", line.join(", ")));
            }
            out.push(']');
            out
        };
        let mut lit_f = std::fs::File::create("/tmp/scene_arrays_literal.txt").unwrap();
        lit_f
            .write_all(
                format!(
                    "LEX={}\nHYB={}\n",
                    fmt_arr(&lex_samples),
                    fmt_arr(&hyb_samples)
                )
                .as_bytes(),
            )
            .unwrap();
        let payload = serde_json::json!({
            "lex_samples": lex_samples,
            "hyb_samples": hyb_samples,
            "holdout": holdout_rows,
        });
        let mut f = std::fs::File::create("/tmp/scene_calib_export.json").unwrap();
        f.write_all(serde_json::to_string_pretty(&payload).unwrap().as_bytes())
            .unwrap();

        for (name, samples) in [("lexical", &lex_samples), ("hybrid", &hyb_samples)] {
            println!("=== {name} fit grid ===");
            let pos_vals: Vec<f64> = samples.iter().filter(|s| s.1).map(|s| s.0).collect();
            let neg_vals: Vec<f64> = samples.iter().filter(|s| !s.1).map(|s| s.0).collect();
            let mut ps = pos_vals.clone();
            ps.sort_by(|a, b| a.total_cmp(b));
            let mut ns = neg_vals.clone();
            ns.sort_by(|a, b| a.total_cmp(b));
            println!(
                "pos min/p10/p50/max: {:.4}/{:.4}/{:.4}/{:.4}",
                ps[0],
                ps[ps.len() / 10],
                ps[ps.len() / 2],
                ps[ps.len() - 1]
            );
            println!(
                "neg min/p50/p90/max: {:.4}/{:.4}/{:.4}/{:.4}",
                ns[0],
                ns[ns.len() / 2],
                ns[ns.len() * 9 / 10],
                ns[ns.len() - 1]
            );
            for tr in [0.25, 0.28, 0.30, 0.32, 0.35] {
                for mc in [0.20, 0.25, 0.30, 0.35] {
                    let p = fit_calibration_profile(samples, tr, mc);
                    if p.theta_high > 1.0 {
                        continue;
                    }
                    let lpos = holdout_rows.iter().filter(|r| r.3).collect::<Vec<_>>();
                    let lneg = holdout_rows.iter().filter(|r| !r.3).collect::<Vec<_>>();
                    let score_of = |r: &(String, f64, f64, bool, bool)| {
                        if name == "lexical" {
                            r.1
                        } else {
                            r.2
                        }
                    };
                    let pos_pass = lpos.iter().filter(|r| score_of(r) >= p.theta_high).count();
                    let neg_pass = lneg.iter().filter(|r| score_of(r) >= p.theta_high).count();
                    let cross_total = lneg.iter().filter(|r| r.4).count();
                    let cross_below_low = lneg
                        .iter()
                        .filter(|r| r.4 && score_of(r) < p.theta_low)
                        .count();
                    println!(
                        "tr={tr:.2} mc={mc:.2} -> th={:.4} tl={:.4} pos_hold={}/{} neg_hold_pass={}/{} cross_below_tl={}/{}",
                        p.theta_high, p.theta_low, pos_pass, lpos.len(), neg_pass, lneg.len(), cross_below_low, cross_total
                    );
                }
            }
        }
        for r in &holdout_rows {
            println!(
                "HOLDOUT rel={} cross={} lex={:.4} hyb={:.4} q={}",
                r.3, r.4, r.1, r.2, r.0
            );
        }
    }

    /// 本机复核已嵌入的 hybrid 常量与 5101 实时打分一致（CI 无 5101 默认跳过）：
    /// `CARGO_TARGET_DIR=/tmp/gs-t-scene cargo test -p gswiki-engine --lib scene_recall::tests::verify_hybrid_samples_against_live_5101 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn verify_hybrid_samples_against_live_5101() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut kid_by_body: HashMap<&str, String> = HashMap::new();
        for (_, body, _) in CALIBRATION_PAIRS {
            if !kid_by_body.contains_key(body) {
                let kid = publish_assertion(&mut store, body);
                kid_by_body.insert(*body, kid);
            }
        }
        let cfg = crate::model::EmbeddingConfig {
            provider: "openai".to_owned(),
            base_url: "http://127.0.0.1:5101/v1".to_owned(),
            model: "qwen3-embedding-0.6b".to_owned(),
            dim: 1024,
            batch_size: 16,
            allow_remote: false,
            ..Default::default()
        };
        let emb = crate::model::openai::OpenAiEmbedder::new(&cfg, dir.path()).unwrap();
        VectorIndex::new(&store).refresh_with(&emb).unwrap();
        for (i, (query, body, _)) in CALIBRATION_PAIRS.iter().enumerate() {
            let kid = kid_by_body.get(body).unwrap().clone();
            let out =
                compute_scene_recall(&store, Some(&emb), opts_for(query, Some(vec![kid]))).unwrap();
            assert_eq!(out.mode, "hybrid");
            assert!(
                (out.top_score - CALIBRATION_SAMPLES_HYBRID[i].0).abs() < 1e-6,
                "hybrid sample {i} mismatch: live={} stored={}",
                out.top_score,
                CALIBRATION_SAMPLES_HYBRID[i].0
            );
        }

        let hdir = tempfile::tempdir().unwrap();
        let mut hstore = Store::open(hdir.path()).unwrap();
        let mut hkid_by_body: HashMap<&str, String> = HashMap::new();
        for (_, body, _, _) in HOLDOUT_CASES {
            if !hkid_by_body.contains_key(body) {
                let kid = publish_assertion(&mut hstore, body);
                hkid_by_body.insert(*body, kid);
            }
        }
        VectorIndex::new(&hstore).refresh_with(&emb).unwrap();
        let hp = default_calibration_profile("hybrid");
        let mut pos_fast = 0_usize;
        let mut pos_total = 0_usize;
        for (query, body, relevant, cross_scene) in HOLDOUT_CASES {
            let kid = hkid_by_body.get(body).unwrap().clone();
            let out = compute_scene_recall(&hstore, Some(&emb), opts_for(query, Some(vec![kid])))
                .unwrap();
            assert_eq!(out.mode, "hybrid");
            assert_eq!(
                out.result.should_inject,
                out.route == AbstainRoute::ProceedFast
            );
            if *relevant {
                pos_total += 1;
                if out.route == AbstainRoute::ProceedFast {
                    pos_fast += 1;
                    assert!(out.result.should_inject);
                } else {
                    println!(
                        "LIVE HYB pos not fast: top={} th={} q={}",
                        out.top_score, hp.theta_high, query
                    );
                }
            } else if *cross_scene {
                assert_eq!(out.route, AbstainRoute::NoReliableHit, "{query} -> {out:?}");
                assert!(!out.result.should_inject && out.result.injection.is_empty());
            } else {
                assert_ne!(out.route, AbstainRoute::ProceedFast);
                assert!(!out.result.should_inject);
            }
        }
        println!("LIVE HYB holdout ProceedFast pos = {pos_fast}/{pos_total}");
        assert_eq!(pos_fast, pos_total);
    }

    /// 生产白名单只读探针（手动运行，不修改库；根目录由 `GSWIKI_PROD_ROOT` 环境变量传入）：
    /// `GSWIKI_PROD_ROOT=<data_dir> cargo test -p gswiki-engine --lib scene_recall::tests::prod_allowlist_readonly_probes -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn prod_allowlist_readonly_probes() {
        let Ok(root) = std::env::var("GSWIKI_PROD_ROOT") else {
            println!("GSWIKI_PROD_ROOT not set, skip");
            return;
        };
        let root_path = std::path::PathBuf::from(root);
        let store = Store::open_read_only(&root_path).unwrap();
        let raw = std::fs::read_to_string(root_path.join("memory_allowlist.json")).unwrap();
        let allow_ids: Vec<String> = serde_json::from_str(&raw).unwrap();

        let cfg = crate::model::EmbeddingConfig {
            provider: "openai".to_owned(),
            base_url: "http://127.0.0.1:5101/v1".to_owned(),
            model: "qwen3-embedding-0.6b".to_owned(),
            dim: 1024,
            batch_size: 16,
            allow_remote: false,
            ..Default::default()
        };
        let emb = crate::model::openai::OpenAiEmbedder::new(&cfg, &root_path).unwrap();

        let probes = [
            "准备给港股账户下风控订单，提交前核对哪些风险配置和因子规则",
            "准备给港股账户下风控订单，提交前核对哪些风险和规则",
            "风控规则条件树截图里 OR 容器怎么配",
            "按需求单截图构造风控规则条件树",
            "需要用户做决策时怎么问",
            "记忆宫殿沉淀和 SM2 复习规则",
            "riskconfig edit-rule 灰度锁定怎么改",
        ];
        for q in probes {
            for mode_emb in [None, Some(&emb as &dyn crate::model::Embedder)] {
                let out =
                    compute_scene_recall(&store, mode_emb, opts_for(q, Some(allow_ids.clone())))
                        .unwrap();
                let ids: Vec<String> = out
                    .result
                    .hits
                    .iter()
                    .map(|h| h.knowledge_id.clone())
                    .collect();
                println!(
                    "PROD mode={} scene={} route={:?} inject={} top={:.4} n={} q={} hits={:?} reason={}",
                    out.mode,
                    out.scene.as_str(),
                    out.route,
                    out.result.should_inject,
                    out.top_score,
                    out.candidate_count,
                    q,
                    ids,
                    out.decision_reason
                );
            }
        }
    }
}
