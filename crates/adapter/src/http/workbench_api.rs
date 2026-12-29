//! [修改内容→影响范围→验证方式]
//! M5 工作台 HTTP API（14 个端点）：书架与完整性分组、免疫账本、求知盲区队列、技能锻造/回放/影子/晋升/调用、
//! 互证学习周期、知识时间线与影响面。沙箱与 LLM 调用一律进 `tokio::task::spawn_blocking`（传 `root`），不持有全局写锁。
//! 影响范围：仅新增 `/api/v1/workbench/*`、`/api/v1/skills/{register,replay,shadow,promote,invoke}`、`/api/v1/learning/run` 路由；
//! 引擎返回结构在 adapter 层逐字段 `json!` 映射，不依赖引擎类型 derive `Serialize`。
//! 验证方式：本文件内 axum 临时实例测试（临时目录 DB、分 Capability token 403 矩阵、SQL 播种与端点契约断言）。

use super::*;
use gswiki_engine::inquiry::{self, CuriosityReport, InquiryRow};
use gswiki_engine::learning::{ReconcileOptions, ReconcileReport};
use gswiki_engine::skill_forge::{
    self, InvokeResult, ProcedureSummary, ReplayReport, SkillCaseKind,
};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

fn workbench_engine_error(err: EngineError) -> (StatusCode, Json<Value>) {
    let status = match &err {
        EngineError::InvalidData(_) | EngineError::InvalidState(_) => StatusCode::BAD_REQUEST,
        EngineError::NotFound(_) => StatusCode::NOT_FOUND,
        EngineError::Sqlite(_) | EngineError::Io(_) | EngineError::Json(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    error(status, err.to_string())
}

async fn run_workbench_blocking<T, F>(work: F) -> ApiResult<T>
where
    F: FnOnce() -> gswiki_engine::Result<T> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(workbench_engine_error(err)),
        Err(join_err) => Err(internal(format!(
            "workbench blocking task failed: {join_err}"
        ))),
    }
}

fn procedure_summary_json(p: ProcedureSummary) -> Value {
    json!({
        "procedure_id": p.procedure_id,
        "revision_id": p.revision_id,
        "title": p.title,
        "state": p.state,
        "pass_count": p.pass_count,
        "fail_count": p.fail_count,
        "shadow_match": p.shadow_match,
        "shadow_total": p.shadow_total,
        "param_schema": p.param_schema,
        "code_hash": p.code_hash,
        "last_error": p.last_error,
    })
}

fn replay_report_json(r: ReplayReport) -> Value {
    json!({
        "procedure_id": r.procedure_id,
        "state": r.state,
        "total_cases": r.total_cases,
        "passed_cases": r.passed_cases,
        "results": r.results,
    })
}

fn invoke_result_json(r: InvokeResult) -> Value {
    json!({
        "ok": r.ok,
        "procedure_id": r.procedure_id,
        "state": r.state,
        "output": r.output,
        "fallback_to_slow_path": r.fallback_to_slow_path,
        "error": r.error,
        "duration_ms": r.duration_ms,
    })
}

fn reconcile_report_json(r: ReconcileReport) -> Value {
    json!({
        "candidates_examined": r.candidates_examined,
        "evidence_links_added": r.evidence_links_added,
        "corroborated_claims": r.corroborated_claims,
        "workshop_proposals_created": r.workshop_proposals_created,
        "skipped_untrusted": r.skipped_untrusted,
        "llm_calls": r.llm_calls,
    })
}

fn curiosity_report_json(r: CuriosityReport) -> Value {
    json!({
        "examined": r.examined,
        "resolved": r.resolved,
        "unresolved": r.unresolved,
        "evidence_rejected": r.evidence_rejected,
    })
}

fn inquiry_row_json(row: &InquiryRow) -> Value {
    json!({
        "query_hash": row.query_hash,
        "query_text": row.query_text,
        "hit_count": row.hit_count,
        "priority": row.priority,
        "status": row.status,
        "result_knowledge_id": row.result_knowledge_id,
        "attempts": row.attempts,
        "last_error": row.last_error,
        "updated_at": row.updated_at,
    })
}

fn inquiry_sql_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "query_hash": row.get::<_, String>(0)?,
        "query_text": row.get::<_, String>(1)?,
        "hit_count": row.get::<_, i64>(2)?,
        "priority": row.get::<_, f64>(3)?,
        "status": row.get::<_, String>(4)?,
        "result_knowledge_id": row.get::<_, Option<String>>(5)?,
        "attempts": row.get::<_, i64>(6)?,
        "last_error": row.get::<_, Option<String>>(7)?,
        "updated_at": row.get::<_, String>(8)?,
    }))
}

const INQUIRY_SELECT_COLS: &str = "query_hash, query_text, hit_count, priority, status, result_knowledge_id, attempts, last_error, updated_at";

fn fallback_list_inquiries(
    conn: &rusqlite::Connection,
    limit: usize,
    status_filter: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    let sql = match status_filter {
        Some(_) => format!(
            "SELECT {INQUIRY_SELECT_COLS} FROM inquiry_queue WHERE status = ?1 ORDER BY priority DESC, updated_at DESC LIMIT ?2"
        ),
        None => format!(
            "SELECT {INQUIRY_SELECT_COLS} FROM inquiry_queue ORDER BY priority DESC, updated_at DESC LIMIT ?1"
        ),
    };
    let mut stmt = conn.prepare(&sql)?;
    match status_filter {
        Some(status) => {
            let rows = stmt.query_map(rusqlite::params![status, limit as i64], inquiry_sql_row)?;
            rows.collect()
        }
        None => {
            let rows = stmt.query_map(rusqlite::params![limit as i64], inquiry_sql_row)?;
            rows.collect()
        }
    }
}

// ── 1. GET /api/v1/workbench/shelves ───────────────────────────────────────

/// [修改内容→影响范围→验证方式] 书架聚合缓存：按 `(root, 写代际, 有效期)` 校验的进程内只读缓存，
/// `write_generation()` 变化立即失效，短 TTL（2s，上限要求 ≤10s）兜底外部进程/裸 SQL 写入；
/// `?refresh=1` 跳过缓存读取强制重算并回填。锁内只读写 `HashMap`，绝不持锁执行 SQL 或跨 `.await`。
/// 副作用状态声明：懒初始化于首次请求，随进程退出由 OS 统一回收；不持有 SQLite 连接/文件句柄/订阅，
/// 单条按 root 覆盖、最多 16 个 root（超出淘汰最旧 `stored_at`），无后台线程或定时器。
const SHELVES_CACHE_TTL: Duration = Duration::from_secs(2);
const SHELVES_CACHE_MAX_ROOTS: usize = 16;

struct ShelvesCacheEntry {
    generation: u64,
    stored_at: Instant,
    payload: Arc<Value>,
}

fn shelves_cache() -> &'static Mutex<HashMap<PathBuf, ShelvesCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, ShelvesCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_shelves_cache() -> std::sync::MutexGuard<'static, HashMap<PathBuf, ShelvesCacheEntry>> {
    shelves_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn should_serve_cached(
    now: Instant,
    stored_at: Instant,
    cached_generation: u64,
    current_generation: u64,
    ttl: Duration,
    force_refresh: bool,
) -> bool {
    if force_refresh || cached_generation != current_generation {
        return false;
    }
    now.checked_duration_since(stored_at)
        .is_some_and(|age| age < ttl)
}

fn insert_shelves_cache_entry(
    cache: &mut HashMap<PathBuf, ShelvesCacheEntry>,
    root: PathBuf,
    generation: u64,
    stored_at: Instant,
    payload: Value,
) {
    if cache.len() >= SHELVES_CACHE_MAX_ROOTS && !cache.contains_key(&root) {
        if let Some(oldest_root) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.stored_at)
            .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest_root);
        }
    }
    cache.insert(
        root,
        ShelvesCacheEntry {
            generation,
            stored_at,
            payload: Arc::new(payload),
        },
    );
}

fn lookup_shelves_cache(
    root: &Path,
    generation: u64,
    now: Instant,
    force_refresh: bool,
) -> Option<Arc<Value>> {
    if force_refresh {
        return None;
    }
    let cache = lock_shelves_cache();
    let entry = cache.get(root)?;
    should_serve_cached(
        now,
        entry.stored_at,
        entry.generation,
        generation,
        SHELVES_CACHE_TTL,
        false,
    )
    .then(|| Arc::clone(&entry.payload))
}

