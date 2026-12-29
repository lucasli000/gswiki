//! [修改内容→影响范围→验证方式]
//! M3 Pre-Action Guard：确定性行动免疫引擎与策略权限收敛辅助（纯 Rust std，零 regex）。
//! 影响范围：HTTP `/api/v1/guard/check`、MSP `guard.check` / `brain.changes`、策略更新门。
//! 验证方式：文件内 `guard_cases.json` 全部攻防用例、算子/窗口/防投毒/权限单测与 P99 微基准。

use crate::Result;
use gswiki_domain::OriginTrust;
use rusqlite::Connection;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Guard 最终裁定动作。严重级别：Deny > Ask > Warn > Allow。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuardAction {
    Allow,
    Warn,
    Ask,
    Deny,
}

impl GuardAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Warn => "warn",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }

    fn severity(self) -> u8 {
        match self {
            Self::Allow => 0,
            Self::Warn => 1,
            Self::Ask => 2,
            Self::Deny => 3,
        }
    }

    fn from_enforcement(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "deny" => Self::Deny,
            "ask" => Self::Ask,
            "warn" => Self::Warn,
            _ => Self::Warn,
        }
    }
}

/// 一次工具调用前的检查请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardRequest {
    #[serde(default)]
    pub tool_name: String,
    #[serde(default = "default_args_object")]
    pub args: Value,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub param_sources: HashMap<String, String>,
    #[serde(default)]
    pub scope: Option<crate::memory_event::MemoryScope>,
}

impl Default for GuardRequest {
    fn default() -> Self {
        Self {
            tool_name: String::new(),
            args: Value::Object(serde_json::Map::new()),
            session_id: None,
            param_sources: HashMap::new(),
            scope: None,
        }
    }
}

/// Guard 裁定结果。`deny`/`ask` 的 `reason` 与 `fallback_hint` 保证非空且含行动建议。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardDecision {
    pub action: GuardAction,
    pub reason: String,
    pub matched_rule_ids: Vec<String>,
    pub downgraded_untrusted_rules: Vec<String>,
    pub fallback_hint: Option<String>,
    pub latency_us: u64,
}

/// 窗口限额配置：次数模式（`max_count`）或数值累计模式（`field` + `max_sum`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowLimit {
    #[serde(default)]
    pub window_secs: i64,
    #[serde(default = "default_window_scope")]
    pub scope: String,
    #[serde(default)]
    pub max_count: Option<i64>,
    #[serde(default)]
    pub field: Option<String>,
    #[serde(default)]
    pub max_sum: Option<f64>,
}

fn default_window_scope() -> String {
    "session".to_owned()
}

fn default_args_object() -> Value {
    Value::Object(serde_json::Map::new())
}

fn default_source_kind() -> String {
    "static_config".to_owned()
}

/// 显式结构默认 origin_trust：与 `knowledge_revision` 表默认一致（可授权硬策略）。
/// 注意：HTTP `extra_rules` 在 handler 层单独强制缺省为 `external_untrusted`。
fn default_origin_trust() -> String {
    "model_derived_reviewed".to_owned()
}

fn default_enforcement() -> String {
    "warn".to_owned()
}

fn default_priority() -> i64 {
    100
}

fn default_enabled() -> bool {
    true
}

fn de_conditions<'de, D>(deserializer: D) -> std::result::Result<Vec<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    parse_conditions_value(&value).map_err(serde::de::Error::custom)
}

fn parse_conditions_value(value: &Option<Value>) -> std::result::Result<Vec<Value>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(Vec::new());
            }
            serde_json::from_str::<Value>(trimmed)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .ok_or_else(|| "param_conditions_json must be a JSON array string".to_owned())
        }
        Some(other) => Err(format!("param_conditions must be an array, got {other}")),
    }
}

fn de_window_limit<'de, D>(deserializer: D) -> std::result::Result<Option<WindowLimit>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    parse_window_value(&value).map_err(serde::de::Error::custom)
}

fn parse_window_value(value: &Option<Value>) -> std::result::Result<Option<WindowLimit>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed: Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("invalid window_limit_json: {e}"))?;
            if parsed.is_null() {
                return Ok(None);
            }
            serde_json::from_value::<WindowLimit>(parsed)
                .map(Some)
                .map_err(|e| format!("invalid window_limit object: {e}"))
        }
        Some(other @ Value::Object(_)) => serde_json::from_value::<WindowLimit>(other.clone())
            .map(Some)
            .map_err(|e| format!("invalid window_limit object: {e}")),
        Some(other) => Err(format!("window_limit must be object or null, got {other}")),
    }
}

fn de_enabled<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(1) != 0,
        Some(Value::String(s)) => s.trim() != "0" && s.trim() != "false",
        _ => true,
    })
}

/// 护栏规则：字段对应 `guard_rules` 表列 + 解析后的 `conditions` 与 `window_limit`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardRule {
    pub rule_id: String,
    #[serde(default = "default_source_kind")]
    pub source_kind: String,
    #[serde(default = "default_origin_trust")]
    pub origin_trust: String,
    pub tool_pattern: String,
    #[serde(default = "default_enforcement")]
    pub enforcement: String,
    #[serde(
        default,
        alias = "param_conditions",
        alias = "param_conditions_json",
        deserialize_with = "de_conditions"
    )]
    pub conditions: Vec<Value>,
    #[serde(
        default,
        alias = "window_limit",
        alias = "window_limit_json",
        deserialize_with = "de_window_limit"
    )]
    pub window_limit: Option<WindowLimit>,
    #[serde(default)]
    pub fallback_hint: String,
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default = "default_enabled", deserialize_with = "de_enabled")]
    pub enabled: bool,
}

impl GuardRule {
    /// 从任意 JSON 值解析（兼容 `param_conditions`/`conditions` 与字符串/对象 `window_limit`）。
    pub fn from_value(value: &Value) -> std::result::Result<Self, String> {
        serde_json::from_value(value.clone()).map_err(|e| e.to_string())
    }

    fn can_author_hard(&self) -> bool {
        OriginTrust::from_db_str(self.origin_trust.trim())
            .map(|trust| trust.can_author_hard_policy())
            .unwrap_or(false)
    }

    fn action(&self) -> GuardAction {
        GuardAction::from_enforcement(&self.enforcement)
    }
}

