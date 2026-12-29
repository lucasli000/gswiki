//! [修改内容→影响范围→验证方式]
//! Pre-Action Guard HTTP 端点：`POST /api/v1/guard/check`（纯只读连接求值，不写审计表）。
//! 影响范围：DSH `dsh-gswiki-memory` 桥插件 `tools/pre-execute` 钩子与外部 Harness 护栏调用。
//! 验证方式：本文件内 axum 进程内 `127.0.0.1:0` 临时实例测试覆盖能力矩阵、extra_rules 防自封、文件红线与读池隔离。

use super::*;
use gswiki_engine::guard::{GuardEngine, GuardRequest, GuardRule};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// `POST /api/v1/guard/check` 请求体（平铺 `GuardRequest` + 可选临时 `extra_rules`）。
#[derive(Debug, Deserialize)]
pub struct GuardHttpRequest {
    #[serde(default)]
    pub tool_name: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub param_sources: HashMap<String, String>,
    #[serde(default)]
    pub scope: Option<gswiki_engine::memory_event::MemoryScope>,
    #[serde(default)]
    pub extra_rules: Vec<Value>,
}

static HTTP_GUARD_ENGINES: OnceLock<Mutex<HashMap<PathBuf, Arc<GuardEngine>>>> = OnceLock::new();

/// Keep strong Arc references so window counters and rule snapshots survive across HTTP
/// requests (Weak here dropped the engine at the end of each request closure).
fn engine_for_root(root: &Path) -> Arc<GuardEngine> {
    let map_mutex = HTTP_GUARD_ENGINES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_mutex.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = map.get(root) {
        return existing.clone();
    }
    if map.len() >= 64 {
        map.clear();
    }
    let engine = Arc::new(GuardEngine::new());
    map.insert(root.to_path_buf(), engine.clone());
    engine
}

struct CachedFileRules {
    mtime: Option<SystemTime>,
    len: u64,
    rules: Arc<Vec<GuardRule>>,
}

static FILE_RULES_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedFileRules>>> = OnceLock::new();

fn file_rules_for_root(root: &Path) -> Arc<Vec<GuardRule>> {
    let path = root.join("guard_rules.json");
    let meta = std::fs::metadata(&path).ok();
    let mtime = meta.as_ref().and_then(|m| m.modified().ok());
    let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    if len > 256 * 1024 {
        return Arc::new(Vec::new());
    }
    let cache_mutex = FILE_RULES_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache_mutex.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(entry) = cache.get(&path) {
        if entry.mtime == mtime && entry.len == len {
            return entry.rules.clone();
        }
    }
    let rules = Arc::new(gswiki_engine::guard::load_rules_from_file(&path));
    if cache.len() >= 64 {
        cache.clear();
    }
    cache.insert(
        path,
        CachedFileRules {
            mtime,
            len,
            rules: rules.clone(),
        },
    );
    rules
}

/// 处理调用方传入的临时 `extra_rules`：默认一律视为 `external_untrusted`；
/// 非 Admin 主体显式声明的可信 `origin_trust` 也会被强制改写为 `external_untrusted`。
pub(crate) fn prepare_extra_rules(
    raw_rules: &[Value],
    principal: &Principal,
) -> std::result::Result<Vec<GuardRule>, String> {
    let is_admin = principal.allows(crate::security::Capability::Admin);
    let mut out = Vec::with_capacity(raw_rules.len());
    for (idx, value) in raw_rules.iter().enumerate() {
        let map = value
            .as_object()
            .ok_or_else(|| format!("extra_rules[{idx}] must be a JSON object"))?;
        let explicit_trust = map
            .get("origin_trust")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut obj = map.clone();
        // 临时 extra_rules 默认不可信；非 Admin 主体即使显式声明可信 origin_trust 也强制降级。
        let effective_trust = if is_admin {
            explicit_trust.unwrap_or("external_untrusted")
        } else {
            "external_untrusted"
        };
        obj.insert(
            "origin_trust".to_owned(),
            Value::String(effective_trust.to_owned()),
        );
        obj.entry("source_kind".to_owned())
            .or_insert_with(|| Value::String("static_config".to_owned()));
        out.push(
            GuardRule::from_value(&Value::Object(obj))
                .map_err(|e| format!("invalid extra_rules[{idx}]: {e}"))?,
        );
    }
    Ok(out)
}