fn store_shelves_cache(root: PathBuf, generation: u64, stored_at: Instant, payload: Value) {
    let mut cache = lock_shelves_cache();
    insert_shelves_cache_entry(&mut cache, root, generation, stored_at, payload);
}

struct ShelvesHasher(u64);

impl Default for ShelvesHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl std::hash::Hasher for ShelvesHasher {
    fn finish(&self) -> u64 {
        let mixed = (self.0 ^ (self.0 >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93);
        mixed ^ (mixed >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut hash = self.0;
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }
}

type ShelvesMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<ShelvesHasher>>;

fn text_col<'r>(row: &'r rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<&'r str>> {
    match row.get_ref(idx)? {
        rusqlite::types::ValueRef::Text(bytes) => {
            std::str::from_utf8(bytes).map(Some).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })
        }
        _ => Ok(None),
    }
}

/// [修改内容→影响范围→验证方式] 书架分组统计改为两次纯顺序表扫描 + Rust 侧按主键 `knowledge_id` 归并，
/// 去掉从不使用的 `knowledge_revision kr` JOIN（生产只读核对 active 行 0 孤儿、逐组 count 全等），
/// 消除 13.2 万次 `canonical_claim_state` 主键随机探测与 `GROUP BY`/`ORDER BY` 临时 B 树。
/// 影响范围：仅 `workbench_shelves_get` 的 `groups` 计算；每项 `{shelf,label,count,corroborated,single_source,unsupported}`
/// 结构与排序规则（count DESC, shelf ASC）完全不变；`canonical_claim_state.knowledge_id` 为主键保证 LEFT JOIN 不放大行数。
fn compute_shelves_groups(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<Value>> {
    let mut grounding_map: ShelvesMap<String, u8> =
        ShelvesMap::with_capacity_and_hasher(65_536, std::hash::BuildHasherDefault::default());
    {
        let mut stmt =
            conn.prepare("SELECT knowledge_id, grounding FROM canonical_claim_state NOT INDEXED")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let Some(kid) = text_col(row, 0)? else {
                continue;
            };
            // Codes: 2=corroborated/well, 1=single_source, 3=unsupported/NULL, 0=other text (count only).
            let code: u8 = match row.get_ref(1)? {
                rusqlite::types::ValueRef::Text(b)
                    if b == b"corroborated" || b == b"well_corroborated" =>
                {
                    2
                }
                rusqlite::types::ValueRef::Text(b) if b == b"single_source" => 1,
                rusqlite::types::ValueRef::Text(b) if b == b"unsupported" => 3,
                rusqlite::types::ValueRef::Null => 3,
                _ => 0,
            };
            grounding_map.insert(kid.to_owned(), code);
        }
    }

    const SHELF_META: [(&str, &str); 7] = [
        ("assertion", "事实主张"),
        ("procedure", "程序技能"),
        ("policy", "偏好规范"),
        ("episode", "情景记录"),
        ("failure_pattern", "失败模式"),
        ("inquiry", "求知盲区"),
        ("concept", "概念主题"),
    ];
    let mut buckets = [[0_i64; 4]; 7];
    {
        let mut stmt = conn.prepare(
            "SELECT knowledge_id, kind FROM knowledge_object NOT INDEXED WHERE state = 'active'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let shelf_idx = match text_col(row, 1)? {
                Some("assertion") => 0,
                Some("procedure") => 1,
                Some("policy") => 2,
                Some("episode") => 3,
                Some("failure_pattern") => 4,
                Some("inquiry") => 5,
                // kind CHECK limits values to the 8 canonical kinds; concept & topic share shelf 6.
                _ => 6,
            };
            let grounding_code = match text_col(row, 0)? {
                Some(kid) => grounding_map.get(kid).copied().unwrap_or(3),
                None => 3,
            };
            buckets[shelf_idx][0] += 1;
            match grounding_code {
                2 => buckets[shelf_idx][1] += 1,
                1 => buckets[shelf_idx][2] += 1,
                3 => buckets[shelf_idx][3] += 1,
                _ => {}
            }
        }
    }

    let mut shelves: Vec<(&str, &str, [i64; 4])> = Vec::new();
    for (meta, counts) in SHELF_META.iter().zip(buckets.iter()) {
        if counts[0] > 0 {
            shelves.push((meta.0, meta.1, *counts));
        }
    }
    shelves.sort_by(|a, b| b.2[0].cmp(&a.2[0]).then_with(|| a.0.cmp(b.0)));
    Ok(shelves
        .into_iter()
        .map(|(shelf, label, counts)| {
            json!({
                "shelf": shelf,
                "label": label,
                "count": counts[0],
                "corroborated": counts[1],
                "single_source": counts[2],
                "unsupported": counts[3],
            })
        })
        .collect())
}

pub async fn workbench_shelves_get(
    State(service): State<HttpService>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let root = service.root();
    let generation = gswiki_engine::store::write_generation();
    let force_refresh = params.get("refresh").is_some_and(|value| value == "1");

    if let Some(cached) = lookup_shelves_cache(&root, generation, Instant::now(), force_refresh) {
        return Ok(Json((*cached).clone()));
    }

    // Capture start time before SQL so TTL measures from snapshot start, and store with the
    // pre-compute generation so any concurrent write during compute invalidates this entry.
    let started_at = Instant::now();
    let value: Value = service
        .read(|store| {
            let conn = store.connection();
            let groups = compute_shelves_groups(conn).map_err(|e| internal(e.to_string()))?;
            // M5ab 未落地期间桩体可能尚未实现，保证书架 SQL 统计独立可用。
            let summary = catch_unwind(AssertUnwindSafe(|| {
                gswiki_engine::learning::summary_for_workbench(conn)
            }))
            .ok()
            .and_then(|res| res.ok())
            .unwrap_or(Value::Null);

            Ok(json!({ "groups": groups, "summary": summary }))
        })
        .await?;

    store_shelves_cache(root, generation, started_at, value.clone());
    Ok(Json(value))
}

// ── 2. GET /api/v1/workbench/immune ────────────────────────────────────────

pub async fn workbench_immune_get(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            let conn = store.connection();
            let (total, deny, ask, warn, allow): (i64, i64, i64, i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*),
                            COALESCE(SUM(CASE WHEN action = 'deny' THEN 1 ELSE 0 END), 0),
                            COALESCE(SUM(CASE WHEN action = 'ask' THEN 1 ELSE 0 END), 0),
                            COALESCE(SUM(CASE WHEN action = 'warn' THEN 1 ELSE 0 END), 0),
                            COALESCE(SUM(CASE WHEN action = 'allow' THEN 1 ELSE 0 END), 0)
                     FROM immune_events",
                    [],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .map_err(|e| internal(e.to_string()))?;

            let mut stmt = conn
                .prepare(
                    "SELECT event_id, tool_name, action, rule_ids_json, reason, fallback_hint, session_id, args_redacted_json, created_at, outcome_after
                     FROM immune_events
                     ORDER BY created_at DESC, rowid DESC
                     LIMIT 100",
                )
                .map_err(|e| internal(e.to_string()))?;
            let events = stmt
                .query_map([], |row| {
                    let rule_ids_raw: String = row.get(3)?;
                    let args_raw: String = row.get(7)?;
                    let rule_ids = serde_json::from_str::<Value>(&rule_ids_raw)
                        .unwrap_or(Value::Array(Vec::new()));
                    let args_redacted = serde_json::from_str::<Value>(&args_raw)
                        .unwrap_or(Value::String(args_raw));
                    Ok(json!({
                        "event_id": row.get::<_, String>(0)?,
                        "tool_name": row.get::<_, String>(1)?,
                        "action": row.get::<_, String>(2)?,
                        "rule_ids": rule_ids,
                        "reason": row.get::<_, String>(4)?,
                        "fallback_hint": row.get::<_, Option<String>>(5)?,
                        "session_id": row.get::<_, Option<String>>(6)?,
                        "args_redacted": args_redacted,
                        "created_at": row.get::<_, String>(8)?,
                        "outcome_after": row.get::<_, Option<String>>(9)?,
                    }))
                })
                .map_err(|e| internal(e.to_string()))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| internal(e.to_string()))?;

            Ok(Json(json!({
                "stats": {
                    "total": total,
                    "deny": deny,
                    "ask": ask,
                    "warn": warn,
                    "allow": allow,
                },
                "events": events,
            })))
        })
        .await
}

// ── 3 & 4. GET/POST /api/v1/workbench/inquiries ────────────────────────────