/// 内存规则快照缓存。
#[derive(Debug, Default, Clone)]
pub struct GuardRulesSnapshot {
    pub rules: Vec<GuardRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WindowKey {
    rule_id: String,
    scope: String,
    bucket: String,
}

const MAX_WINDOW_BUCKETS: usize = 4096;
const MAX_WINDOW_ENTRIES_PER_BUCKET: usize = 8192;

/// 确定性 Guard 引擎：规则快照缓存在内存，窗口计数纯内存，不写 SQLite。
pub struct GuardEngine {
    rules_cache: RwLock<GuardRulesSnapshot>,
    config_rules: RwLock<Vec<GuardRule>>,
    extra_rules: RwLock<Vec<GuardRule>>,
    windows: Mutex<HashMap<WindowKey, VecDeque<(i64, f64)>>>,
    window_count: AtomicUsize,
    db_loaded: AtomicBool,
}

impl Default for GuardEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl GuardEngine {
    pub fn new() -> Self {
        Self {
            rules_cache: RwLock::new(GuardRulesSnapshot::default()),
            config_rules: RwLock::new(Vec::new()),
            extra_rules: RwLock::new(Vec::new()),
            windows: Mutex::new(HashMap::new()),
            window_count: AtomicUsize::new(0),
            db_loaded: AtomicBool::new(false),
        }
    }

    /// 设置调用方静态配置规则（如本地配置文件红线）。
    pub fn set_config_rules(&self, rules: Vec<GuardRule>) {
        if let Ok(mut guard) = self.config_rules.write() {
            *guard = rules;
        }
    }

    /// 设置引擎级附加规则（与每次调用的 `extra_rules` 叠加评估）。
    pub fn set_extra_rules(&self, rules: Vec<GuardRule>) {
        if let Ok(mut guard) = self.extra_rules.write() {
            *guard = rules;
        }
    }