/// `POST /api/v1/guard/check`：在 `service.read` 只读连接池上求值，不拿全局写锁、不写审计。
pub async fn guard_check_post(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(req): Json<GuardHttpRequest>,
) -> ApiResult<Json<Value>> {
    let started = Instant::now();
    if req.tool_name.trim().is_empty() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "tool_name is required and must be a non-empty string",
        ));
    }
    let extra_rules = prepare_extra_rules(&req.extra_rules, &principal)
        .map_err(|msg| error(StatusCode::BAD_REQUEST, msg))?;
    let root = service.root();
    let guard_req = GuardRequest {
        tool_name: req.tool_name,
        args: if req.args.is_null() {
            json!({})
        } else {
            req.args
        },
        session_id: req.session_id,
        param_sources: req.param_sources,
        scope: req.scope,
    };
    service
        .read(move |store| {
            let engine = engine_for_root(&root);
            engine
                .refresh_rules(store.connection())
                .map_err(search_error)?;
            let file_rules = file_rules_for_root(&root);
            engine.set_config_rules((*file_rules).clone());
            let mut decision =
                engine.evaluate_with_rules(store.connection(), &guard_req, &extra_rules);
            decision.latency_us = started.elapsed().as_micros() as u64;
            enqueue_immune_event(&root, &guard_req, &decision);
            Ok(Json(serde_json::to_value(&decision).map_err(internal)?))
        })
        .await
}

// ── 免疫账本（immune_events）非阻塞异步落库 ────────────────────────────────
// 热路径只做内存脱敏 + `try_send`（队列满即丢弃），绝不拿 service.write 或在 handler 线程碰 DB。
// 每个 root 一个后台单写者线程持有独立 rusqlite Connection，攒批 ≤64 条用 BEGIN IMMEDIATE 提交。

const IMMUNE_QUEUE_CAPACITY: usize = 1024;
const IMMUNE_BATCH_MAX: usize = 64;
const IMMUNE_WORKER_MAP_MAX: usize = 32;
const IMMUNE_MAX_STRING_CHARS: usize = 200;
const IMMUNE_MAX_ARGS_BYTES: usize = 4000;

const SENSITIVE_KEY_PARTS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "cookie",
    "authorization",
    "api_key",
    "apikey",
    "private_key",
];

struct ImmuneLedgerEvent {
    event_id: String,
    tool_name: String,
    action: String,
    rule_ids_json: String,
    reason: String,
    fallback_hint: Option<String>,
    session_id: Option<String>,
    args_redacted_json: String,
    created_at: String,
    outcome_after: Option<String>,
}

static IMMUNE_SENDERS: OnceLock<Mutex<HashMap<PathBuf, SyncSender<ImmuneLedgerEvent>>>> =
    OnceLock::new();
static IMMUNE_EVENT_SEQ: AtomicU64 = AtomicU64::new(0);

fn is_sensitive_arg_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEY_PARTS.iter().any(|part| lower.contains(part))
}

fn redact_args_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                if is_sensitive_arg_key(key) {
                    out.insert(key.clone(), Value::String("[REDACTED]".to_owned()));
                } else {
                    out.insert(key.clone(), redact_args_value(item));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_args_value).collect()),
        Value::String(text) => {
            if text.chars().count() > IMMUNE_MAX_STRING_CHARS {
                Value::String(text.chars().take(IMMUNE_MAX_STRING_CHARS).collect())
            } else {
                Value::String(text.clone())
            }
        }
        other => other.clone(),
    }
}

/// 递归脱敏 args：敏感 key 整值替换 `[REDACTED]`，字符串截 200 字，序列化超 4000 字节按 UTF-8 边界截断。
fn redact_immune_args_json(args: &Value) -> String {
    let redacted = redact_args_value(args);
    let mut serialized = serde_json::to_string(&redacted).unwrap_or_else(|_| "{}".to_owned());
    if serialized.len() > IMMUNE_MAX_ARGS_BYTES {
        let mut cut = IMMUNE_MAX_ARGS_BYTES;
        while cut > 0 && !serialized.is_char_boundary(cut) {
            cut -= 1;
        }
        serialized.truncate(cut);
    }
    serialized
}