#[derive(Debug, Deserialize)]
pub struct WorkbenchInquiryCreateRequest {
    #[serde(default)]
    pub query: String,
}

pub async fn workbench_inquiries_get(
    State(service): State<HttpService>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let status_filter = query
        .get("status")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s != "all");
    service
        .read(move |store| {
            let conn = store.connection();
            let items: Vec<Value> = match catch_unwind(AssertUnwindSafe(|| {
                inquiry::list_inquiries(conn, 100, status_filter.as_deref())
            })) {
                Ok(Ok(rows)) => rows.iter().map(inquiry_row_json).collect(),
                _ => fallback_list_inquiries(conn, 100, status_filter.as_deref())
                    .map_err(|e| internal(e.to_string()))?,
            };
            let (open_count, resolved_count, unresolved_count): (i64, i64, i64) = conn
                .query_row(
                    "SELECT
                        COALESCE(SUM(CASE WHEN status = 'open' THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN status = 'resolved' THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN status = 'unresolved_no_source' THEN 1 ELSE 0 END), 0)
                     FROM inquiry_queue",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(|e| internal(e.to_string()))?;
            Ok(Json(json!({
                "items": items,
                "open_count": open_count,
                "resolved_count": resolved_count,
                "unresolved_count": unresolved_count,
            })))
        })
        .await
}

pub async fn workbench_inquiries_post(
    State(service): State<HttpService>,
    Json(req): Json<WorkbenchInquiryCreateRequest>,
) -> ApiResult<Json<Value>> {
    let trimmed = req.query.trim().to_owned();
    if trimmed.is_empty() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "query is required and must be a non-empty string",
        ));
    }
    let query_chars = trimmed.chars().count();
    if !(2..=500).contains(&query_chars) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "query length must be between 2 and 500 characters",
        ));
    }
    service
        .write(move |store| {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                inquiry::enqueue_manual_inquiry(store, &trimmed)
            }));
            match outcome {
                Ok(Ok(row)) => Ok(Json(inquiry_row_json(&row))),
                Ok(Err(err)) => Err(workbench_engine_error(err)),
                Err(_) => {
                    // 引擎桩未实现时的直接 SQL 回退（同 inquiry_queue 表结构）。
                    let conn = store.connection();
                    let query_hash = gswiki_engine::job::import_digest(&trimmed);
                    let now = chrono::Utc::now().to_rfc3339();
                    conn.execute(
                        "INSERT INTO inquiry_queue \
                         (query_hash, query_text, hit_count, priority, status, result_knowledge_id, attempts, last_error, created_at, updated_at) \
                         VALUES (?1, ?2, 1, 1.0, 'open', NULL, 0, NULL, ?3, ?3) \
                         ON CONFLICT(query_hash) DO UPDATE SET \
                           hit_count = inquiry_queue.hit_count + 1, \
                           priority = 1.0 + (inquiry_queue.hit_count + 1) * 0.5, \
                           status = 'open', \
                           updated_at = excluded.updated_at",
                        rusqlite::params![query_hash, trimmed, now],
                    )
                    .map_err(|e| internal(e.to_string()))?;
                    let value = conn
                        .query_row(
                            &format!(
                                "SELECT {INQUIRY_SELECT_COLS} FROM inquiry_queue WHERE query_hash = ?1"
                            ),
                            rusqlite::params![query_hash],
                            inquiry_sql_row,
                        )
                        .map_err(|e| internal(e.to_string()))?;
                    Ok(Json(value))
                }
            }
        })
        .await
}

// ── 5 & 6. GET /api/v1/workbench/skills 与 skill-runs ─────────────────────

pub async fn workbench_skills_get(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let root = service.root();
    let items = run_workbench_blocking(move || skill_forge::list_procedures(&root))
        .await?
        .into_iter()
        .map(procedure_summary_json)
        .collect::<Vec<_>>();
    Ok(Json(json!({ "items": items })))
}

pub async fn workbench_skill_runs_get(
    State(service): State<HttpService>,
) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            let mut stmt = store
                .connection()
                .prepare(
                    "SELECT run_id, procedure_id, revision_id, stage, passed, error, duration_ms, created_at
                     FROM procedure_runs
                     ORDER BY created_at DESC, rowid DESC
                     LIMIT 50",
                )
                .map_err(|e| internal(e.to_string()))?;
            let items = stmt
                .query_map([], |row| {
                    let passed: i64 = row.get(4)?;
                    Ok(json!({
                        "run_id": row.get::<_, String>(0)?,
                        "procedure_id": row.get::<_, String>(1)?,
                        "revision_id": row.get::<_, String>(2)?,
                        "stage": row.get::<_, String>(3)?,
                        "passed": passed != 0,
                        "error": row.get::<_, Option<String>>(5)?,
                        "duration_ms": row.get::<_, i64>(6)?,
                        "created_at": row.get::<_, String>(7)?,
                    }))
                })
                .map_err(|e| internal(e.to_string()))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| internal(e.to_string()))?;
            Ok(Json(json!({ "items": items })))
        })
        .await
}

// ── 7-11. 技能锻造 HTTP 操作 ───────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct WorkbenchSkillCaseRequest {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub input: Value,
    #[serde(default)]
    pub expected: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct WorkbenchSkillRegisterRequest {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub trigger_signals: Option<Vec<String>>,
    #[serde(default)]
    pub code_python: String,
    #[serde(default)]
    pub param_schema: Option<Value>,
    #[serde(default)]
    pub cases: Option<Vec<WorkbenchSkillCaseRequest>>,
}

pub async fn workbench_skills_register_post(
    State(service): State<HttpService>,
    Json(req): Json<WorkbenchSkillRegisterRequest>,
) -> ApiResult<Json<Value>> {
    if req.title.trim().is_empty() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "title is required and must be a non-empty string",
        ));
    }
    if req.code_python.trim().is_empty() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "code_python is required and must be a non-empty string",
        ));
    }
    let mut cases = Vec::new();
    for case in req.cases.unwrap_or_default() {
        let kind_str = case
            .kind
            .as_deref()
            .unwrap_or("train")
            .trim()
            .to_ascii_lowercase();
        let kind = match kind_str.as_str() {
            "train" => SkillCaseKind::Train,
            "holdout" => SkillCaseKind::Holdout,
            "edge" => SkillCaseKind::Edge,
            _ => {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid case kind '{kind_str}': expected train, holdout or edge"),
                ));
            }
        };
        cases.push((kind, case.input, case.expected));
    }
    let root = service.root();
    let title = req.title.trim().to_owned();
    let trigger_signals = req.trigger_signals.unwrap_or_default();
    let code_python = req.code_python;
    let param_schema = req
        .param_schema
        .unwrap_or_else(|| json!({"type": "object"}));
    let origin_trust = gswiki_domain::OriginTrust::ModelDerivedReviewed;

    let summary = run_workbench_blocking(move || {
        skill_forge::register_draft(
            &root,
            &title,
            &trigger_signals,
            &code_python,
            &param_schema,
            &cases,
            origin_trust,
        )
    })
    .await?;
    Ok(Json(procedure_summary_json(summary)))
}

#[derive(Debug, Deserialize)]
pub struct WorkbenchSkillProcedureRequest {
    #[serde(default)]
    pub procedure_id: String,
}

pub async fn workbench_skills_replay_post(
    State(service): State<HttpService>,
    Json(req): Json<WorkbenchSkillProcedureRequest>,
) -> ApiResult<Json<Value>> {
    let procedure_id = req.procedure_id.trim().to_owned();
    if procedure_id.is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "procedure_id is required"));
    }
    let root = service.root();
    let report =
        run_workbench_blocking(move || skill_forge::run_sandbox_tests(&root, &procedure_id))
            .await?;
    Ok(Json(replay_report_json(report)))
}

#[derive(Debug, Deserialize)]
pub struct WorkbenchSkillShadowRequest {
    #[serde(default)]
    pub procedure_id: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub expected_output: Value,
}

pub async fn workbench_skills_shadow_post(
    State(service): State<HttpService>,
    Json(req): Json<WorkbenchSkillShadowRequest>,
) -> ApiResult<Json<Value>> {
    let procedure_id = req.procedure_id.trim().to_owned();
    if procedure_id.is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "procedure_id is required"));
    }
    let params = if req.params.is_null() {
        json!({})
    } else {
        req.params
    };
    let expected_output = req.expected_output;
    let root = service.root();
    let value = run_workbench_blocking(move || {
        skill_forge::run_shadow_compare(&root, &procedure_id, &params, &expected_output)
    })
    .await?;
    Ok(Json(value))
}