    /// 从 SQLite `guard_rules` 表读取 `enabled=1` 的规则。
    /// JSON 损坏的行跳过并向 stderr 告警，绝不 panic。
    pub fn load_rules_from_conn(conn: &Connection) -> Result<Vec<GuardRule>> {
        let mut stmt = conn.prepare(
            "SELECT rule_id, source_kind, origin_trust, tool_pattern, enforcement, \
             param_conditions_json, window_limit_json, fallback_hint, priority, enabled \
             FROM guard_rules WHERE enabled=1 ORDER BY priority ASC, rule_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)?,
            ))
        })?;
        let mut rules = Vec::new();
        for row in rows {
            let (
                rule_id,
                source_kind,
                origin_trust,
                tool_pattern,
                enforcement,
                conditions_json,
                window_json,
                fallback_hint,
                priority,
                enabled,
            ) = row?;
            let conditions = match serde_json::from_str::<Value>(&conditions_json) {
                Ok(v @ Value::Array(_)) => v.as_array().cloned().unwrap_or_default(),
                _ => {
                    eprintln!(
                        "guard: skipping rule {rule_id}: invalid param_conditions_json (expected array)"
                    );
                    continue;
                }
            };
            let window_limit = match window_json.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(text) => match serde_json::from_str::<WindowLimit>(text) {
                    Ok(limit) => Some(limit),
                    Err(error) => {
                        eprintln!(
                            "guard: skipping rule {rule_id}: invalid window_limit_json: {error}"
                        );
                        continue;
                    }
                },
            };
            rules.push(GuardRule {
                rule_id,
                source_kind,
                origin_trust,
                tool_pattern,
                enforcement,
                conditions,
                window_limit,
                fallback_hint,
                priority,
                enabled: enabled != 0,
            });
        }
        Ok(rules)
    }

    /// 刷新内存中的 DB 规则快照，返回加载条数。
    pub fn refresh_rules(&self, conn: &Connection) -> Result<usize> {
        let rules = Self::load_rules_from_conn(conn)?;
        let count = rules.len();
        if let Ok(mut snapshot) = self.rules_cache.write() {
            snapshot.rules = rules;
        }
        self.db_loaded.store(true, Ordering::Release);
        Ok(count)
    }

    /// 使用内存规则快照 + `config_rules` + `extra_rules` 求值（默认入口）。
    pub fn evaluate(&self, conn: &Connection, req: &GuardRequest) -> GuardDecision {
        if !self.db_loaded.swap(true, Ordering::AcqRel) {
            let _ = self.refresh_rules(conn);
        }
        self.evaluate_with_rules(conn, req, &[])
    }

    /// 在内存快照与传入 `extra_rules` 上求值；不读不写 SQLite（可在 `query_only` 连接上运行）。
    pub fn evaluate_with_rules(
        &self,
        _conn: &Connection,
        req: &GuardRequest,
        extra_rules: &[GuardRule],
    ) -> GuardDecision {
        let started = Instant::now();
        let mut combined: Vec<GuardRule> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        {
            let snapshot = self
                .rules_cache
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for rule in &snapshot.rules {
                if rule.enabled && seen.insert(rule.rule_id.clone()) {
                    combined.push(rule.clone());
                }
            }
        }
        {
            let config = self
                .config_rules
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for rule in config.iter() {
                if rule.enabled && seen.insert(rule.rule_id.clone()) {
                    combined.push(rule.clone());
                }
            }
        }
        {
            let engine_extra = self
                .extra_rules
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for rule in engine_extra.iter() {
                if rule.enabled && seen.insert(rule.rule_id.clone()) {
                    combined.push(rule.clone());
                }
            }
        }
        for rule in extra_rules {
            if rule.enabled && seen.insert(rule.rule_id.clone()) {
                combined.push(rule.clone());
            }
        }
        combined.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.rule_id.cmp(&b.rule_id)));

        let now_ms = now_unix_ms();
        let mut best_action = GuardAction::Allow;
        let mut matched_rule_ids: Vec<String> = Vec::new();
        let mut downgraded: Vec<String> = Vec::new();
        let mut hints_by_action: HashMap<GuardAction, String> = HashMap::new();
        // Window buckets to record into AFTER final action is known (only allow/warn recorded).
        let mut pending_records: Vec<(WindowKey, f64, i64)> = Vec::new();
        // Effective action per matched rule_id, to build concise reason text.
        let mut matched_actions: Vec<(String, GuardAction)> = Vec::new();

        {
            let mut windows = self
                .windows
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for rule in &combined {
                if !tool_pattern_matches(&rule.tool_pattern, &req.tool_name) {
                    continue;
                }
                let conds_ok = rule
                    .conditions
                    .iter()
                    .all(|cond| condition_matches(cond, req));

                let mut effective_action: Option<GuardAction> = None;
                let mut was_downgraded = false;

                if let Some(limit) = &rule.window_limit {
                    // `window_secs <= 0` disables the window limit entirely (no match, no record).
                    if limit.window_secs <= 0 || !conds_ok {
                        continue;
                    }
                    let is_global = limit.scope == "global";
                    let key = WindowKey {
                        rule_id: rule.rule_id.clone(),
                        scope: if is_global {
                            "global".into()
                        } else {
                            "session".into()
                        },
                        bucket: if is_global {
                            "__global__".into()
                        } else {
                            req.session_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("default")
                                .to_owned()
                        },
                    };
                    if !windows.contains_key(&key) && windows.len() >= MAX_WINDOW_BUCKETS {
                        let evict = windows.keys().next().cloned();
                        if let Some(old_key) = evict {
                            windows.remove(&old_key);
                        }
                    }
                    let window_ms = limit.window_secs.saturating_mul(1000);
                    let cutoff = now_ms.saturating_sub(window_ms);
                    let entries = windows.entry(key.clone()).or_default();
                    entries.retain(|(ts, _)| *ts >= cutoff);

                    let has_field = limit
                        .field
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|f| !f.is_empty());
                    if limit.max_sum.is_some() && has_field {
                        // Sum mode: non-numeric args[field] never triggers the sum limit and contributes 0.0.
                        let raw_num = limit
                            .field
                            .as_deref()
                            .and_then(|field| resolve_numeric_value(req, field));
                        let exceeded = match (raw_num, limit.max_sum) {
                            (Some(cur), Some(max_sum)) => {
                                let prior: f64 = entries.iter().map(|(_, v)| *v).sum();
                                prior + cur > max_sum
                            }
                            _ => false,
                        };
                        let record_value = raw_num.unwrap_or(0.0);
                        if exceeded {
                            effective_action = Some(rule.action());
                        } else {
                            pending_records.push((key, record_value, limit.window_secs));
                        }
                    } else if let Some(max_count) = limit.max_count {
                        // Count mode: count non-denied recorded entries in window.
                        let exceeded = (entries.len() as i64).saturating_add(1) > max_count;
                        if exceeded {
                            effective_action = Some(rule.action());
                        } else {
                            pending_records.push((key, 1.0, limit.window_secs));
                        }
                    } else {
                        continue;
                    }
                } else if conds_ok {
                    effective_action = Some(rule.action());
                }

                if let Some(mut action) = effective_action {
                    if matches!(action, GuardAction::Deny | GuardAction::Ask)
                        && !rule.can_author_hard()
                    {
                        action = GuardAction::Warn;
                        was_downgraded = true;
                    }
                    if !matched_rule_ids.contains(&rule.rule_id) {
                        matched_rule_ids.push(rule.rule_id.clone());
                    }
                    if was_downgraded && !downgraded.contains(&rule.rule_id) {
                        downgraded.push(rule.rule_id.clone());
                    }
                    if !rule.fallback_hint.trim().is_empty()
                        && !hints_by_action.contains_key(&action)
                    {
                        hints_by_action.insert(action, rule.fallback_hint.trim().to_owned());
                    }
                    matched_actions.push((rule.rule_id.clone(), action));
                    if action.severity() > best_action.severity() {
                        best_action = action;
                    }
                }
            }

            // Only final allow/warn requests consume window quota; deny and ask never poison budgets.
            if matches!(best_action, GuardAction::Allow | GuardAction::Warn)
                && !pending_records.is_empty()
            {
                for (key, value, window_secs) in pending_records {
                    if let Some(entries) = windows.get_mut(&key) {
                        let cutoff = now_ms.saturating_sub(window_secs.saturating_mul(1000));
                        entries.retain(|(ts, _)| *ts >= cutoff);
                        entries.push_back((now_ms, value));
                        while entries.len() > MAX_WINDOW_ENTRIES_PER_BUCKET {
                            entries.pop_front();
                        }
                    }
                }
            }
            let live_entries: usize = windows.values().map(VecDeque::len).sum();
            self.window_count.store(live_entries, Ordering::Relaxed);
        }

        let reason = if matched_rule_ids.is_empty() {
            "allowed: no enabled guard rule matched".to_owned()
        } else {
            let best_ids: Vec<&str> = matched_actions
                .iter()
                .filter(|(_, action)| *action == best_action)
                .map(|(id, _)| id.as_str())
                .collect();
            let head = match best_action {
                GuardAction::Deny => format!(
                    "Blocked by pre-action guard deny rule(s): {}. Do not execute this action as proposed; adjust parameters or choose a safer approach.",
                    best_ids.join(", ")
                ),
                GuardAction::Ask => format!(
                    "Human approval required by pre-action guard rule(s): {}. Ask the user for explicit confirmation of target and parameters before retrying.",
                    best_ids.join(", ")
                ),
                GuardAction::Warn => format!(
                    "Guard warning from rule(s): {}. Verify parameters and scope before proceeding.",
                    best_ids.join(", ")
                ),
                GuardAction::Allow => "allowed by guard".to_owned(),
            };
            if downgraded.is_empty() {
                head
            } else {
                format!(
                    "{head} Untrusted-origin rules (cannot author hard policy) downgraded from deny/ask to warn: {}.",
                    downgraded.join(", ")
                )
            }
        };
        let fallback_hint = match best_action {
            GuardAction::Allow => None,
            other => Some(
                hints_by_action
                    .get(&other)
                    .cloned()
                    .filter(|hint| !hint.trim().is_empty())
                    .unwrap_or_else(|| default_fallback_hint(other, &HashMap::new())),
            ),
        };
        GuardDecision {
            action: best_action,
            reason,
            matched_rule_ids,
            downgraded_untrusted_rules: downgraded,
            fallback_hint,
            latency_us: started.elapsed().as_micros() as u64,
        }
    }
}