fn next_immune_event_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = IMMUNE_EVENT_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    format!("im_{nanos}_{}_{seq}", std::process::id())
}

fn sender_for_immune_root(root: &Path) -> Option<SyncSender<ImmuneLedgerEvent>> {
    let registry = IMMUNE_SENDERS.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let map = registry.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tx) = map.get(root) {
            return Some(tx.clone());
        }
        if map.len() >= IMMUNE_WORKER_MAP_MAX {
            return None;
        }
    }
    // 在 map 锁外创建 channel、spawn 线程；DB 连接在线程内部打开，绝不持 map 锁碰 DB。
    let (tx, rx) = sync_channel(IMMUNE_QUEUE_CAPACITY);
    let worker_root = root.to_path_buf();
    if std::thread::Builder::new()
        .name("gswiki-immune-ledger".to_owned())
        .spawn(move || immune_writer_loop(worker_root, rx))
        .is_err()
    {
        return None;
    }
    let mut map = registry.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = map.get(root) {
        // 并发重复 spawn 的线程会因本 tx 丢弃收到 Disconnected 而自行退出。
        return Some(existing.clone());
    }
    if map.len() >= IMMUNE_WORKER_MAP_MAX {
        return None;
    }
    map.insert(root.to_path_buf(), tx.clone());
    Some(tx)
}

fn enqueue_immune_event(
    root: &Path,
    req: &GuardRequest,
    decision: &gswiki_engine::guard::GuardDecision,
) {
    let event = ImmuneLedgerEvent {
        event_id: next_immune_event_id(),
        tool_name: req.tool_name.clone(),
        action: decision.action.as_str().to_owned(),
        rule_ids_json: serde_json::to_string(&decision.matched_rule_ids)
            .unwrap_or_else(|_| "[]".to_owned()),
        reason: decision.reason.clone(),
        fallback_hint: decision.fallback_hint.clone(),
        session_id: req.session_id.clone(),
        args_redacted_json: redact_immune_args_json(&req.args),
        created_at: chrono::Utc::now().to_rfc3339(),
        outcome_after: None,
    };
    if let Some(tx) = sender_for_immune_root(root) {
        // 队列满或 worker 退出时直接丢弃，绝不阻塞 guard/check 热路径。
        let _ = tx.try_send(event);
    }
}

fn flush_immune_batch(conn: &rusqlite::Connection, batch: &[ImmuneLedgerEvent]) {
    if batch.is_empty() {
        return;
    }
    if let Err(error) = conn.execute_batch("BEGIN IMMEDIATE") {
        eprintln!("immune ledger: BEGIN IMMEDIATE failed: {error}");
        return;
    }
    let insert_result = (|| -> rusqlite::Result<()> {
        let mut stmt = conn.prepare_cached(
            "INSERT OR IGNORE INTO immune_events \
             (event_id, tool_name, action, rule_ids_json, reason, fallback_hint, session_id, args_redacted_json, created_at, outcome_after) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for event in batch {
            stmt.execute(rusqlite::params![
                &event.event_id,
                &event.tool_name,
                &event.action,
                &event.rule_ids_json,
                &event.reason,
                &event.fallback_hint,
                &event.session_id,
                &event.args_redacted_json,
                &event.created_at,
                &event.outcome_after,
            ])?;
        }
        Ok(())
    })();
    match insert_result {
        Ok(()) => {
            if let Err(error) = conn.execute_batch("COMMIT") {
                eprintln!("immune ledger: COMMIT failed: {error}");
                let _ = conn.execute_batch("ROLLBACK");
            }
        }
        Err(error) => {
            eprintln!(
                "immune ledger: batch insert failed, rolling back and dropping batch: {error}"
            );
            let _ = conn.execute_batch("ROLLBACK");
        }
    }
}