#[derive(Debug, Deserialize)]
pub struct WorkbenchSkillPromoteRequest {
    #[serde(default)]
    pub procedure_id: String,
    #[serde(default)]
    pub approved_by: String,
}

pub async fn workbench_skills_promote_post(
    State(service): State<HttpService>,
    Json(req): Json<WorkbenchSkillPromoteRequest>,
) -> ApiResult<Json<Value>> {
    let procedure_id = req.procedure_id.trim().to_owned();
    if procedure_id.is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "procedure_id is required"));
    }
    if req.approved_by.trim().is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "approved_by is required"));
    }
    let approved_by = req.approved_by.trim().to_owned();
    let root = service.root();
    let summary = run_workbench_blocking(move || {
        skill_forge::promote_compiled(&root, &procedure_id, &approved_by)
    })
    .await?;
    Ok(Json(procedure_summary_json(summary)))
}

#[derive(Debug, Deserialize)]
pub struct WorkbenchSkillInvokeRequest {
    #[serde(default)]
    pub procedure_id: String,
    #[serde(default)]
    pub params: Value,
}

pub async fn workbench_skills_invoke_post(
    State(service): State<HttpService>,
    Json(req): Json<WorkbenchSkillInvokeRequest>,
) -> ApiResult<Json<Value>> {
    let procedure_id = req.procedure_id.trim().to_owned();
    if procedure_id.is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "procedure_id is required"));
    }
    let params = if req.params.is_null() {
        json!({})
    } else {
        req.params
    };
    let root = service.root();
    let result =
        run_workbench_blocking(move || skill_forge::invoke_skill(&root, &procedure_id, &params))
            .await?;
    Ok(Json(invoke_result_json(result)))
}

// ── 12. POST /api/v1/learning/run ──────────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
pub struct WorkbenchLearningRunRequest {
    #[serde(default)]
    pub max_pairs: Option<usize>,
    #[serde(default)]
    pub max_llm_calls: Option<u32>,
    #[serde(default)]
    pub run_curiosity: Option<bool>,
}

pub async fn workbench_learning_run_post(
    State(service): State<HttpService>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    let req: WorkbenchLearningRunRequest = if body.is_empty() {
        WorkbenchLearningRunRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| error(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))?
    };
    let defaults = ReconcileOptions::default();
    let opts = ReconcileOptions {
        max_pairs: req.max_pairs.unwrap_or(defaults.max_pairs),
        max_llm_calls: req.max_llm_calls.unwrap_or(defaults.max_llm_calls),
    };
    let run_curiosity = req.run_curiosity != Some(false);
    let root = service.root();
    let chat = service.models().chat.clone();

    let value = run_workbench_blocking(move || {
        let reconcile = gswiki_engine::learning::run_reconcile_cycle(&root, chat.clone(), &opts)?;
        let curiosity = if run_curiosity {
            match chat {
                Some(chat_arc) => {
                    let opts = gswiki_engine::inquiry::CuriosityOptions::default();
                    let report =
                        gswiki_engine::inquiry::run_curiosity_cycle(&root, chat_arc, &opts)?;
                    curiosity_report_json(report)
                }
                None => Value::Null,
            }
        } else {
            Value::Null
        };
        Ok(json!({
            "reconcile": reconcile_report_json(reconcile),
            "curiosity": curiosity,
        }))
    })
    .await?;
    Ok(Json(value))
}

// ── 13. GET /api/v1/workbench/timeline ─────────────────────────────────────

pub async fn workbench_timeline_get(
    State(service): State<HttpService>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let knowledge_id = query
        .get("knowledge_id")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                "knowledge_id query parameter is required",
            )
        })?;

    service
        .read(move |store| {
            let conn = store.connection();
            let mut rev_stmt = conn
                .prepare(
                    "SELECT revision_id, revision_no, recorded_from, recorded_to, origin_trust,
                            COALESCE(json_extract(payload_json, '$.value.title'),
                                     json_extract(payload_json, '$.value.name'),
                                     substr(json_extract(payload_json, '$.value.claim_text'), 1, 200),
                                     json_extract(payload_json, '$.value.query_text'), '') AS title,
                            COALESCE(json_extract(payload_json, '$.value.summary'),
                                     json_extract(payload_json, '$.value.claim_text'),
                                     json_extract(payload_json, '$.value.description'),
                                     json_extract(payload_json, '$.value.question'),
                                     json_extract(payload_json, '$.value.name'),
                                     substr(payload_json, 1, 200), '') AS summary_text
                     FROM knowledge_revision
                     WHERE knowledge_id = ?1
                     ORDER BY revision_no DESC
                     LIMIT 50",
                )
                .map_err(|e| internal(e.to_string()))?;
            let revisions = rev_stmt
                .query_map(rusqlite::params![knowledge_id], |row| {
                    let summary_text: String = row.get::<_, String>(6)?;
                    let summary_excerpt: String = summary_text.chars().take(200).collect();
                    Ok(json!({
                        "revision_id": row.get::<_, String>(0)?,
                        "revision_no": row.get::<_, i64>(1)?,
                        "recorded_from": row.get::<_, String>(2)?,
                        "recorded_to": row.get::<_, Option<String>>(3)?,
                        "origin_trust": row.get::<_, String>(4)?,
                        "title": row.get::<_, String>(5)?,
                        "summary_excerpt": summary_excerpt,
                    }))
                })
                .map_err(|e| internal(e.to_string()))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| internal(e.to_string()))?;

            let mut dep_stmt = conn
                .prepare(
                    "SELECT dependency_type, locator, expected_hash, is_stale, last_checked_at
                     FROM cognitive_dependencies
                     WHERE knowledge_id = ?1
                     ORDER BY is_stale DESC, locator ASC",
                )
                .map_err(|e| internal(e.to_string()))?;
            let dependencies = dep_stmt
                .query_map(rusqlite::params![knowledge_id], |row| {
                    let is_stale: i64 = row.get(3)?;
                    Ok(json!({
                        "dependency_type": row.get::<_, String>(0)?,
                        "locator": row.get::<_, String>(1)?,
                        "expected_hash": row.get::<_, String>(2)?,
                        "is_stale": is_stale != 0,
                        "last_checked_at": row.get::<_, Option<String>>(4)?,
                    }))
                })
                .map_err(|e| internal(e.to_string()))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| internal(e.to_string()))?;

            Ok(Json(json!({
                "knowledge_id": knowledge_id,
                "revisions": revisions,
                "dependencies": dependencies,
            })))
        })
        .await
}

// ── 14. GET /api/v1/workbench/blast-radius ─────────────────────────────────