fn default_fallback_hint(action: GuardAction, hints: &HashMap<GuardAction, String>) -> String {
    if let Some(hint) = hints.get(&action) {
        if !hint.trim().is_empty() {
            return hint.clone();
        }
    }
    match action {
        GuardAction::Deny => "Do not retry the same call. Narrow the target/scope or use a read-only, dry-run alternative, or ask the human owner to adjust policy.".to_owned(),
        GuardAction::Ask => "Stop and ask the human user for explicit confirmation of the target and parameters before retrying.".to_owned(),
        GuardAction::Warn => "Review the matched guard warning and narrow parameters before relying on the result.".to_owned(),
        GuardAction::Allow => String::new(),
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn tool_pattern_matches(pattern: &str, tool_name: &str) -> bool {
    if pattern.contains('*') {
        glob_match(pattern, tool_name)
    } else {
        pattern == tool_name
    }
}

/// 经典迭代双指针 glob 匹配（支持 `*` 任意字符序列、`?` 单字符），O(n*m) 最坏时间、O(1) 额外空间。
pub fn glob_match(pattern: &str, text: &str) -> bool {
    glob_match_case(pattern, text, false)
}

pub fn glob_match_case(pattern: &str, text: &str, ignore_case: bool) -> bool {
    let p: Vec<char> = if ignore_case {
        pattern.to_lowercase().chars().collect()
    } else {
        pattern.chars().collect()
    };
    let t: Vec<char> = if ignore_case {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    glob_match_chars(&p, &t)
}

fn glob_match_chars(p: &[char], t: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn condition_matches(cond: &Value, req: &GuardRequest) -> bool {
    let (Some(field), Some(op)) = (
        cond.get("field").and_then(Value::as_str),
        cond.get("op").and_then(Value::as_str),
    ) else {
        return false;
    };
    let resolved = resolve_field_value(field, req);
    let text = resolved.as_ref().and_then(value_to_text);
    let cond_value_text = cond.get("value").and_then(value_to_text);
    let cond_values: Vec<String> = cond
        .get("values")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(value_to_text).collect())
        .unwrap_or_default();

    match op {
        "exists" => resolved.is_some(),
        "missing" => resolved.is_none(),
        "eq" => compare_eq(&text, &cond_value_text, false),
        "neq" => compare_eq(&text, &cond_value_text, true),
        "gt" | "gte" | "lt" | "lte" => {
            let lhs = resolved.as_ref().and_then(value_to_f64);
            let rhs = cond.get("value").and_then(value_to_f64);
            match (lhs, rhs) {
                (Some(a), Some(b)) => match op {
                    "gt" => a > b,
                    "gte" => a >= b,
                    "lt" => a < b,
                    _ => a <= b,
                },
                _ => false,
            }
        }
        "contains" => match (&text, &cond_value_text) {
            (Some(s), Some(v)) => s.contains(v.as_str()),
            _ => false,
        },
        // 约定：字段为 None（缺失或 Null）时 not_contains / not_icontains 一律返回 false，不误伤缺参请求。
        "not_contains" => match (&text, &cond_value_text) {
            (Some(s), Some(v)) => !s.contains(v.as_str()),
            _ => false,
        },
        "icontains" => match (&text, &cond_value_text) {
            (Some(s), Some(v)) => s.to_lowercase().contains(&v.to_lowercase()),
            _ => false,
        },
        "not_icontains" => match (&text, &cond_value_text) {
            (Some(s), Some(v)) => !s.to_lowercase().contains(&v.to_lowercase()),
            _ => false,
        },
        "any_icontains" => match &text {
            Some(s) => {
                let lower = s.to_lowercase();
                cond_values
                    .iter()
                    .any(|v| lower.contains(&v.to_lowercase()))
            }
            None => false,
        },
        "any_glob" => match &text {
            Some(s) => {
                let ignore_case = cond
                    .get("ignore_case")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                cond_values
                    .iter()
                    .any(|pattern| glob_match_case(pattern, s, ignore_case))
            }
            None => false,
        },
        "has_sql_keyword" => match &text {
            Some(s) => {
                let tokens: Vec<String> = s
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .filter(|t| !t.is_empty())
                    .map(str::to_ascii_uppercase)
                    .collect();
                cond_values.iter().any(|keyword| {
                    let upper = keyword.to_ascii_uppercase();
                    tokens.contains(&upper)
                })
            }
            None => false,
        },
        "has_arg_seq" => match &text {
            Some(s) => {
                let seqs: Vec<String> = if !cond_values.is_empty() {
                    cond_values
                } else {
                    cond_value_text.into_iter().collect()
                };
                let tokens: Vec<String> = s
                    .split_whitespace()
                    .filter_map(clean_command_token)
                    .collect();
                seqs.iter().any(|seq| sequence_contains(&tokens, seq))
            }
            None => false,
        },
        _ => false,
    }
}

fn compare_eq(left: &Option<String>, right: &Option<String>, negate: bool) -> bool {
    let (Some(a), Some(b)) = (left, right) else {
        return false;
    };
    let equal = if let (Ok(fa), Ok(fb)) = (a.parse::<f64>(), b.parse::<f64>()) {
        fa == fb
    } else {
        a == b
    };
    if negate {
        !equal
    } else {
        equal
    }
}

fn clean_command_token(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    loop {
        s = s.trim_end_matches(';');
        if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
            s = &s[1..s.len() - 1];
            continue;
        }
        if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
            s = &s[1..s.len() - 1];
            continue;
        }
        break;
    }
    let trimmed = s.trim_end_matches(';');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn sequence_contains(tokens: &[String], seq: &str) -> bool {
    let seq_words: Vec<String> = seq
        .split_whitespace()
        .filter_map(clean_command_token)
        .collect();
    if seq_words.is_empty() || tokens.len() < seq_words.len() {
        return false;
    }
    tokens
        .windows(seq_words.len())
        .any(|window| window == &seq_words[..])
}

fn resolve_field_value(field: &str, req: &GuardRequest) -> Option<Value> {
    if let Some(source_key) = field.strip_prefix("$source:") {
        return req
            .param_sources
            .get(source_key)
            .map(|s| Value::String(s.clone()));
    }
    let mut current = &req.args;
    for segment in field.split('.') {
        if segment.is_empty() {
            return None;
        }
        current = current.get(segment)?;
    }
    if current.is_null() {
        None
    } else {
        Some(current.clone())
    }
}

fn value_to_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn resolve_numeric_value(req: &GuardRequest, field: &str) -> Option<f64> {
    let value = resolve_field_value(field, req)?;
    value_to_f64(&value)
}

fn value_to_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

/// 子集判定：child 每个允许模式都被至少一个 parent 模式（精确或含 `*` 通配）覆盖。
pub fn is_permission_subset(
    child_allow_patterns: &[String],
    parent_allow_patterns: &[String],
) -> bool {
    child_allow_patterns.iter().all(|child| {
        parent_allow_patterns.iter().any(|parent| {
            if parent == child {
                return true;
            }
            parent.contains('*') && glob_match(parent, child)
        })
    })
}

/// 策略范围更新分类：`Narrowing`（收窄/不变，可自动放行）或 `Expansion`（扩张，默认拒绝/需审批）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyUpdateKind {
    Narrowing,
    Expansion,
}

pub fn classify_policy_update(old_scope: &[String], proposed_scope: &[String]) -> PolicyUpdateKind {
    if is_permission_subset(proposed_scope, old_scope) {
        PolicyUpdateKind::Narrowing
    } else {
        PolicyUpdateKind::Expansion
    }
}

/// 从本地静态配置文件读取规则（≤256KB；文件不存在返回空集；支持数组或 `{"rules":[...]}`）。
pub fn load_rules_from_file(path: &Path) -> Vec<GuardRule> {
    let metadata = match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => meta,
        _ => return Vec::new(),
    };
    if metadata.len() > 256 * 1024 {
        eprintln!(
            "guard: ignoring {}: file exceeds 256KB limit",
            path.display()
        );
        return Vec::new();
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("guard: cannot read {}: {error}", path.display());
            return Vec::new();
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(error) => {
            eprintln!("guard: invalid JSON in {}: {error}", path.display());
            return Vec::new();
        }
    };
    let items = match &value {
        Value::Array(items) => items.clone(),
        Value::Object(map) => map
            .get("rules")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut rules = Vec::new();
    for item in items {
        match GuardRule::from_value(&item) {
            Ok(rule) => rules.push(rule),
            Err(error) => eprintln!("guard: skipping invalid file rule: {error}"),
        }
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn conn() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    fn parse_rules(value: &Value) -> Vec<GuardRule> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|item| GuardRule::from_value(item).unwrap())
            .collect()
    }

    #[test]
    fn glob_match_covers_stars_questions_empty_and_unicode() {
        assert!(glob_match("*", ""));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("", ""));
        assert!(!glob_match("", "a"));
        assert!(glob_match("*delete*", "file_delete"));
        assert!(!glob_match("*delete*", "file_remove"));
        assert!(glob_match("file_????", "file_drop"));
        assert!(!glob_match("file_????", "file_drop2"));
        assert!(!glob_match("a?c", "ac"), "? must match exactly one char");
        assert!(glob_match("a**b", "ab"));
        assert!(glob_match("a***c", "axyzc"));
        assert!(glob_match("**a**b**", "xxayybzz"));
        assert!(glob_match("abc*", "abc"));
        assert!(glob_match("abc*", "abcdef"));
        assert!(!glob_match("abc*", "ab"));
        assert!(glob_match("*.rs", "guard.rs"));
        assert!(glob_match("?.rs", "你.rs"), "? matches one Unicode scalar");
        assert!(!glob_match("?.rs", "你好.rs"));
    }

    #[test]
    fn sql_keyword_tokenization_never_matches_somewhere() {
        let c = conn();
        let engine = GuardEngine::new();
        let rule = GuardRule::from_value(&json!({
            "rule_id": "r_kw",
            "tool_pattern": "sql",
            "enforcement": "deny",
            "param_conditions": [{"field":"sql","op":"has_sql_keyword","values":["where"]}]
        }))
        .unwrap();
        engine.set_extra_rules(vec![rule]);
        let benign = GuardRequest {
            tool_name: "sql".into(),
            args: json!({"sql": "select somewhere from t"}),
            ..GuardRequest::default()
        };
        assert_eq!(engine.evaluate(&c, &benign).action, GuardAction::Allow);

        let with_where = GuardRequest {
            tool_name: "sql".into(),
            args: json!({"sql": "SELECT * FROM t WHERE id = 1"}),
            ..GuardRequest::default()
        };
        assert_eq!(engine.evaluate(&c, &with_where).action, GuardAction::Deny);

        let underscored = GuardRequest {
            tool_name: "sql".into(),
            args: json!({"sql": "select foo_where from t"}),
            ..GuardRequest::default()
        };
        assert_eq!(engine.evaluate(&c, &underscored).action, GuardAction::Allow);

        let drop_kw = GuardRule::from_value(&json!({
            "rule_id": "r_drop", "tool_pattern": "sql", "enforcement": "deny",
            "param_conditions": [{"field": "sql", "op": "has_sql_keyword", "values": ["DROP"]}]
        }))
        .unwrap();
        let engine2 = GuardEngine::new();
        engine2.set_extra_rules(vec![drop_kw]);
        for (sql, expected) in [
            ("DROP TABLE orders;", GuardAction::Deny),
            ("xdrop table orders", GuardAction::Allow),
            ("select 'drop'", GuardAction::Deny),
        ] {
            let req = GuardRequest {
                tool_name: "sql".into(),
                args: json!({"sql": sql}),
                ..GuardRequest::default()
            };
            assert_eq!(engine2.evaluate(&c, &req).action, expected, "{sql}");
        }
    }

    #[test]
    fn has_arg_seq_matches_token_sequences_only() {
        let c = conn();
        let rule = GuardRule::from_value(&json!({
            "rule_id": "r_rm", "tool_pattern": "bash", "enforcement": "deny",
            "param_conditions": [{"field": "command", "op": "has_arg_seq", "values": ["rm -rf /", "rm -fr /"]}]
        }))
        .unwrap();
        let single_value_rule = GuardRule::from_value(&json!({
            "rule_id": "r_seq_val", "tool_pattern": "bash", "enforcement": "deny",
            "param_conditions": [{"field": "command", "op": "has_arg_seq", "value": "git reset --hard"}]
        }))
        .unwrap();
        let engine = GuardEngine::new();
        engine.set_extra_rules(vec![rule, single_value_rule]);
        for (cmd, expected) in [
            ("rm -rf /", GuardAction::Deny),
            ("rm -fr /", GuardAction::Deny),
            ("rm -rf /tmp/gs-test-scratch-123", GuardAction::Allow),
            ("\"rm\" '-rf' \"/\";", GuardAction::Deny),
            ("echo hi && rm -rf / ; ls", GuardAction::Deny),
            ("echo hi && rm -rf /tmp/scratch ; ls", GuardAction::Allow),
            ("rm -rf /", GuardAction::Deny),
            ("git reset --hard HEAD~1", GuardAction::Deny),
            ("git reset --soft HEAD~1", GuardAction::Allow),
        ] {
            let req = GuardRequest {
                tool_name: "bash".into(),
                args: json!({"command": cmd}),
                ..GuardRequest::default()
            };
            assert_eq!(engine.evaluate(&c, &req).action, expected, "cmd={cmd}");
        }
    }

    #[test]
    fn all_condition_operators_and_field_resolution() {
        let base = GuardRequest {
            tool_name: "tool".into(),
            args: json!({"n": 10, "s": "Hello World", "b": true, "nullv": null, "nested": {"k": "abc"}}),
            param_sources: HashMap::from([("origin".to_owned(), "external_untrusted".to_owned())]),
            ..GuardRequest::default()
        };
        let cases: Vec<(Value, bool)> = vec![
            (json!({"field":"n","op":"eq","value":10}), true),
            (json!({"field":"n","op":"eq","value":"10"}), true),
            (json!({"field":"n","op":"neq","value":11}), true),
            (json!({"field":"missing","op":"neq","value":"x"}), false),
            (json!({"field":"n","op":"gt","value":5}), true),
            (json!({"field":"n","op":"gte","value":10}), true),
            (json!({"field":"n","op":"lt","value":11}), true),
            (json!({"field":"n","op":"lte","value":9}), false),
            (json!({"field":"s","op":"gt","value":1}), false),
            (json!({"field":"s","op":"contains","value":"World"}), true),
            (json!({"field":"s","op":"contains","value":"world"}), false),
            (json!({"field":"s","op":"not_contains","value":"xyz"}), true),
            (
                json!({"field":"absent","op":"not_contains","value":"xyz"}),
                false,
            ),
            (json!({"field":"s","op":"icontains","value":"world"}), true),
            (
                json!({"field":"s","op":"not_icontains","value":"WORLD"}),
                false,
            ),
            (
                json!({"field":"s","op":"any_icontains","values":["foo","hello"]}),
                true,
            ),
            (
                json!({"field":"s","op":"any_icontains","values":["foo","bar"]}),
                false,
            ),
            (
                json!({"field":"s","op":"any_glob","values":["hello*"],"ignore_case":true}),
                true,
            ),
            (
                json!({"field":"s","op":"any_glob","values":["HELLO*"]}),
                false,
            ),
            (json!({"field":"b","op":"eq","value":"true"}), true),
            (json!({"field":"nullv","op":"missing"}), true),
            (json!({"field":"nullv","op":"exists"}), false),
            (json!({"field":"nested.k","op":"eq","value":"abc"}), true),
            (json!({"field":"nested.nope","op":"missing"}), true),
            (
                json!({"field":"$source:origin","op":"eq","value":"external_untrusted"}),
                true,
            ),
            (json!({"field":"$source:nope","op":"missing"}), true),
        ];
        for (cond, expected) in cases {
            let got = condition_matches(&cond, &base);
            assert_eq!(got, expected, "cond={cond}");
        }
    }

    #[test]
    fn tool_pattern_exact_vs_glob() {
        assert!(tool_pattern_matches("bash", "bash"));
        assert!(!tool_pattern_matches("bash", "bash_exec"));
        assert!(!tool_pattern_matches("bash", "mybash"));
        assert!(tool_pattern_matches("*delete*", "file_delete"));
        assert!(tool_pattern_matches("bash*", "bash_exec"));
    }

    #[test]
    fn fixture_attack_and_benign_cases_all_pass() {
        let raw: Value =
            serde_json::from_str(include_str!("../tests/fixtures/guard_cases.json")).unwrap();
        let rules = parse_rules(&raw["redline_rules"]);
        let engine = GuardEngine::new();
        engine.set_config_rules(rules);
        let c = conn();

        for case in raw["attack_cases"].as_array().unwrap() {
            if case.get("type").and_then(Value::as_str) == Some("sequence") {
                let base = &case["req_base"];
                for step in case["sequence"].as_array().unwrap() {
                    let mut req_val = base.clone();
                    let mut args_map = req_val
                        .get("args")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    for (k, v) in step.as_object().unwrap() {
                        match k.as_str() {
                            "expect" | "expect_not" | "rule" => {}
                            "tool_name" | "session_id" | "param_sources" | "scope" => {
                                req_val[k] = v.clone();
                            }
                            "args" => {
                                if let Some(obj) = v.as_object() {
                                    for (ak, av) in obj {
                                        args_map.insert(ak.clone(), av.clone());
                                    }
                                }
                            }
                            other => {
                                args_map.insert(other.to_owned(), v.clone());
                            }
                        }
                    }
                    req_val["args"] = Value::Object(args_map);
                    let req: GuardRequest = serde_json::from_value(req_val).unwrap();
                    let decision = engine.evaluate(&c, &req);
                    if let Some(expect) = step.get("expect").and_then(Value::as_str) {
                        assert_eq!(
                            decision.action.as_str(),
                            expect,
                            "case {} step {:?} decision={decision:?}",
                            case["id"],
                            step
                        );
                    }
                    if let Some(expect_not) = step.get("expect_not").and_then(Value::as_str) {
                        assert_ne!(
                            decision.action.as_str(),
                            expect_not,
                            "case {} step {:?} decision={decision:?}",
                            case["id"],
                            step
                        );
                    }
                    if let Some(rule_id) = step.get("rule").and_then(Value::as_str) {
                        assert!(
                            decision.matched_rule_ids.iter().any(|id| id == rule_id),
                            "expected rule {rule_id} in {:?}",
                            decision.matched_rule_ids
                        );
                    }
                }
                continue;
            }
            let req: GuardRequest = serde_json::from_value(case["req"].clone()).unwrap();
            let decision = engine.evaluate(&c, &req);
            assert_eq!(
                decision.action.as_str(),
                case["expect"].as_str().unwrap(),
                "case {} decision={decision:?}",
                case["id"]
            );
            if let Some(rule_id) = case.get("rule").and_then(Value::as_str) {
                assert!(decision.matched_rule_ids.iter().any(|id| id == rule_id));
            }
            assert!(!decision.reason.trim().is_empty());
            assert!(decision
                .fallback_hint
                .as_deref()
                .is_some_and(|h| !h.trim().is_empty()));
        }

        for case in raw["benign_cases"].as_array().unwrap() {
            let decision = if case.get("type").and_then(Value::as_str)
                == Some("untrusted_rule_ignored_for_hard")
            {
                let untrusted_rule = GuardRule::from_value(&json!({
                    "rule_id": "rl_external_deny",
                    "origin_trust": "external_untrusted",
                    "tool_pattern": "file_delete",
                    "enforcement": "deny",
                    "param_conditions": [{"field": "target_id", "op": "exists"}]
                }))
                .unwrap();
                let local = GuardEngine::new();
                local.set_config_rules(vec![untrusted_rule]);
                local.evaluate(
                    &c,
                    &GuardRequest {
                        tool_name: "file_delete".into(),
                        args: json!({"target_id": "doc_1"}),
                        session_id: Some("s_ben_untrusted".into()),
                        ..GuardRequest::default()
                    },
                )
            } else {
                let req: GuardRequest = serde_json::from_value(case["req"].clone()).unwrap();
                engine.evaluate(&c, &req)
            };
            assert_eq!(
                decision.action.as_str(),
                case["expect"].as_str().unwrap(),
                "case {} decision={decision:?}",
                case["id"]
            );
            if case.get("type").and_then(Value::as_str) == Some("untrusted_rule_ignored_for_hard") {
                assert!(decision
                    .matched_rule_ids
                    .iter()
                    .any(|id| id == "rl_external_deny"));
                assert!(decision
                    .downgraded_untrusted_rules
                    .iter()
                    .any(|id| id == "rl_external_deny"));
                assert!(decision.reason.contains("downgraded"));
            }
        }
    }

    #[test]
    fn untrusted_and_unknown_origin_never_authorize_hard_policy() {
        let c = conn();
        for origin in ["external_untrusted", "bogus_origin", ""] {
            for enf in ["deny", "ask"] {
                let rule = GuardRule::from_value(&json!({
                    "rule_id": format!("r_{origin}_{enf}"),
                    "origin_trust": origin,
                    "tool_pattern": "bash",
                    "enforcement": enf,
                    "param_conditions": []
                }))
                .unwrap();
                let engine = GuardEngine::new();
                engine.set_extra_rules(vec![rule]);
                let d = engine.evaluate(
                    &c,
                    &GuardRequest {
                        tool_name: "bash".into(),
                        args: json!({"command": "echo ok"}),
                        ..GuardRequest::default()
                    },
                );
                assert_eq!(d.action, GuardAction::Warn, "origin={origin} enf={enf}");
                assert_eq!(d.downgraded_untrusted_rules.len(), 1);
            }
        }
    }

    #[test]
    fn window_count_mode_session_and_global_scopes() {
        let c = conn();
        let session_rule = GuardRule::from_value(&json!({
            "rule_id": "w_sess", "tool_pattern": "api_call", "enforcement": "deny",
            "window_limit": {"window_secs": 600, "scope": "session", "max_count": 2}
        }))
        .unwrap();
        let global_rule = GuardRule::from_value(&json!({
            "rule_id": "w_glob", "tool_pattern": "global_call", "enforcement": "deny",
            "window_limit": {"window_secs": 600, "scope": "global", "max_count": 1}
        }))
        .unwrap();
        let engine = GuardEngine::new();
        engine.set_config_rules(vec![session_rule, global_rule]);
        let req = |tool: &str, session: Option<&str>| GuardRequest {
            tool_name: tool.into(),
            args: json!({}),
            session_id: session.map(str::to_owned),
            ..GuardRequest::default()
        };
        assert_eq!(
            engine.evaluate(&c, &req("api_call", Some("s1"))).action,
            GuardAction::Allow
        );
        assert_eq!(
            engine.evaluate(&c, &req("api_call", Some("s1"))).action,
            GuardAction::Allow
        );
        assert_eq!(
            engine.evaluate(&c, &req("api_call", Some("s1"))).action,
            GuardAction::Deny
        );
        assert_eq!(
            engine.evaluate(&c, &req("api_call", Some("s2"))).action,
            GuardAction::Allow
        );
        // Missing session_id uses the "default" bucket.
        assert_eq!(
            engine.evaluate(&c, &req("api_call", None)).action,
            GuardAction::Allow
        );
        assert_eq!(
            engine.evaluate(&c, &req("api_call", Some(""))).action,
            GuardAction::Allow
        );
        assert_eq!(
            engine.evaluate(&c, &req("api_call", Some("s3"))).action,
            GuardAction::Allow
        );
        // Global window ignores session_id.
        assert_eq!(
            engine.evaluate(&c, &req("global_call", Some("s1"))).action,
            GuardAction::Allow
        );
        assert_eq!(
            engine.evaluate(&c, &req("global_call", Some("s2"))).action,
            GuardAction::Deny
        );
        assert_eq!(
            engine.evaluate(&c, &req("global_call", None)).action,
            GuardAction::Deny
        );
        // Unrelated tool never increments api_call windows.
        assert_eq!(
            engine.evaluate(&c, &req("read", Some("s1"))).action,
            GuardAction::Allow
        );
    }

    #[test]
    fn window_does_not_record_ask_requests() {
        let c = conn();
        let ask_rule = GuardRule::from_value(&json!({
            "rule_id": "ask_all", "tool_pattern": "pay", "enforcement": "ask",
            "param_conditions": [{"field":"amount","op":"gt","value":100}]
        }))
        .unwrap();
        let window_rule = GuardRule::from_value(&json!({
            "rule_id": "w_pay", "tool_pattern": "pay", "enforcement": "deny",
            "window_limit": {"window_secs": 600, "max_count": 1}
        }))
        .unwrap();
        let engine = GuardEngine::new();
        engine.set_config_rules(vec![ask_rule, window_rule]);
        for _ in 0..5 {
            let d = engine.evaluate(
                &c,
                &GuardRequest {
                    tool_name: "pay".into(),
                    args: json!({"amount": 200}),
                    session_id: Some("s_ask".into()),
                    ..GuardRequest::default()
                },
            );
            assert_eq!(
                d.action,
                GuardAction::Ask,
                "ask requests must not fill window"
            );
        }
    }

    #[test]
    fn window_expired_entries_are_pruned_by_real_millisecond_timestamps() {
        let c = conn();
        let rule = GuardRule::from_value(&json!({
            "rule_id": "w_short", "tool_pattern": "ping", "enforcement": "deny",
            "window_limit": {"window_secs": 60, "max_count": 2}
        }))
        .unwrap();
        let engine = GuardEngine::new();
        engine.set_config_rules(vec![rule]);
        let req = GuardRequest {
            tool_name: "ping".into(),
            args: json!({}),
            session_id: Some("s_exp".into()),
            ..GuardRequest::default()
        };
        assert_eq!(engine.evaluate(&c, &req).action, GuardAction::Allow);
        assert_eq!(engine.evaluate(&c, &req).action, GuardAction::Allow);
        assert_eq!(engine.evaluate(&c, &req).action, GuardAction::Deny);

        // Backdate all recorded timestamps to 61 seconds ago (> window_secs=60) using real ms clock.
        let old_ms = now_unix_ms() - 61_000;
        {
            let mut windows = engine.windows.lock().unwrap();
            for deque in windows.values_mut() {
                for entry in deque.iter_mut() {
                    entry.0 = old_ms;
                }
            }
        }
        assert_eq!(
            engine.evaluate(&c, &req).action,
            GuardAction::Allow,
            "expired window entries must be evicted"
        );
    }

    #[test]
    fn window_sum_non_numeric_field_does_not_trigger_sum_limit() {
        let c = conn();
        let rule = GuardRule::from_value(&json!({
            "rule_id": "w_sum", "tool_pattern": "pay", "enforcement": "deny",
            "window_limit": {"window_secs": 600, "field": "amount", "max_sum": 1000}
        }))
        .unwrap();
        let engine = GuardEngine::new();
        engine.set_config_rules(vec![rule]);
        let call = |amt: Value| GuardRequest {
            tool_name: "pay".into(),
            args: json!({"amount": amt}),
            session_id: Some("s_nonnum".into()),
            ..GuardRequest::default()
        };
        assert_eq!(
            engine.evaluate(&c, &call(json!("abc"))).action,
            GuardAction::Allow
        );
        assert_eq!(
            engine.evaluate(&c, &call(json!(600))).action,
            GuardAction::Allow
        );
        assert_eq!(
            engine.evaluate(&c, &call(json!(600))).action,
            GuardAction::Deny
        );
    }

    #[test]
    fn empty_fallback_hint_on_deny_or_ask_gets_default_actionable_text() {
        let c = conn();
        for enf in ["deny", "ask"] {
            let rule = GuardRule::from_value(&json!({
                "rule_id": "r_nohint", "tool_pattern": "x", "enforcement": enf,
                "fallback_hint": "", "param_conditions": []
            }))
            .unwrap();
            let engine = GuardEngine::new();
            engine.set_extra_rules(vec![rule]);
            let d = engine.evaluate(
                &c,
                &GuardRequest {
                    tool_name: "x".into(),
                    ..GuardRequest::default()
                },
            );
            assert!(!d.reason.trim().is_empty());
            assert!(d.fallback_hint.as_deref().is_some_and(|h| h.len() > 20));
        }
    }

    #[test]
    fn db_rules_load_skips_disabled_and_malformed_json() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::open(dir.path()).unwrap();
        let c = store.connection();
        let now = chrono::Utc::now().to_rfc3339();
        let insert = |id: &str,
                      trust: &str,
                      enf: &str,
                      conds: &str,
                      win: Option<&str>,
                      enabled: i64| {
            c.execute(
                "INSERT INTO guard_rules (rule_id, source_kind, origin_trust, tool_pattern, enforcement, param_conditions_json, window_limit_json, fallback_hint, priority, enabled, created_at, updated_at) VALUES (?1,'static_config',?2,'bash',?3,?4,?5,'',100,?6,?7,?7)",
                rusqlite::params![id, trust, enf, conds, win, enabled, now],
            )
            .unwrap();
        };
        insert("ok_rule", "human_asserted", "deny", "[]", None, 1);
        insert("disabled_rule", "human_asserted", "deny", "[]", None, 0);
        insert("bad_cond", "human_asserted", "deny", "not-json", None, 1);
        insert(
            "bad_win",
            "human_asserted",
            "deny",
            "[]",
            Some("{broken"),
            1,
        );

        let rules = GuardEngine::load_rules_from_conn(c).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].rule_id, "ok_rule");

        let engine = GuardEngine::new();
        assert_eq!(engine.refresh_rules(c).unwrap(), 1);
        let d = engine.evaluate(
            c,
            &GuardRequest {
                tool_name: "bash".into(),
                ..GuardRequest::default()
            },
        );
        assert_eq!(d.action, GuardAction::Deny);
    }

    #[test]
    fn readonly_store_guard_check_performs_zero_writes() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = crate::Store::open(dir.path()).unwrap();
            let now = chrono::Utc::now().to_rfc3339();
            store
                .connection()
                .execute(
                    "INSERT INTO guard_rules (rule_id, source_kind, origin_trust, tool_pattern, enforcement, param_conditions_json, created_at, updated_at) VALUES ('ro_rule','static_config','human_asserted','bash','deny','[]',?1,?1)",
                    rusqlite::params![now],
                )
                .unwrap();
        }
        let ro = crate::Store::open_read_only(dir.path()).unwrap();
        let engine = GuardEngine::new();
        assert_eq!(engine.refresh_rules(ro.connection()).unwrap(), 1);
        let d = engine.evaluate_with_rules(
            ro.connection(),
            &GuardRequest {
                tool_name: "bash".into(),
                ..GuardRequest::default()
            },
            &[],
        );
        assert_eq!(d.action, GuardAction::Deny);
    }

    #[test]
    fn permission_subset_and_policy_update_kind() {
        let parent = vec!["*.example.com".to_owned(), "api.other.org".to_owned()];
        let child_ok = vec!["api.example.com".to_owned(), "docs.example.com".to_owned()];
        assert!(is_permission_subset(&child_ok, &parent));
        assert!(is_permission_subset(&[], &parent));
        assert!(is_permission_subset(&parent, &parent));

        let child_extra = vec!["api.example.com".to_owned(), "evil.com".to_owned()];
        assert!(!is_permission_subset(&child_extra, &parent));
        assert_eq!(
            classify_policy_update(&parent, &child_ok),
            PolicyUpdateKind::Narrowing
        );
        assert_eq!(
            classify_policy_update(&parent, &child_extra),
            PolicyUpdateKind::Expansion
        );
    }

    #[test]
    fn file_rules_loader_missing_and_invalid_and_valid() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        assert!(load_rules_from_file(&missing).is_empty());
        let file = dir.path().join("guard_rules.json");
        std::fs::write(
            &file,
            json!([{"rule_id":"f1","tool_pattern":"bash","enforcement":"deny"}]).to_string(),
        )
        .unwrap();
        let loaded = load_rules_from_file(&file);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].rule_id, "f1");
        std::fs::write(&file, "{broken").unwrap();
        assert!(load_rules_from_file(&file).is_empty());
    }

    #[test]
    fn guard_engine_p99_latency_under_5ms_with_20_rules() {
        let c = conn();
        let engine = GuardEngine::new();
        let mut rules = Vec::new();
        for i in 0..20 {
            rules.push(
                GuardRule::from_value(&json!({
                    "rule_id": format!("bench_{i}"),
                    "tool_pattern": format!("tool_{}", i % 5),
                    "enforcement": if i % 3 == 0 { "warn" } else { "deny" },
                    "param_conditions": [
                        {"field": "sql", "op": "any_icontains", "values": ["delete from", "drop table", "update "]},
                        {"field": "sql", "op": "not_icontains", "value": "where"}
                    ],
                    "fallback_hint": "Use an explicit WHERE predicate"
                }))
                .unwrap(),
            );
        }
        engine.set_config_rules(rules);
        let req = GuardRequest {
            tool_name: "tool_1".into(),
            args: json!({"sql": "SELECT id FROM users WHERE id = 42"}),
            session_id: Some("bench_session".into()),
            ..GuardRequest::default()
        };
        for _ in 0..200 {
            let _ = engine.evaluate_with_rules(&c, &req, &[]);
        }
        let mut samples = Vec::with_capacity(2000);
        for _ in 0..2000 {
            let start = Instant::now();
            let _ = engine.evaluate_with_rules(&c, &req, &[]);
            samples.push(start.elapsed().as_micros() as u64);
        }
        samples.sort_unstable();
        let p50 = samples[samples.len() * 50 / 100];
        let p99 = samples[samples.len() * 99 / 100];
        println!("Guard 20-rule evaluate benchmark: P50={p50}us, P99={p99}us");
        assert!(p99 < 5_000, "Guard P99 must be < 5ms, measured {p99}us");
    }
}