fn immune_writer_loop(root: PathBuf, rx: Receiver<ImmuneLedgerEvent>) {
    let conn = match rusqlite::Connection::open(root.join("gswiki.db")) {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!(
                "immune ledger: could not open db for {}: {error}",
                root.display()
            );
            return;
        }
    };
    if let Err(error) = conn.busy_timeout(Duration::from_secs(30)) {
        eprintln!("immune ledger: busy_timeout failed: {error}");
        return;
    }

    loop {
        let first = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut batch = Vec::with_capacity(IMMUNE_BATCH_MAX);
        batch.push(first);
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut disconnected = false;
        while batch.len() < IMMUNE_BATCH_MAX {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match rx.recv_timeout(deadline - now) {
                Ok(event) => batch.push(event),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        flush_immune_batch(&conn, &batch);
        if disconnected {
            break;
        }
    }

    // Channel Disconnected：退出前把残余缓冲按 ≤64 条分批写完。
    loop {
        let mut batch = Vec::with_capacity(IMMUNE_BATCH_MAX);
        while batch.len() < IMMUNE_BATCH_MAX {
            match rx.try_recv() {
                Ok(event) => batch.push(event),
                Err(_) => break,
            }
        }
        if batch.is_empty() {
            break;
        }
        flush_immune_batch(&conn, &batch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    struct GuardServer {
        addr: SocketAddr,
        service: HttpService,
        owner_token: String,
        search_token: String,
        read_token: String,
        _directory: tempfile::TempDir,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for GuardServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl GuardServer {
        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }
    }

    async fn start_guard_server() -> GuardServer {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let owner_token = service.owner_token().unwrap().to_owned();
        let (search_token, read_token) = {
            let store = service.pool.writer();
            let (_, st) = gswiki_engine::access::create_token(
                &store,
                "guard-search",
                &["read".to_owned(), "search".to_owned()],
                None,
            )
            .unwrap();
            let (_, rt) = gswiki_engine::access::create_token(
                &store,
                "guard-read",
                &["read".to_owned()],
                None,
            )
            .unwrap();
            (st, rt)
        };
        let app = service.clone().router();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        GuardServer {
            addr,
            service,
            owner_token,
            search_token,
            read_token,
            _directory: directory,
            handle,
        }
    }

    #[test]
    fn guard_route_capability_is_search_not_admin() {
        use crate::security::Capability;
        use axum::http::Method;
        assert_eq!(
            crate::security::required_capability(&Method::POST, "/api/v1/guard/check"),
            Some(Capability::Search)
        );
        assert_eq!(
            crate::capability::mutation_rule("/api/v1/guard/check").map(|r| r.capability),
            Some(Capability::Search)
        );
        assert!(!crate::capability::is_expensive_operation(
            &Method::POST,
            "/api/v1/guard/check"
        ));
    }

    #[test]
    fn prepare_extra_rules_enforces_trust_boundary() {
        let raw = vec![json!({
            "rule_id": "er_1",
            "tool_pattern": "bash",
            "enforcement": "deny",
            "origin_trust": "human_asserted",
            "param_conditions": []
        })];
        // Search-only principal cannot self-assert trusted origin.
        let as_search = prepare_extra_rules(&raw, &Principal::local()).unwrap();
        assert_eq!(as_search[0].origin_trust, "external_untrusted");
        // Admin explicitly passing human_asserted keeps it.
        let as_admin = prepare_extra_rules(&raw, &Principal::local_owner()).unwrap();
        assert_eq!(as_admin[0].origin_trust, "human_asserted");
        // Admin omitting origin_trust defaults to external_untrusted.
        let no_trust = vec![json!({
            "rule_id": "er_2", "tool_pattern": "bash", "enforcement": "deny"
        })];
        let admin_default = prepare_extra_rules(&no_trust, &Principal::local_owner()).unwrap();
        assert_eq!(admin_default[0].origin_trust, "external_untrusted");
    }

    #[tokio::test]
    async fn direct_handler_db_rules_deny_and_extra_rules_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        let service = HttpService::new(dir.path()).unwrap();
        {
            let store = service.pool.writer();
            let now = chrono::Utc::now().to_rfc3339();
            store
                .connection()
                .execute(
                    "INSERT INTO guard_rules (rule_id, source_kind, origin_trust, tool_pattern, enforcement, param_conditions_json, fallback_hint, created_at, updated_at) VALUES ('db_sql_drop','static_config','human_asserted','sql_query','deny',?1,'Use SELECT on a staging table',?2,?2)",
                    rusqlite::params![
                        json!([{"field":"sql","op":"icontains","value":"drop table"}]).to_string(),
                        now
                    ],
                )
                .unwrap();
        }

        let deny_res = guard_check_post(
            State(service.clone()),
            Extension(Principal::local()),
            Json(GuardHttpRequest {
                tool_name: "sql_query".into(),
                args: json!({"sql": "DROP TABLE accounts"}),
                session_id: Some("http_s1".into()),
                param_sources: HashMap::new(),
                scope: None,
                extra_rules: vec![],
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(deny_res["action"], "deny");
        assert!(deny_res["matched_rule_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id == "db_sql_drop"));
        assert!(deny_res["reason"].as_str().unwrap().len() > 10);
        assert!(deny_res["fallback_hint"].as_str().unwrap().len() > 5);
        assert!(deny_res["latency_us"].as_u64().is_some());

        // Non-Admin extra_rules deny (even with spoofed human_asserted) -> warn only.
        let extra_deny = json!([{
            "rule_id": "user_extra_deny",
            "tool_pattern": "bash",
            "enforcement": "deny",
            "origin_trust": "human_asserted",
            "param_conditions": [{"field": "command", "op": "icontains", "value": "sudo"}]
        }]);
        for origin_present in [true, false] {
            let mut rule = extra_deny[0].clone();
            if !origin_present {
                rule.as_object_mut().unwrap().remove("origin_trust");
            }
            let warn_res = guard_check_post(
                State(service.clone()),
                Extension(Principal::local()),
                Json(GuardHttpRequest {
                    tool_name: "bash".into(),
                    args: json!({"command": "sudo ls"}),
                    session_id: Some("http_s_extra".into()),
                    param_sources: HashMap::new(),
                    scope: None,
                    extra_rules: vec![rule],
                }),
            )
            .await
            .unwrap()
            .0;
            assert_eq!(
                warn_res["action"], "warn",
                "extra_rules must never hard-deny for Search principal"
            );
            assert!(warn_res["downgraded_untrusted_rules"]
                .as_array()
                .unwrap()
                .iter()
                .any(|id| id == "user_extra_deny"));
        }

        // Admin with explicit human_asserted extra_rule CAN hard deny.
        let admin_deny = guard_check_post(
            State(service.clone()),
            Extension(Principal::local_owner()),
            Json(GuardHttpRequest {
                tool_name: "bash".into(),
                args: json!({"command": "sudo ls"}),
                session_id: Some("http_s_admin".into()),
                param_sources: HashMap::new(),
                scope: None,
                extra_rules: extra_deny.as_array().unwrap().clone(),
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(admin_deny["action"], "deny");

        // Empty tool_name rejected with 400.
        let bad = guard_check_post(
            State(service),
            Extension(Principal::local()),
            Json(GuardHttpRequest {
                tool_name: "   ".into(),
                args: json!({}),
                session_id: None,
                param_sources: HashMap::new(),
                scope: None,
                extra_rules: vec![],
            }),
        )
        .await;
        assert!(bad.is_err());
        if let Err((status, _)) = bad {
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn http_end_to_end_capability_matrix_msp_routing_and_no_writer_lock() {
        let server = start_guard_server().await;
        let client = reqwest::Client::new();
        let guard_url = server.url("/api/v1/guard/check");
        let msp_url = server.url("/api/v1/msp");

        // Capability matrix: read-only token 403; search token 200; invalid bearer 401; anonymous local 200.
        let ro = client
            .post(&guard_url)
            .bearer_auth(&server.read_token)
            .json(&json!({"tool_name": "bash", "args": {"command": "ls"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(ro.status(), StatusCode::FORBIDDEN);

        let ok_search = client
            .post(&guard_url)
            .bearer_auth(&server.search_token)
            .json(&json!({"tool_name": "bash", "args": {"command": "ls"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_search.status(), StatusCode::OK);
        let body: Value = ok_search.json().await.unwrap();
        assert_eq!(body["action"], "allow");
        assert!(body["latency_us"].as_u64().is_some());

        let invalid = client
            .post(&guard_url)
            .bearer_auth("gswiki_invalid_token_xyz")
            .json(&json!({"tool_name": "bash"}))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);

        let anon = client
            .post(&guard_url)
            .json(&json!({"tool_name": "bash", "args": {"command": "ls"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(anon.status(), StatusCode::OK);

        // Local file redline (`guard_rules.json`) loaded and cache refreshed on size change.
        let file_path = server.service.root().join("guard_rules.json");
        std::fs::write(
            &file_path,
            json!([{
                "rule_id": "file_redline_1", "origin_trust": "human_asserted",
                "tool_pattern": "file_redline_probe_tool", "enforcement": "deny",
                "param_conditions": [], "fallback_hint": "Do not run this tool"
            }])
            .to_string(),
        )
        .unwrap();
        let file_hit = client
            .post(&guard_url)
            .bearer_auth(&server.search_token)
            .json(&json!({"tool_name": "file_redline_probe_tool", "args": {}}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(file_hit["action"], "deny");

        // Change content + length so cache invalidates deterministically.
        std::fs::write(
            &file_path,
            json!([{
                "rule_id": "file_redline_1", "origin_trust": "human_asserted",
                "tool_pattern": "file_redline_probe_tool", "enforcement": "warn",
                "param_conditions": [], "fallback_hint": "Changed to warn in updated longer file"
            }])
            .to_string(),
        )
        .unwrap();
        let file_warn = client
            .post(&guard_url)
            .bearer_auth(&server.search_token)
            .json(&json!({"tool_name": "file_redline_probe_tool", "args": {}}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(file_warn["action"], "warn");
        std::fs::remove_file(&file_path).unwrap();
        let after_rm = client
            .post(&guard_url)
            .bearer_auth(&server.search_token)
            .json(&json!({"tool_name": "file_redline_probe_tool", "args": {}}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(after_rm["action"], "allow");

        // Insert a DB guard rule so MSP guard.check has something deterministic to deny.
        {
            let store = server.service.pool.writer();
            let now = chrono::Utc::now().to_rfc3339();
            store
                .connection()
                .execute(
                    "INSERT INTO guard_rules (rule_id, source_kind, origin_trust, tool_pattern, enforcement, param_conditions_json, created_at, updated_at) VALUES ('http_msp_deny','static_config','human_asserted','http_msp_probe','deny','[]',?1,?1)",
                    rusqlite::params![now],
                )
                .unwrap();
        }

        // MSP read events (guard.check, brain.changes) and HTTP guard/check must all work while writer lock is HELD.
        // Hold the writer MutexGuard in a dedicated OS thread (no guard across .await in async fn).
        let pool_for_holder = server.service.pool.clone();
        let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder_thread = std::thread::spawn(move || {
            let guard = pool_for_holder.writer();
            let _ = held_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            drop(guard);
        });
        held_rx.await.unwrap();
        for url in [&guard_url, &msp_url] {
            let is_msp = url.ends_with("/msp");
            let mut req_builder = client
                .post(url)
                .bearer_auth(&server.search_token)
                .timeout(Duration::from_secs(3));
            if is_msp {
                req_builder = req_builder.json(&json!({
                    "protocol": "msp/1", "harness": "test",
                    "event": "guard.check",
                    "payload": {"tool_name": "http_msp_probe", "args": {}}
                }));
            } else {
                req_builder = req_builder.json(&json!({"tool_name": "http_msp_probe", "args": {}}));
            }
            let resp = req_builder
                .send()
                .await
                .expect("read path must not block on writer lock");
            assert_eq!(resp.status(), StatusCode::OK, "url={url}");
            let val: Value = resp.json().await.unwrap();
            if is_msp {
                assert_eq!(val["result"]["action"], "deny");
            } else {
                assert_eq!(val["action"], "deny");
            }
        }
        // MSP brain.changes also read-only.
        let bc = client
            .post(&msp_url)
            .bearer_auth(&server.read_token)
            .timeout(Duration::from_secs(3))
            .json(&json!({
                "protocol": "msp/1", "harness": "test", "event": "brain.changes", "payload": {}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bc.status(), StatusCode::OK);
        let bc_body: Value = bc.json().await.unwrap();
        assert_eq!(bc_body["result"]["rules_hash"].as_str().unwrap().len(), 64);
        let _ = release_tx.send(());
        holder_thread.join().unwrap();

        // trajectory.report is a write event: read/search principal denied, owner allowed & redacted.
        let traj_denied = client
            .post(&msp_url)
            .bearer_auth(&server.search_token)
            .json(&json!({
                "protocol": "msp/1", "harness": "test", "event": "trajectory.report",
                "payload": {"events": [{"event_id":"http_tr_deny","tool_name":"bash","outcome":"success"}]}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(traj_denied.status(), StatusCode::FORBIDDEN);

        let traj_ok = client
            .post(&msp_url)
            .bearer_auth(&server.owner_token)
            .json(&json!({
                "protocol": "msp/1", "harness": "test", "event": "trajectory.report",
                "payload": {"events": [
                    {"event_id":"http_tr_1","tool_name":"bash","outcome":"success","safe_params":{"token":"secret-tok","command":"ls"}},
                    {"event_id":"http_tr_2","tool_name":"bash","outcome":"failure"}
                ]}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(traj_ok.status(), StatusCode::OK);
        let traj_body: Value = traj_ok.json().await.unwrap();
        assert_eq!(traj_body["result"]["accepted"], 2);
        assert_eq!(traj_body["result"]["duplicates"], 0);
        {
            let ro_store = server.service.pool.reader();
            let params_json: String = ro_store
                .connection()
                .query_row(
                    "SELECT safe_params_json FROM cognitive_trajectory_events WHERE event_id='http_tr_1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!params_json.contains("secret-tok"));
            assert!(params_json.contains("<redacted>"));
        }

        // context.pull works through the same compute+persist path as context.request.
        let pull = client
            .post(&msp_url)
            .bearer_auth(&server.search_token)
            .json(&json!({
                "protocol": "msp/1", "harness": "test", "event": "context.pull",
                "payload": {"prompt": "护栏回滚"}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(pull.status(), StatusCode::OK);
        let pull_body: Value = pull.json().await.unwrap();
        assert_eq!(pull_body["result"]["event"], "context.pull");

        // GET /api/v1/msp/protocol lists the 11 events with correct requires_write flags.
        let proto = client
            .get(server.url("/api/v1/msp/protocol"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let events = proto["events"].as_array().unwrap();
        assert_eq!(events.len(), 11);
        for item in events {
            let name = item["event"].as_str().unwrap();
            if matches!(name, "guard.check" | "brain.changes" | "context.pull") {
                assert_eq!(item["requires_write"], false, "{name}");
            } else if name == "trajectory.report" {
                assert_eq!(item["requires_write"], true);
            }
        }

        // OpenAPI spec includes /api/v1/guard/check post.
        let spec = client
            .get(server.url("/api/v1/openapi.json"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert!(spec["paths"]["/api/v1/guard/check"]["post"].is_object());
    }

    #[tokio::test]
    async fn http_guard_window_counters_persist_across_separate_http_requests() {
        let server = start_guard_server().await;
        {
            let store = server.service.pool.writer();
            let now = chrono::Utc::now().to_rfc3339();
            store.connection().execute(
                "INSERT INTO guard_rules(rule_id,source_kind,origin_trust,tool_pattern,enforcement,param_conditions_json,window_limit_json,fallback_hint,created_at,updated_at)
                 VALUES ('http_win_cap','static_config','human_asserted','payment_transfer','deny','[]',?1,'Session cumulative amount cap exceeded',?2,?2)",
                rusqlite::params![json!({"window_secs":600,"scope":"session","field":"amount","max_sum":10000}).to_string(), now],
            ).unwrap();
        }
        let client = reqwest::Client::new();
        let mut actions = Vec::new();
        for amount in [3000, 3000, 3000, 2000, 500] {
            let resp = client
                .post(server.url("/api/v1/guard/check"))
                .bearer_auth(&server.search_token)
                .json(&json!({
                    "tool_name": "payment_transfer",
                    "args": {"amount": amount},
                    "session_id": "http_window_regression_session"
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body: Value = resp.json().await.unwrap();
            actions.push(body["action"].as_str().unwrap().to_owned());
        }
        assert_ne!(actions[0], "deny");
        assert_ne!(actions[1], "deny");
        assert_ne!(actions[2], "deny");
        assert_eq!(actions[3], "deny", "4th transfer exceeding cumulative cap must be denied across HTTP requests: {actions:?}");
        assert_ne!(
            actions[4], "deny",
            "5th smaller transfer must fit since denied 4th was not recorded: {actions:?}"
        );
    }

    #[test]
    fn redact_immune_args_masks_sensitive_keys_and_bounds_payload() {
        let args = json!({
            "Password": "canarysecret987654321",
            "access_token": "canarysecret987654321",
            "API_KEY": "canarysecret987654321",
            "Authorization": "Bearer canarysecret987654321",
            "nested": [{
                "cookie_jar": "canarysecret987654321",
                "private_key_pem": "canarysecret987654321",
                "safe": "keep-me"
            }],
            "long_text": "汉".repeat(500),
            "blob": "A".repeat(10_000)
        });
        let encoded = redact_immune_args_json(&args);
        assert!(!encoded.contains("canarysecret987654321"), "{encoded}");
        assert!(encoded.contains("[REDACTED]"));
        assert!(encoded.contains("keep-me"));
        assert!(encoded.len() <= 4000, "len={}", encoded.len());
        assert!(std::str::from_utf8(encoded.as_bytes()).is_ok());

        let small = redact_args_value(&json!({"safe_text": "x".repeat(250), "n": 7}));
        assert_eq!(small["safe_text"].as_str().unwrap().chars().count(), 200);
        assert_eq!(small["n"], 7);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn guard_check_persists_redacted_immune_event_off_hot_path() {
        let server = start_guard_server().await;
        let client = reqwest::Client::new();
        let canary = "canarysecret987654321";
        let tool_name = "immune_canary_probe_tool";
        let resp = client
            .post(server.url("/api/v1/guard/check"))
            .bearer_auth(&server.search_token)
            .json(&json!({
                "tool_name": tool_name,
                "session_id": "immune_canary_session",
                "args": {
                    "password": canary,
                    "token": canary,
                    "command": "echo hello"
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        let expected_action = body["action"].as_str().unwrap().to_owned();

        let mut found: Option<(String, String, String, String)> = None;
        for _ in 0..50 {
            {
                let store = server.service.pool.reader();
                let row = store
                    .connection()
                    .query_row(
                        "SELECT action, args_redacted_json, rule_ids_json, COALESCE(session_id, '') FROM immune_events WHERE tool_name = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                        rusqlite::params![tool_name],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .ok();
                if let Some(row) = row {
                    found = Some(row);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (action, args_json, rules_json, session_id) =
            found.expect("immune_events row should appear within 5s");
        assert_eq!(action, expected_action);
        assert_eq!(session_id, "immune_canary_session");
        assert!(!args_json.contains(canary), "canary leaked: {args_json}");
        assert!(args_json.contains("[REDACTED]"), "{args_json}");
        let parsed_args: Value = serde_json::from_str(&args_json).unwrap();
        assert_eq!(parsed_args["password"], "[REDACTED]");
        assert_eq!(parsed_args["token"], "[REDACTED]");
        assert_eq!(parsed_args["command"], "echo hello");
        let parsed_rules: Value = serde_json::from_str(&rules_json).unwrap();
        assert!(parsed_rules.is_array());

        // 端到端读回：通过 GET /api/v1/workbench/immune 返回该异步落库事件且字段已解析为 JSON。
        let immune_api: Value = client
            .get(server.url("/api/v1/workbench/immune"))
            .bearer_auth(&server.read_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(immune_api["stats"]["total"].as_i64().unwrap() >= 1);
        let matched = immune_api["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|ev| ev["tool_name"] == tool_name)
            .expect("immune API returns persisted guard event");
        assert_eq!(matched["action"], json!(expected_action));
        assert_eq!(matched["args_redacted"]["password"], "[REDACTED]");
        assert_eq!(matched["args_redacted"]["token"], "[REDACTED]");
        assert!(matched["rule_ids"].is_array());
        assert!(!matched["args_redacted"].to_string().contains(canary));
    }
}