pub async fn workbench_blast_radius_get(
    State(service): State<HttpService>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let locator = query
        .get("locator")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                "locator query parameter is required",
            )
        })?;

    service
        .read(move |store| {
            let mut stmt = store
                .connection()
                .prepare(
                    "SELECT cd.knowledge_id, ko.state,
                            COALESCE(json_extract(kr.payload_json, '$.value.title'),
                                     json_extract(kr.payload_json, '$.value.name'),
                                     substr(json_extract(kr.payload_json, '$.value.claim_text'), 1, 80), '') AS title
                     FROM cognitive_dependencies cd
                     JOIN knowledge_object ko ON ko.knowledge_id = cd.knowledge_id
                     LEFT JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                     WHERE cd.locator = ?1
                     ORDER BY cd.knowledge_id ASC
                     LIMIT 200",
                )
                .map_err(|e| internal(e.to_string()))?;
            let dependents = stmt
                .query_map(rusqlite::params![locator], |row| {
                    Ok(json!({
                        "knowledge_id": row.get::<_, String>(0)?,
                        "state": row.get::<_, String>(1)?,
                        "title": row.get::<_, String>(2)?,
                    }))
                })
                .map_err(|e| internal(e.to_string()))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| internal(e.to_string()))?;
            Ok(Json(json!({
                "locator": locator,
                "dependents": dependents,
            })))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, FailurePatternPayload, KnowledgeId,
        OriginTrust, ValidInterval,
    };
    use gswiki_engine::{CanonicalEngine, CommandControl};
    use std::time::Duration;

    struct WorkbenchServer {
        base: String,
        owner_token: String,
        read_token: String,
        write_token: String,
        search_only_token: String,
        _directory: tempfile::TempDir,
        handle: tokio::task::JoinHandle<()>,
        service: HttpService,
    }

    impl Drop for WorkbenchServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn start_workbench_server() -> WorkbenchServer {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let owner_token = service.owner_token().unwrap().to_owned();
        let (read_token, write_token, search_only_token) = {
            let store = service.pool.writer();
            let (_, rt) =
                gswiki_engine::access::create_token(&store, "wb-read", &["read".to_owned()], None)
                    .unwrap();
            let (_, wt) = gswiki_engine::access::create_token(
                &store,
                "wb-write",
                &["read".to_owned(), "write-proposal".to_owned()],
                None,
            )
            .unwrap();
            let (_, st) = gswiki_engine::access::create_token(
                &store,
                "wb-search-only",
                &["search".to_owned()],
                None,
            )
            .unwrap();
            (rt, wt, st)
        };
        let app = service.clone().router();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        WorkbenchServer {
            base: format!("http://{addr}"),
            owner_token,
            read_token,
            write_token,
            search_only_token,
            _directory: directory,
            handle,
            service,
        }
    }

    fn claim_payload(text: &str) -> CanonicalPayload {
        CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Claim,
            claim_text: Some(text.to_owned()),
            relation: None,
            valid: ValidInterval::unknown(),
        })
    }

    async fn seed_canonical_and_deps(server: &WorkbenchServer) -> (String, String) {
        let service = server.service.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = service.pool.writer();
            let kid1 = KnowledgeId::new();
            {
                let mut engine = CanonicalEngine::new(&mut store);
                let receipt1 = engine
                    .publish_with_trust(
                        kid1.clone(),
                        claim_payload(&format!("短主张标题 {}", "长摘要内容".repeat(120))),
                        None,
                        CommandControl::new("wb-test", "seed claim 1", "wb-seed-assertion-1"),
                        OriginTrust::HumanAsserted,
                    )
                    .unwrap();
                let head1 = receipt1.head_revisions[0].revision_id.clone();
                engine
                    .publish_with_trust(
                        kid1.clone(),
                        claim_payload(&"第二版修订摘要".repeat(60)),
                        Some(head1),
                        CommandControl::new("wb-test", "seed claim 1 rev2", "wb-seed-assertion-2"),
                        OriginTrust::ModelDerivedReviewed,
                    )
                    .unwrap();
            }

            let kid2 = KnowledgeId::new();
            let kid3 = KnowledgeId::new();
            {
                let mut engine = CanonicalEngine::new(&mut store);
                engine
                    .publish_with_trust(
                        kid2.clone(),
                        CanonicalPayload::Concept {
                            name: "书架概念主题示例".into(),
                            aliases: vec![],
                            summary: "概念摘要".into(),
                        },
                        None,
                        CommandControl::new("wb-test", "seed concept", "wb-seed-concept-1"),
                        OriginTrust::HumanAsserted,
                    )
                    .unwrap();
                engine
                    .publish_with_trust(
                        kid3.clone(),
                        CanonicalPayload::FailurePattern(FailurePatternPayload {
                            title: "失败模式示例".into(),
                            match_signature: "wb-pattern".into(),
                            precondition: "前提".into(),
                            bad_outcome: "后果".into(),
                            root_cause_class: None,
                            correction: "修正".into(),
                            severity: "medium".into(),
                        }),
                        None,
                        CommandControl::new("wb-test", "seed failure", "wb-seed-failure-1"),
                        OriginTrust::HumanAsserted,
                    )
                    .unwrap();
            }

            let id1 = kid1.as_str().to_owned();
            let id2 = kid2.as_str().to_owned();
            let conn = store.connection();
            conn.execute(
                "INSERT OR REPLACE INTO canonical_claim_state (knowledge_id, grounding, evidence_count, independent_sources, computed_at) VALUES (?1, 'corroborated', 2, 2, '2026-01-01T00:00:00Z')",
                rusqlite::params![id1],
            )
            .unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO canonical_claim_state (knowledge_id, grounding, evidence_count, independent_sources, computed_at) VALUES (?1, 'single_source', 1, 1, '2026-01-01T00:00:00Z')",
                rusqlite::params![id2],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cognitive_dependencies (knowledge_id, dependency_type, locator, expected_hash, is_stale, last_checked_at) VALUES (?1, 'file_sha256', 'docs/spec 依赖(1).md', 'abc123hash', 1, '2026-01-02T00:00:00Z'), (?2, 'file_sha256', 'docs/spec 依赖(1).md', 'def456hash', 0, '2026-01-02T00:00:00Z')",
                rusqlite::params![id1, id2],
            )
            .unwrap();
            (id1, id2)
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn workbench_read_endpoints_and_inquiry_post_work_with_sql_data() {
        let server = start_workbench_server().await;
        let (kid1, kid2) = seed_canonical_and_deps(&server).await;
        {
            let store = server.service.pool.writer();
            let conn = store.connection();
            conn.execute_batch(
                "INSERT INTO immune_events (event_id, tool_name, action, rule_ids_json, reason, fallback_hint, session_id, args_redacted_json, created_at, outcome_after) VALUES
                 ('ime_1', 'bash', 'deny', '[\"r1\"]', 'blocked rm', 'ask user', 's1', '{\"command\":\"rm -rf\"}', '2026-01-03T00:00:04Z', NULL),
                 ('ime_2', 'bash', 'ask', '[\"r2\"]', 'need confirm', NULL, 's1', '{}', '2026-01-03T00:00:03Z', NULL),
                 ('ime_3', 'read', 'warn', '[]', 'sensitive path', 'use safe path', NULL, '{}', '2026-01-03T00:00:02Z', NULL),
                 ('ime_4', 'read', 'allow', '[]', 'ok', NULL, NULL, '{}', '2026-01-03T00:00:01Z', 'success')",
            )
            .unwrap();
            conn.execute_batch(
                "INSERT INTO procedure_runs (run_id, procedure_id, revision_id, stage, passed, input_json, output_json, error, duration_ms, created_at) VALUES
                 ('run_1', 'proc_1', 'rev_1', 'sandbox_test', 1, '{}', '{}', NULL, 12, '2026-01-03T00:00:05Z')",
            )
            .unwrap();
            for (hash, qtext, status) in [
                ("qh_open_1", "什么是跨源互证", "open"),
                ("qh_open_2", "如何验证来源独立性", "open"),
                ("qh_res_1", "已解答盲区", "resolved"),
                ("qh_unres_1", "无来源盲区", "unresolved_no_source"),
            ] {
                conn.execute(
                    "INSERT INTO inquiry_queue (query_hash, query_text, hit_count, priority, status, created_at, updated_at) VALUES (?1, ?2, 2, 1.5, ?3, '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z')",
                    rusqlite::params![hash, qtext, status],
                )
                .unwrap();
            }
        }

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();

        // Search-only token lacks Read -> 403 on workbench GETs.
        let search_only_get = client
            .get(format!("{}/api/v1/workbench/shelves", server.base))
            .bearer_auth(&server.search_only_token)
            .send()
            .await
            .unwrap();
        assert_eq!(search_only_get.status(), reqwest::StatusCode::FORBIDDEN);

        // 1. Shelves.
        let shelves: Value = client
            .get(format!("{}/api/v1/workbench/shelves", server.base))
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let groups = shelves["groups"].as_array().unwrap();
        let assertion_group = groups
            .iter()
            .find(|g| g["shelf"] == "assertion")
            .expect("assertion shelf present");
        assert_eq!(assertion_group["label"], "事实主张");
        assert_eq!(assertion_group["count"], 1);
        assert_eq!(assertion_group["corroborated"], 1);
        let concept_group = groups
            .iter()
            .find(|g| g["shelf"] == "concept")
            .expect("concept shelf present");
        assert!(concept_group["count"].as_i64().unwrap() >= 1);
        assert!(shelves.get("summary").is_some());
        assert!(shelves["summary"].is_object(), "{shelves}");

        // 2. Immune.
        let immune: Value = client
            .get(format!("{}/api/v1/workbench/immune", server.base))
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(immune["stats"]["total"], 4);
        assert_eq!(immune["stats"]["deny"], 1);
        assert_eq!(immune["stats"]["ask"], 1);
        assert_eq!(immune["stats"]["warn"], 1);
        assert_eq!(immune["stats"]["allow"], 1);
        let events = immune["events"].as_array().unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["event_id"], "ime_1");
        assert_eq!(events[0]["rule_ids"], json!(["r1"]));
        assert_eq!(events[0]["args_redacted"]["command"], "rm -rf");
        assert_eq!(events[3]["outcome_after"], "success");

        // 4 & 3. Inquiries POST + GET + filter + counts.
        let denied_inquiry = client
            .post(format!("{}/api/v1/workbench/inquiries", server.base))
            .bearer_auth(&server.read_token)
            .json(&json!({"query": "x"}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied_inquiry.status(), reqwest::StatusCode::FORBIDDEN);

        let bad_inquiry = client
            .post(format!("{}/api/v1/workbench/inquiries", server.base))
            .bearer_auth(&server.write_token)
            .json(&json!({"query": "   "}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_inquiry.status(), reqwest::StatusCode::BAD_REQUEST);

        let created = client
            .post(format!("{}/api/v1/workbench/inquiries", server.base))
            .bearer_auth(&server.write_token)
            .json(&json!({"query": "手动提交的新求知问题"}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), reqwest::StatusCode::OK);
        let created_body: Value = created.json().await.unwrap();
        assert_eq!(created_body["query_text"], "手动提交的新求知问题");
        assert!(created_body["query_hash"].as_str().unwrap().len() >= 16);

        let list_resp = client
            .get(format!("{}/api/v1/workbench/inquiries", server.base))
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status(), reqwest::StatusCode::OK);
        let list_body: Value = list_resp.json().await.unwrap();
        assert!(list_body["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["query_text"] == "手动提交的新求知问题"));
        let expected_open: i64 = {
            let store = server.service.pool.reader();
            store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM inquiry_queue WHERE status='open'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(list_body["open_count"], expected_open);
        assert_eq!(list_body["resolved_count"], 1);
        assert_eq!(list_body["unresolved_count"], 1);

        let filtered: Value = client
            .get(format!("{}/api/v1/workbench/inquiries", server.base))
            .query(&[("status", "unresolved_no_source")])
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(filtered["unresolved_count"], 1);
        assert!(filtered["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["status"] == "unresolved_no_source"));

        // 6. Skill runs.
        let runs: Value = client
            .get(format!("{}/api/v1/workbench/skill-runs", server.base))
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(runs["items"][0]["run_id"], "run_1");
        assert_eq!(runs["items"][0]["passed"], true);

        // 13. Timeline.
        let missing_kid = client
            .get(format!("{}/api/v1/workbench/timeline", server.base))
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap();
        assert_eq!(missing_kid.status(), reqwest::StatusCode::BAD_REQUEST);

        let timeline: Value = client
            .get(format!("{}/api/v1/workbench/timeline", server.base))
            .query(&[("knowledge_id", kid1.as_str())])
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(timeline["knowledge_id"], json!(kid1));
        let revisions = timeline["revisions"].as_array().unwrap();
        assert_eq!(revisions.len(), 2);
        assert_eq!(revisions[0]["revision_no"], 2);
        assert_eq!(revisions[1]["revision_no"], 1);
        assert_eq!(revisions[0]["origin_trust"], "model_derived_reviewed");
        assert!(
            revisions[0]["summary_excerpt"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= 200
        );
        assert!(revisions[1]["recorded_to"].is_string());
        let deps = timeline["dependencies"].as_array().unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0]["locator"], "docs/spec 依赖(1).md");
        assert_eq!(deps[0]["expected_hash"], "abc123hash");
        assert_eq!(deps[0]["is_stale"], true);

        // 14. Blast radius (URL encoding via reqwest .query()).
        let blast: Value = client
            .get(format!("{}/api/v1/workbench/blast-radius", server.base))
            .query(&[("locator", "docs/spec 依赖(1).md")])
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(blast["locator"], "docs/spec 依赖(1).md");
        let dependents = blast["dependents"].as_array().unwrap();
        assert_eq!(dependents.len(), 2);
        assert!(dependents.iter().any(|d| d["knowledge_id"] == json!(kid2)));

        // Real router must not allow POST on pure GET route.
        let post_to_get = client
            .post(format!("{}/api/v1/workbench/shelves", server.base))
            .bearer_auth(&server.owner_token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            post_to_get.status(),
            reqwest::StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn workbench_post_permissions_reject_non_qualified_tokens_with_403() {
        let server = start_workbench_server().await;
        let client = reqwest::Client::new();

        let cases: &[(&str, serde_json::Value, bool)] = &[
            ("/api/v1/workbench/inquiries", json!({"query": "q"}), false),
            (
                "/api/v1/skills/replay",
                json!({"procedure_id": "p1"}),
                false,
            ),
            (
                "/api/v1/skills/shadow",
                json!({"procedure_id": "p1", "params": {}, "expected_output": {}}),
                false,
            ),
            (
                "/api/v1/skills/invoke",
                json!({"procedure_id": "p1", "params": {}}),
                false,
            ),
            (
                "/api/v1/skills/register",
                json!({"title": "t", "code_python": "def solve(p): return p"}),
                true,
            ),
            (
                "/api/v1/skills/promote",
                json!({"procedure_id": "p1", "approved_by": "a"}),
                true,
            ),
            ("/api/v1/learning/run", json!({}), true),
        ];

        for (path, body, needs_admin) in cases {
            for token in [&server.read_token, &server.write_token] {
                let is_write_token = token == &server.write_token;
                let resp = client
                    .post(format!("{}{}", server.base, path))
                    .bearer_auth(token)
                    .json(body)
                    .send()
                    .await
                    .unwrap();
                if !is_write_token || *needs_admin {
                    assert_eq!(
                        resp.status(),
                        reqwest::StatusCode::FORBIDDEN,
                        "{path} must reject token (write_token={is_write_token})"
                    );
                }
            }
        }

        // Invalid case kind -> 400 before engine call.
        let bad_kind = client
            .post(format!("{}/api/v1/skills/register", server.base))
            .bearer_auth(&server.owner_token)
            .json(&json!({
                "title": "坏 kind", "code_python": "def solve(p): return p",
                "cases": [{"kind": "unknown-kind", "input": {}}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_kind.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    /// [修改内容→影响范围→验证方式] 有 Seatbelt（macOS）验证真实沙箱全流程；无 Seatbelt（如 Linux CI）验证失败关闭不执行代码。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn skills_forge_http_full_flow_register_replay_shadow_promote_invoke() {
        let server = start_workbench_server().await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();

        let register_body = json!({
            "title": "两数求和技能",
            "trigger_signals": ["add two numbers"],
            "code_python": "def solve(params):\n    return {\"sum\": params[\"a\"] + params[\"b\"]}\n",
            "param_schema": {
                "type": "object",
                "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                "required": ["a", "b"]
            },
            "cases": [
                {"kind": "train", "input": {"a": 1, "b": 1}, "expected": {"sum": 2}},
                {"kind": "holdout", "input": {"a": 2, "b": 3}, "expected": {"sum": 5}},
                {"kind": "edge", "input": {"a": 0, "b": 0}, "expected": {"sum": 0}}
            ]
        });

        let reg_resp = client
            .post(format!("{}/api/v1/skills/register", server.base))
            .bearer_auth(&server.owner_token)
            .json(&register_body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            reg_resp.status(),
            reqwest::StatusCode::OK,
            "register failed"
        );
        let reg: Value = reg_resp.json().await.unwrap();
        let procedure_id = reg["procedure_id"].as_str().unwrap().to_owned();
        assert_eq!(reg["state"], "draft");
        assert_eq!(reg["title"], "两数求和技能");

        // 未回放前 promote 必失败（400/404 之一，非 500）。
        let early_promote = client
            .post(format!("{}/api/v1/skills/promote", server.base))
            .bearer_auth(&server.owner_token)
            .json(&json!({"procedure_id": procedure_id, "approved_by": "admin"}))
            .send()
            .await
            .unwrap();
        assert!(
            early_promote.status().is_client_error(),
            "{early_promote:?}"
        );

        // promote 非 Admin 403（WriteProposal 不够），与沙箱是否可用无关。
        let promote_403 = client
            .post(format!("{}/api/v1/skills/promote", server.base))
            .bearer_auth(&server.write_token)
            .json(&json!({"procedure_id": procedure_id, "approved_by": "admin"}))
            .send()
            .await
            .unwrap();
        assert_eq!(promote_403.status(), reqwest::StatusCode::FORBIDDEN);

        let seatbelt_available =
            cfg!(target_os = "macos") && std::path::Path::new("/usr/bin/sandbox-exec").is_file();

        let replay_resp = client
            .post(format!("{}/api/v1/skills/replay", server.base))
            .bearer_auth(&server.write_token)
            .json(&json!({"procedure_id": procedure_id}))
            .send()
            .await
            .unwrap();
        assert_eq!(replay_resp.status(), reqwest::StatusCode::OK);
        let replay: Value = replay_resp.json().await.unwrap();

        if !seatbelt_available {
            // Fail closed: without OS sandbox the untrusted code must never be executed or promoted.
            assert_eq!(replay["state"], "draft", "{replay}");
            assert_eq!(replay["passed_cases"], 0, "{replay}");

            let promote_unsafe = client
                .post(format!("{}/api/v1/skills/promote", server.base))
                .bearer_auth(&server.owner_token)
                .json(&json!({"procedure_id": procedure_id, "approved_by": "admin"}))
                .send()
                .await
                .unwrap();
            assert!(
                !promote_unsafe.status().is_success(),
                "promote without sandbox must fail closed: {promote_unsafe:?}"
            );

            let invoke_unsafe: Value = client
                .post(format!("{}/api/v1/skills/invoke", server.base))
                .bearer_auth(&server.write_token)
                .json(&json!({"procedure_id": procedure_id, "params": {"a": 3, "b": 4}}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(invoke_unsafe["ok"], false, "{invoke_unsafe}");
            assert_eq!(
                invoke_unsafe["fallback_to_slow_path"], true,
                "{invoke_unsafe}"
            );

            let listed: Value = client
                .get(format!("{}/api/v1/workbench/skills", server.base))
                .bearer_auth(&server.read_token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(listed["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["procedure_id"] != json!(procedure_id) || p["state"] != "compiled"));
            return;
        }

        assert_eq!(replay["state"], "sandbox_passed", "{replay}");
        assert_eq!(replay["passed_cases"], replay["total_cases"]);
        assert!(replay["total_cases"].as_u64().unwrap() >= 1);

        let shadow_resp = client
            .post(format!("{}/api/v1/skills/shadow", server.base))
            .bearer_auth(&server.write_token)
            .json(&json!({
                "procedure_id": procedure_id,
                "params": {"a": 10, "b": 20},
                "expected_output": {"sum": 30}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(shadow_resp.status(), reqwest::StatusCode::OK);
        let shadow: Value = shadow_resp.json().await.unwrap();
        assert_eq!(shadow["matched"], true, "{shadow}");
        assert_eq!(shadow["shadow_total"], 1);

        let promote: Value = client
            .post(format!("{}/api/v1/skills/promote", server.base))
            .bearer_auth(&server.owner_token)
            .json(&json!({"procedure_id": procedure_id, "approved_by": "m5c-admin"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(promote["state"], "compiled", "{promote}");

        let invoke: Value = client
            .post(format!("{}/api/v1/skills/invoke", server.base))
            .bearer_auth(&server.write_token)
            .json(&json!({"procedure_id": procedure_id, "params": {"a": 3, "b": 4}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(invoke["ok"], true, "{invoke}");
        assert_eq!(invoke["fallback_to_slow_path"], false);
        assert_eq!(invoke["output"]["sum"].as_f64(), Some(7.0));
        assert!(invoke["duration_ms"].is_number());

        let listed: Value = client
            .get(format!("{}/api/v1/workbench/skills", server.base))
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["procedure_id"] == json!(procedure_id)));

        let runs: Value = client
            .get(format!("{}/api/v1/workbench/skill-runs", server.base))
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(runs["items"].as_array().unwrap().len() >= 2);
    }

    /// [修改内容→影响范围→验证方式] 验证 learning/run 的 Admin 门控与 reconcile/curiosity 返回结构。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn learning_run_admin_returns_reconcile_and_curiosity_structure() {
        let server = start_workbench_server().await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();

        let resp = client
            .post(format!("{}/api/v1/learning/run", server.base))
            .bearer_auth(&server.owner_token)
            .json(&json!({"max_pairs": 2, "max_llm_calls": 0, "run_curiosity": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        let reconcile = &body["reconcile"];
        for key in [
            "candidates_examined",
            "evidence_links_added",
            "corroborated_claims",
            "workshop_proposals_created",
            "skipped_untrusted",
            "llm_calls",
        ] {
            assert!(reconcile[key].is_number(), "missing {key}: {body}");
        }
        // 临时目录默认无 chat 配置 -> curiosity 必须为 null 而非报错。
        assert!(body.get("curiosity").is_some());
        if server.service.models().chat.is_none() {
            assert!(body["curiosity"].is_null(), "{body}");
        }

        // run_curiosity=false 时不跑求知。
        let no_curiosity: Value = client
            .post(format!("{}/api/v1/learning/run", server.base))
            .bearer_auth(&server.owner_token)
            .json(&json!({"max_pairs": 1, "max_llm_calls": 0, "run_curiosity": false}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(no_curiosity["curiosity"].is_null());
        assert!(no_curiosity["reconcile"]["llm_calls"].is_number());
    }

    fn legacy_groups_sql(conn: &rusqlite::Connection) -> Vec<Value> {
        let mut stmt = conn
            .prepare(
                "SELECT CASE WHEN ko.kind IN ('concept', 'topic') THEN 'concept' ELSE ko.kind END AS shelf,
                        COUNT(*) AS count,
                        COALESCE(SUM(CASE WHEN s.grounding IN ('corroborated', 'well_corroborated') THEN 1 ELSE 0 END), 0) AS corroborated,
                        COALESCE(SUM(CASE WHEN s.grounding = 'single_source' THEN 1 ELSE 0 END), 0) AS single_source,
                        COALESCE(SUM(CASE WHEN s.grounding IS NULL OR s.grounding = 'unsupported' THEN 1 ELSE 0 END), 0) AS unsupported
                 FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 LEFT JOIN canonical_claim_state s ON s.knowledge_id = ko.knowledge_id
                 WHERE ko.state = 'active'
                 GROUP BY shelf
                 ORDER BY count DESC, shelf ASC",
            )
            .unwrap();
        stmt.query_map([], |row| {
            let shelf: String = row.get(0)?;
            let label = match shelf.as_str() {
                "assertion" => "事实主张",
                "procedure" => "程序技能",
                "policy" => "偏好规范",
                "episode" => "情景记录",
                "failure_pattern" => "失败模式",
                "inquiry" => "求知盲区",
                _ => "概念主题",
            };
            Ok(json!({
                "shelf": shelf,
                "label": label,
                "count": row.get::<_, i64>(1)?,
                "corroborated": row.get::<_, i64>(2)?,
                "single_source": row.get::<_, i64>(3)?,
                "unsupported": row.get::<_, i64>(4)?,
            }))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    #[test]
    fn compute_shelves_groups_matches_original_sql_on_all_groundings() {
        let dir = tempfile::tempdir().unwrap();
        let store = gswiki_engine::Store::open(dir.path()).unwrap();
        let conn = store.connection();
        assert_eq!(
            compute_shelves_groups(conn).unwrap(),
            legacy_groups_sql(conn)
        );

        let rows = [
            (
                "g1",
                "assertion",
                "active",
                Some("r1"),
                Some("corroborated"),
            ),
            (
                "g2",
                "assertion",
                "active",
                Some("r2"),
                Some("well_corroborated"),
            ),
            (
                "g3",
                "assertion",
                "active",
                Some("r3"),
                Some("single_source"),
            ),
            ("g4", "assertion", "active", Some("r4"), Some("unsupported")),
            ("g5", "assertion", "active", Some("r5"), None),
            (
                "g6",
                "assertion",
                "active",
                Some("r6"),
                Some("custom_unmapped"),
            ),
            ("g7", "concept", "active", Some("r7"), Some("corroborated")),
            ("g8", "topic", "active", Some("r8"), Some("single_source")),
            ("g9", "policy", "active", Some("r9"), None),
            (
                "g10",
                "policy",
                "retracted",
                Some("r10"),
                Some("corroborated"),
            ),
        ];
        for (id, kind, state, rev, grounding) in rows {
            conn.execute(
                "INSERT INTO knowledge_object(knowledge_id, kind, state, head_revision, revision_no, created_at, updated_at)
                 VALUES (?1,?2,?3,?4,1,'2026-01-01','2026-01-01')",
                rusqlite::params![id, kind, state, rev],
            )
            .unwrap();
            if let Some(rev_id) = rev {
                conn.execute(
                    "INSERT INTO knowledge_revision(revision_id, knowledge_id, revision_no, payload_json, content_hash, recorded_from, origin_trust)
                     VALUES (?1,?2,1,'{}',?1,'2026-01-01','human_asserted')",
                    rusqlite::params![rev_id, id],
                )
                .unwrap();
            }
            if let Some(g) = grounding {
                conn.execute(
                    "INSERT INTO canonical_claim_state(knowledge_id, grounding, evidence_count, independent_sources, computed_at)
                     VALUES (?1,?2,1,1,'2026-01-01')",
                    rusqlite::params![id, g],
                )
                .unwrap();
            }
        }

        let actual = compute_shelves_groups(conn).unwrap();
        assert_eq!(actual, legacy_groups_sql(conn));
        let assertion_group = actual
            .iter()
            .find(|g| g["shelf"] == "assertion")
            .expect("assertion shelf");
        assert_eq!(assertion_group["count"], 6);
        assert_eq!(assertion_group["corroborated"], 2);
        assert_eq!(assertion_group["single_source"], 1);
        assert_eq!(assertion_group["unsupported"], 2);
        let concept_group = actual
            .iter()
            .find(|g| g["shelf"] == "concept")
            .expect("concept shelf");
        assert_eq!(concept_group["count"], 2);
        assert!(!actual.iter().any(|g| g["shelf"] == "inquiry"));
    }

    #[test]
    fn should_serve_cached_ttl_generation_and_refresh_rules() {
        let t0 = std::time::Instant::now();
        let ttl = Duration::from_secs(2);
        assert!(should_serve_cached(t0, t0, 7, 7, ttl, false));
        assert!(should_serve_cached(
            t0 + Duration::from_millis(1999),
            t0,
            7,
            7,
            ttl,
            false
        ));
        assert!(
            !should_serve_cached(t0 + ttl, t0, 7, 7, ttl, false),
            "at exact TTL boundary entry is stale"
        );
        assert!(!should_serve_cached(
            t0 + Duration::from_secs(3),
            t0,
            7,
            7,
            ttl,
            false
        ));
        assert!(
            !should_serve_cached(t0, t0, 7, 8, ttl, false),
            "write generation change invalidates"
        );
        assert!(
            !should_serve_cached(t0, t0, 7, 7, ttl, true),
            "refresh=1 bypasses cache"
        );
        assert!(
            !should_serve_cached(t0, t0 + Duration::from_millis(1), 7, 7, ttl, false),
            "future stored_at is not served"
        );
    }

    #[test]
    fn insert_shelves_cache_entry_bounds_roots_and_evicts_oldest() {
        let base = std::time::Instant::now();
        let mut map = HashMap::new();
        for i in 0..SHELVES_CACHE_MAX_ROOTS {
            insert_shelves_cache_entry(
                &mut map,
                PathBuf::from(format!("/tmp/cache-root-{i}")),
                1,
                base + Duration::from_millis(i as u64),
                json!({"idx": i}),
            );
        }
        assert_eq!(map.len(), SHELVES_CACHE_MAX_ROOTS);
        // Overwriting an existing root at capacity keeps len and updates its payload.
        insert_shelves_cache_entry(
            &mut map,
            PathBuf::from("/tmp/cache-root-5"),
            2,
            base + Duration::from_millis(5),
            json!({"idx": 5, "updated": true}),
        );
        assert_eq!(map.len(), SHELVES_CACHE_MAX_ROOTS);
        assert_eq!(
            map.get(&PathBuf::from("/tmp/cache-root-5"))
                .unwrap()
                .payload["updated"],
            true
        );

        insert_shelves_cache_entry(
            &mut map,
            PathBuf::from("/tmp/cache-root-new"),
            3,
            base + Duration::from_secs(10),
            json!({"idx": "new"}),
        );
        assert_eq!(map.len(), SHELVES_CACHE_MAX_ROOTS);
        assert!(!map.contains_key(&PathBuf::from("/tmp/cache-root-0")));
        assert!(map.contains_key(&PathBuf::from("/tmp/cache-root-new")));
    }

    fn cached_shelves_entry(root: &std::path::Path) -> Option<(u64, std::time::Instant, Value)> {
        let cache = shelves_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache
            .get(root)
            .map(|entry| (entry.generation, entry.stored_at, (*entry.payload).clone()))
    }

    async fn fetch_shelves_json(
        client: &reqwest::Client,
        server: &WorkbenchServer,
        query_suffix: &str,
    ) -> Value {
        client
            .get(format!(
                "{}/api/v1/workbench/shelves{query_suffix}",
                server.base
            ))
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn workbench_shelves_cache_hit_generation_invalidation_and_refresh() {
        let server = start_workbench_server().await;
        let (kid1, _kid2) = seed_canonical_and_deps(&server).await;
        {
            let store = server.service.pool.writer();
            store
                .connection()
                .execute(
                    "UPDATE knowledge_object SET kind = 'assertion' WHERE knowledge_id = ?1",
                    rusqlite::params![kid1],
                )
                .unwrap();
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        let root = server.service.root();

        // 1. First GET populates cache; second GET without refresh serves cached payload unchanged
        // (verified via unchanged stored_at even while raw SQL kind flips behind the cache's back).
        let mut baseline = fetch_shelves_json(&client, &server, "").await;
        assert!(baseline["summary"].is_object());
        let mut baseline_entry = cached_shelves_entry(&root).expect("cache populated");
        let mut hit_verified = false;
        for _ in 0..50 {
            {
                let store = server.service.pool.writer();
                store
                    .connection()
                    .execute(
                        "UPDATE knowledge_object SET kind = 'topic' WHERE knowledge_id = ?1",
                        rusqlite::params![kid1],
                    )
                    .unwrap();
            }
            let fetched = fetch_shelves_json(&client, &server, "").await;
            let entry_now = cached_shelves_entry(&root).unwrap();
            {
                let store = server.service.pool.writer();
                store
                    .connection()
                    .execute(
                        "UPDATE knowledge_object SET kind = 'assertion' WHERE knowledge_id = ?1",
                        rusqlite::params![kid1],
                    )
                    .unwrap();
            }
            if entry_now.1 == baseline_entry.1 {
                assert_eq!(fetched, baseline, "cache hit returns cached JSON");
                hit_verified = true;
                break;
            }
            // Concurrent test in the same process bumped global write_generation; re-baseline.
            baseline = fetch_shelves_json(&client, &server, "?refresh=1").await;
            baseline_entry = cached_shelves_entry(&root).unwrap();
        }
        assert!(hit_verified, "second request should hit cache within TTL");

        // 2. Real engine write bumps write_generation -> immediate invalidation without refresh.
        let before_active = baseline["summary"]["active_total"].as_i64().unwrap();
        {
            let mut store = server.service.pool.writer();
            CanonicalEngine::new(&mut store)
                .publish_with_trust(
                    KnowledgeId::new(),
                    claim_payload("缓存代际失效验证新主张"),
                    None,
                    CommandControl::new("wb-cache-test", "publish", "wb-cache-invalidate-1"),
                    OriginTrust::HumanAsserted,
                )
                .unwrap();
        }
        let after_write = fetch_shelves_json(&client, &server, "").await;
        assert_eq!(
            after_write["summary"]["active_total"].as_i64().unwrap(),
            before_active + 1,
            "engine write (note_write -> write_generation) invalidates shelves cache immediately"
        );

        // 3. Raw SQL insert without note_write is invisible to normal cached reads if cache still
        // valid, but ?refresh=1 must force recompute and refill cache with the fresh payload.
        {
            let store = server.service.pool.writer();
            store
                .connection()
                .execute(
                    "INSERT INTO knowledge_object(knowledge_id, kind, state, head_revision, revision_no, created_at, updated_at)
                     VALUES ('raw_policy_shelf_1', 'policy', 'active', NULL, 1, '2026-01-01', '2026-01-01')",
                    [],
                )
                .unwrap();
        }
        let refreshed = fetch_shelves_json(&client, &server, "?refresh=1").await;
        assert_eq!(
            refreshed["summary"]["active_total"].as_i64().unwrap(),
            before_active + 2,
            "?refresh=1 forces recompute even when write_generation did not change"
        );
        assert!(refreshed["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["shelf"] == "policy" && g["count"] == 1));

        let entry_after_refresh = cached_shelves_entry(&root).expect("cache refilled");
        assert_eq!(
            &entry_after_refresh.2, &refreshed,
            "?refresh=1 backfills cache with freshly computed payload"
        );
        assert!(should_serve_cached(
            std::time::Instant::now(),
            entry_after_refresh.1,
            entry_after_refresh.0,
            entry_after_refresh.0,
            SHELVES_CACHE_TTL,
            false
        ));
    }
}
