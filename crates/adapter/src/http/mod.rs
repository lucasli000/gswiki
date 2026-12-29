//! [修改内容→影响范围→验证方式]
//! 同源托管浏览器 Wiki 与 JSON API；按搜索操作投影场景，不泄漏其他查询结果。
//! 限制请求体、并发和处理时间，仅由调用方显式绑定地址；测试覆盖 API、场景与静态站点。

pub(crate) use crate::security::{Principal, SecurityConfig};
pub(crate) use crate::McpService;
pub(crate) use anyhow::Result;
pub(crate) use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Extension, Path as AxumPath, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Json, Response,
    },
    routing::{get, post},
    Router,
};
pub(crate) use futures_util::Stream;
pub(crate) use gswiki_domain::{
    DimensionKey, KnowledgeId, OperationId, QuerySpec, SnapshotId, SnapshotSelector,
};
pub(crate) use gswiki_engine::{
    attach_dimension, project_positions, recall, review_memory, CommandControl, DimensionInput,
    DimensionService, EngineError, EvidenceService, MemoryService, OrganizerService,
    ProposalBatchInput, ProposalStatus, SearchService, Store, WorkshopKind, WorkshopService,
};
pub(crate) use serde::Deserialize;
pub(crate) use serde_json::{json, Value};
pub(crate) use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
pub(crate) use tower::limit::ConcurrencyLimitLayer;
pub(crate) use tower_http::{
    services::{ServeDir, ServeFile},
    timeout::TimeoutLayer,
};

mod agent;
mod assets;
mod capture;
mod documents;
mod evals;
mod fsapi;
mod guard_api;
mod import;
mod jobs;
mod memory;
mod metrics;
mod openapi;
mod recall_api;
mod recall_pooled_api;
mod relations;
mod session;
mod skills;
mod system;
mod workbench_api;
mod workshop;

use self::agent::*;
use self::assets::*;
use self::capture::*;
use self::documents::*;
use self::evals::*;
use self::fsapi::*;
use self::import::documents_import_post;
use self::jobs::*;
use self::memory::*;
use self::openapi::*;
use self::recall_api::*;
use self::relations::*;
use self::session::*;
use self::skills::*;
use self::system::*;
use self::workshop::*;

const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_REQUESTS: usize = 64;
const REQUEST_TIMEOUT_SECONDS: u64 = 30;
/// Budget for operations that are honestly long: a 200-query evaluation measured
/// 74 seconds, and lying about the timeout only moves the failure.
/// Budget for operations that are honestly long: a 200-query evaluation measured
/// 74 seconds and the catalogue import touches 112 files, so the 30-second default
/// only guaranteed a 408.
const REQUEST_LONG_TIMEOUT_SECONDS: u64 = 600;

type ApiResult<T> = std::result::Result<T, (StatusCode, Json<Value>)>;

/// Connection pool for the HTTP surface.
///
/// SQLite in WAL mode allows many concurrent readers alongside one writer, so
/// the previous single `Mutex<Store>` serialized every request — eight parallel
/// searches pushed `health` to 7.1s. Reads now draw from a small pool of
/// read-only connections while writes keep the single writer.
struct StorePool {
    writer: std::sync::Mutex<Store>,
    readers: Vec<std::sync::Mutex<Store>>,
    cursor: std::sync::atomic::AtomicUsize,
}

impl StorePool {
    fn open(root: impl AsRef<Path>, readers: usize) -> Result<Self> {
        let root = root.as_ref();
        // The writer opens first so schema and migrations exist before any read-only
        // handle is created. It also takes the advisory writer lock, so a second long
        // lived owner fails fast instead of racing through a busy timeout.
        let writer = Store::open_exclusive(root)?;
        let mut handles = Vec::with_capacity(readers);
        for _ in 0..readers {
            handles.push(std::sync::Mutex::new(Store::open_read_only(root)?));
        }
        Ok(Self {
            writer: std::sync::Mutex::new(writer),
            readers: handles,
            cursor: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn reader(&self) -> std::sync::MutexGuard<'_, Store> {
        let index = self
            .cursor
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            % self.readers.len();
        match self.readers[index].lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn writer(&self) -> std::sync::MutexGuard<'_, Store> {
        match self.writer.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl std::fmt::Debug for StorePool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StorePool")
            .field("readers", &self.readers.len())
            .finish()
    }
}

#[derive(Clone)]
pub struct HttpService {
    pool: Arc<StorePool>,
    root: Arc<PathBuf>,
    security: SecurityConfig,
    /// Set by `serve`; used for bind-safety checks and the health report.
    bind_addr: Option<SocketAddr>,
    /// Coarse traffic counters: a proxied deployment is misconfigured if every request
    /// is still classified local, so this is the one number that proves the proxy proof
    /// is arriving. Aggregates only; no identities.
    requests_local: Arc<std::sync::atomic::AtomicU64>,
    requests_remote: Arc<std::sync::atomic::AtomicU64>,
    /// Swapped atomically on configuration apply so in-flight requests keep the
    /// provider set they started with.
    models: Arc<std::sync::RwLock<Arc<gswiki_engine::model::ModelRegistry>>>,
    /// Remote-principal budget for expensive operations (jobs, LLM runs, vector rebuilds).
    budget: Arc<crate::budget::OperationBudget>,
    /// Browser session cookie lifetime (absolute) and idle timeout.
    session_ttl_hours: i64,
    session_idle_hours: i64,
    /// Throttle for session-login attempts, keyed by client IP.
    login_budget: Arc<crate::budget::OperationBudget>,
    web_root: Option<Arc<PathBuf>>,
    /// Local owner credential. Present when the service minted one at startup.
    owner_token: Option<String>,
}

impl HttpService {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        // Four readers comfortably covers a local Harness driving a handful of
        // concurrent calls without holding four SQLite connections per idle client.
        // reader 池容量决定高并发下冷查询是否拖累热查询（R65/66 实测：
        // 池 8 在 16 并发时热词 p95 被拖至 762ms，池 16 时回落至 95ms）。
        // 容量应与预期并发数匹配，部署后可用 GSWIKI_READERS 调整，默认 16。
        let readers = std::env::var("GSWIKI_READERS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(16);
        let pool = StorePool::open(&root, readers)?;
        let config = gswiki_engine::model::load_config(&root)?;
        let registry = gswiki_engine::model::ModelRegistry::build(config, &root);
        for warning in &registry.warnings {
            eprintln!("model provider warning: {warning}");
        }
        // Host paths are a capability: asset import only reads from explicit roots, and the
        // default root is created up front so a fresh install has somewhere to drop files.
        if let Err(error) = std::fs::create_dir_all(root.join("imports")) {
            eprintln!("could not create the default import root: {error}");
        }
        let mut service = Self {
            pool: Arc::new(pool),
            root: Arc::new(root.clone()),
            security: SecurityConfig::from_env(),
            bind_addr: None,
            requests_local: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            requests_remote: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            models: Arc::new(std::sync::RwLock::new(Arc::new(registry))),
            budget: Arc::new(crate::budget::OperationBudget::from_env()),
            session_ttl_hours: std::env::var("GSWIKI_SESSION_TTL_HOURS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(gswiki_engine::session::DEFAULT_TTL_HOURS),
            session_idle_hours: std::env::var("GSWIKI_SESSION_IDLE_HOURS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(gswiki_engine::session::DEFAULT_IDLE_HOURS),
            login_budget: Arc::new(crate::budget::OperationBudget::new(
                std::env::var("GSWIKI_SESSION_LOGIN_PER_MINUTE")
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(10),
                std::time::Duration::from_secs(60),
            )),
            web_root: None,
            owner_token: None,
        };
        {
            let mut store = service.pool.writer();
            // Mint the local owner credential. Loopback is not an identity, so write and
            // administrative capabilities need a credential; without one, every other
            // account on the machine would be an administrator.
            match gswiki_engine::access::ensure_owner_token(&store, &root) {
                Ok(token) => service.owner_token = Some(token),
                Err(error) => {
                    eprintln!("could not mint the local owner token: {error}");
                    eprintln!(
                        "gswiki: local writes stay disabled until an owner token exists; \
                         run `gswiki token create --label owner --scope admin` and set \
                         GSWIKI_OWNER_TOKEN"
                    );
                }
            }
            match gswiki_engine::workshop::reconcile_commands(&mut store) {
                Ok(reconciled) if reconciled > 0 => {
                    eprintln!("reconciled {reconciled} interrupted command(s)");
                }
                Ok(_) => {}
                Err(error) => eprintln!("could not reconcile interrupted commands: {error}"),
            }
            match gswiki_engine::job::recover(&mut store) {
                Ok(recovered) if recovered > 0 => {
                    eprintln!("marked {recovered} interrupted job(s) failed");
                }
                Ok(_) => {}
                Err(error) => eprintln!("could not recover interrupted jobs: {error}"),
            }
        }
        match service.recover_agent_runs() {
            Ok(recovered) if recovered > 0 => {
                eprintln!("marked {recovered} interrupted agent run(s) as failed");
            }
            Ok(_) => {}
            Err(error) => eprintln!("could not recover interrupted agent runs: {error}"),
        }
        service.warm_index();
        Ok(service)
    }

    /// Data root, used by the settings layer to locate config and secrets.
    pub fn root(&self) -> PathBuf {
        (*self.root).clone()
    }

    /// Security configuration resolved at startup.
    pub(crate) fn security_config(&self) -> SecurityConfig {
        self.security.clone()
    }

    /// Legacy single-token authentication, kept for one release.
    pub(crate) fn legacy_admin_token(&self) -> Option<String> {
        std::env::var("GSWIKI_ADMIN_TOKEN")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    /// The local owner credential. A loopback caller that presents it gets the full
    /// capability set; an anonymous loopback caller does not.
    pub(crate) fn owner_token(&self) -> Option<String> {
        self.owner_token.clone()
    }

    /// A pooled connection for read-only lookups made before a handler runs.
    pub(crate) fn reader_store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.pool.reader()
    }

    /// Record a classified request for the health report.
    pub(crate) fn record_client(&self, client: &crate::security::Client) {
        use std::sync::atomic::Ordering;
        match client {
            crate::security::Client::Local => self.requests_local.fetch_add(1, Ordering::Relaxed),
            crate::security::Client::Remote(_) => {
                self.requests_remote.fetch_add(1, Ordering::Relaxed)
            }
        };
    }

    pub(crate) fn request_counts(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering;
        (
            self.requests_local.load(Ordering::Relaxed),
            self.requests_remote.load(Ordering::Relaxed),
        )
    }

    /// Human-readable security posture for `/api/v1/health`.
    pub(crate) fn security_mode(&self) -> &'static str {
        if self.security.is_proxied() {
            return "proxied";
        }
        match self.bind_addr {
            Some(addr) if addr.ip().is_loopback() => "local-only",
            Some(_) if self.security.insecure_public_read => "insecure-public-read",
            Some(_) => "token-required",
            None => "unknown",
        }
    }

    /// Build the search index before serving.
    ///
    /// `ensure_index` rebuilds when the index version changed, which takes tens of
    /// seconds on 126k objects. Left lazy it lands inside the first search request,
    /// so the first user after every restart waits — and any endpoint that runs
    /// several searches in one request (the evaluation runner) hits the request
    /// timeout before finishing.
    pub fn warm_index(&self) {
        let started = std::time::Instant::now();
        {
            let mut store = self.pool.writer();
            // ensure_index mutates: it rebuilds the projection when versions differ.
            let result = gswiki_engine::SearchService::new(&mut store).ensure_index();
            match result {
                Ok(commit) => {
                    let elapsed = started.elapsed().as_millis();
                    if elapsed > 250 {
                        eprintln!("search index warmed in {elapsed}ms (commit {commit})");
                    }
                }
                Err(error) => eprintln!("search index warmup failed: {error}"),
            }
        }
        self.warm_embedder();
        // Pay every lazy cost inside startup rather than inside the first user request.
        // Raising RANKING_VERSION invalidates the ranking cache for the whole corpus and
        // a measured 8.4s landed on whoever searched first after the restart.
        let started = std::time::Instant::now();
        let embedder = self.models().embedder.clone();
        let mut store = self.pool.writer();
        let mut service = gswiki_engine::SearchService::new(&mut store);
        if let Some(embedder) = embedder.as_ref() {
            service = service.with_embedder(embedder.as_ref());
        }
        match service.search(gswiki_domain::QuerySpec::for_text("warmup", 1)) {
            Ok(_) => {
                let elapsed = started.elapsed().as_millis();
                if elapsed > 250 {
                    eprintln!("ranking path warmed in {elapsed}ms");
                }
            }
            Err(error) => eprintln!("ranking warmup failed: {error}"),
        }
        // first recall pays 6.3s: it adds skill retrieval, due reviews and integrity
        // batches on top of search. All of that is startup work, not user work.
        // It reuses the writer connection already held here; a second acquisition would
        // deadlock the single-writer pool.
        let started = std::time::Instant::now();
        match gswiki_engine::recall(
            &mut store,
            embedder.as_ref().map(|value| value.as_ref()),
            gswiki_domain::QuerySpec::for_text("warmup", 1),
            1,
            false,
            2_000,
        ) {
            Ok(_) => {
                let elapsed = started.elapsed().as_millis();
                if elapsed > 250 {
                    eprintln!("recall path warmed in {elapsed}ms");
                }
            }
            Err(error) => eprintln!("recall warmup failed: {error}"),
        }
    }

    /// Pay the provider's first-call cost before a user request does.
    ///
    /// The semantic channel now runs on every search, so an unwarmed provider put a
    /// measured 3.4 seconds into the first query after each restart. Failure here is
    /// not fatal: search degrades to lexical-only when the provider is unavailable.
    fn warm_embedder(&self) {
        let Some(embedder) = self.models().embedder.clone() else {
            return;
        };
        let started = std::time::Instant::now();
        match embedder.embed(&["warmup".to_owned()]) {
            Ok(vectors) if !vectors.is_empty() => {
                let elapsed = started.elapsed().as_millis();
                if elapsed > 250 {
                    eprintln!("embedding provider warmed in {elapsed}ms");
                }
            }
            Ok(_) => eprintln!("embedding warmup returned no vectors"),
            Err(error) => eprintln!("embedding warmup failed (search stays lexical): {error}"),
        }
    }

    /// Mark runs abandoned by a previous process so they are not mistaken for
    /// in-flight work.
    pub fn recover_agent_runs(&self) -> gswiki_engine::Result<u64> {
        let store = self.pool.writer();
        gswiki_engine::recover_interrupted(&store)
    }

    /// Snapshot of the current provider set. Cheap: cloning one Arc.
    pub(crate) fn session_enabled(&self) -> bool {
        self.security.browser_session_enabled()
    }

    pub(crate) fn resolve_browser_session(
        &self,
        session_id: &str,
    ) -> Option<gswiki_engine::session::ResolvedSession> {
        let store = self.pool.writer();
        let resolved = gswiki_engine::session::resolve(&store, session_id, self.session_idle_hours)
            .ok()
            .flatten()?;
        // Refresh the idle clock at most once per touch window.
        let _ = gswiki_engine::session::touch(&store, session_id);
        Some(resolved)
    }

    pub(crate) fn create_browser_session(
        &self,
        token_plaintext: &str,
    ) -> gswiki_engine::Result<(String, gswiki_engine::session::SessionInfo)> {
        let store = self.pool.writer();
        let token =
            gswiki_engine::access::resolve_token(&store, token_plaintext)?.ok_or_else(|| {
                gswiki_engine::EngineError::InvalidState("invalid or expired token".into())
            })?;
        gswiki_engine::session::ensure_token_can_login(&token)?;
        gswiki_engine::session::create(&store, &token.token_id, self.session_ttl_hours)
    }

    pub(crate) fn delete_browser_session(&self, session_id: &str) {
        let store = self.pool.writer();
        let _ = gswiki_engine::session::delete(&store, session_id);
    }

    pub(crate) fn session_ttl_seconds(&self) -> i64 {
        self.session_ttl_hours * 3600
    }

    pub(crate) fn session_login_allowed(
        &self,
        key: &str,
    ) -> std::result::Result<(), std::time::Duration> {
        self.login_budget.check(key, false)
    }

    pub(crate) fn cookie_secure(&self, headers: &HeaderMap) -> bool {
        headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.eq_ignore_ascii_case("https"))
            .unwrap_or(false)
    }

    pub(crate) fn check_operation_budget(
        &self,
        principal: &Principal,
    ) -> std::result::Result<(), std::time::Duration> {
        match principal {
            Principal::Local { .. } => self.budget.check("local", true),
            Principal::Remote { token_id, .. } => {
                self.budget.check(&format!("token:{token_id}"), false)
            }
        }
    }

    pub(crate) fn remote_operation_limit(&self) -> usize {
        self.budget.remote_limit()
    }

    pub fn models(&self) -> Arc<gswiki_engine::model::ModelRegistry> {
        match self.models.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Re-read configuration and swap providers atomically.
    pub fn reload_models(&self) -> gswiki_engine::Result<()> {
        let config = gswiki_engine::model::load_config(&self.root)?;
        let registry = gswiki_engine::model::ModelRegistry::build(config, &self.root);
        for warning in &registry.warnings {
            eprintln!("model provider warning: {warning}");
        }
        match self.models.write() {
            Ok(mut guard) => *guard = Arc::new(registry),
            Err(poisoned) => *poisoned.into_inner() = Arc::new(registry),
        }
        Ok(())
    }

    /// Run a read closure synchronously, for helper code that is not a handler.
    pub fn with_read_store<T>(
        &self,
        work: impl FnOnce(&Store) -> gswiki_engine::Result<T>,
    ) -> gswiki_engine::Result<T> {
        let store = self.pool.reader();
        work(&store)
    }

    /// Record that stored vectors no longer match the configured provider.
    pub fn mark_vectors_stale(&self) -> gswiki_engine::Result<()> {
        let pool = self.pool.clone();
        let store = pool.writer();
        gswiki_engine::vector::mark_stale(&store)
    }

    /// Run a read-only closure on a blocking thread with a pooled reader.
    ///
    /// `rusqlite` is synchronous. Running it directly on an async worker stalls
    /// the executor for the duration of the query, which is how a single slow
    /// scan used to freeze every other request.
    pub(crate) async fn read<T, F>(&self, work: F) -> ApiResult<T>
    where
        F: FnOnce(&mut Store) -> ApiResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = pool.reader();
            work(&mut store)
        })
        .await
        .map_err(|error| internal(format!("blocking worker failed: {error}")))?
    }

    /// Run a mutating closure on a blocking thread holding the single writer.
    pub(crate) async fn write<T, F>(&self, work: F) -> ApiResult<T>
    where
        F: FnOnce(&mut Store) -> ApiResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = pool.writer();
            work(&mut store)
        })
        .await
        .map_err(|error| internal(format!("blocking worker failed: {error}")))?
    }

    pub fn with_web_root(mut self, web_root: impl AsRef<Path>) -> Self {
        self.web_root = Some(Arc::new(web_root.as_ref().to_path_buf()));
        self
    }

    pub async fn serve(mut self, addr: SocketAddr) -> Result<()> {
        self.bind_addr = Some(addr);
        // A proxied deployment has exactly one network entry: the proxy. Binding a public
        // interface next to it would let LAN clients bypass TLS and the proxy's limits.
        if self.security.is_proxied() && !addr.ip().is_loopback() {
            anyhow::bail!(
                "GSWIKI_TRUSTED_PROXY_SECRET is set, so the service must bind loopback; \
                 got {addr}. Put the reverse proxy in front and bind 127.0.0.1"
            );
        }
        // A direct public bind without any credential is a misconfiguration, not a mode.
        let live_tokens = {
            let store = self.pool.reader();
            gswiki_engine::access::live_token_count(&store).unwrap_or(0)
        };
        let has_legacy_token = self.legacy_admin_token().is_some();
        if !addr.ip().is_loopback()
            && live_tokens == 0
            && !has_legacy_token
            && !self.security.insecure_public_read
        {
            anyhow::bail!(
                "refusing to serve {addr} without any access token; create one with \
                 `gswiki token create --label ... --scope read` or set \
                 GSWIKI_ALLOW_PUBLIC_READ=1 to explicitly accept public reads"
            );
        }
        // Direct LAN use needs the bind address to be an accepted Host name; proxied mode
        // needs the public domain that the proxy preserves.
        if !addr.ip().is_unspecified() && !addr.ip().is_loopback() && self.security.is_proxied() {
            // unreachable: proxied mode is loopback-only, kept for clarity.
        } else if !addr.ip().is_unspecified()
            && !addr.ip().is_loopback()
            && !self
                .security
                .allowed_hosts
                .iter()
                .any(|host| host == &addr.ip().to_string())
        {
            self.security.allowed_hosts.push(addr.ip().to_string());
        }
        if self.security.proxy_secret_missing() {
            eprintln!(
                "warning: a non-loopback host is allowed but GSWIKI_TRUSTED_PROXY_SECRET is unset; \
                 proxy-forwarded requests will be treated as the local owner. Set the secret and \
                 have the proxy send X-GSWIKI-PROXY, X-Forwarded-For and X-Forwarded-Proto: https"
            );
        }
        if self.security.is_proxied()
            && !self
                .security
                .allowed_hosts
                .iter()
                .any(|host| host != "127.0.0.1" && host != "localhost" && host != "::1")
        {
            eprintln!(
                "warning: proxied mode is on but GSWIKI_ALLOWED_HOSTS contains no public host; \
                 requests forwarded with the public Host header will be rejected"
            );
        }
        let mode = self.security_mode();
        // The outbox is the only maintainer of derived state; a long-lived owner drains it
        // on a timer so events written by short-lived CLI processes also get applied.
        let projection_worker = self.spawn_projection_worker();
        let job_worker = self.spawn_job_worker();
        let maintenance_worker = self.spawn_maintenance_worker();
        let app = self.router();
        let listener = tokio::net::TcpListener::bind(addr).await?;
        eprintln!("gswiki HTTP listening on {addr} (security mode: {mode})");
        // ConnectInfo carries the peer address the admin guard checks.
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal())
        .await?;
        projection_worker.abort();
        job_worker.abort();
        maintenance_worker.abort();
        Ok(())
    }

    /// 自我维护循环：定期自检并自动执行幂等维护任务（R72）。
    /// 默认只开启安全任务（索引版本过旧自动 rebuild）；成本任务需环境变量显式开启：
    /// `GSWIKI_AUTOFIX=embed`（向量欠账自动 backfill）、`GSWIKI_AUTOFIX=integrity`
    /// （claim_state 自动重算）。全部幂等，失败仅记日志不影响服务。
    fn spawn_maintenance_worker(&self) -> tokio::task::JoinHandle<()> {
        let pool = self.pool.clone();
        let models = self.models.clone();
        tokio::spawn(async move {
            // 启动后先等一轮，让服务完成预热再开始自检。
            tokio::time::sleep(Duration::from_secs(30)).await;
            loop {
                let autofix = std::env::var("GSWIKI_AUTOFIX").unwrap_or_default();
                let task_pool = pool.clone();
                let task_models = models.clone();
                let autofix_embed = autofix.split(',').any(|v| v.trim() == "embed");
                let autofix_integrity = autofix.split(',').any(|v| v.trim() == "integrity");
                let prune_outbox_enabled = std::env::var("GSWIKI_OUTBOX_PRUNE")
                    .map(|v| !v.trim().eq_ignore_ascii_case("off"))
                    .unwrap_or(true);
                let _ = tokio::task::spawn_blocking(move || {
                    let mut store = task_pool.writer();
                    // 1. 索引版本过旧自动 rebuild（幂等，安全）。
                    let needs_rebuild = {
                        let service = gswiki_engine::SearchService::new(&mut store);
                        service.check_index_current().ok().flatten().is_none()
                    };
                    if needs_rebuild {
                        let mut service = gswiki_engine::SearchService::new(&mut store);
                        match service.rebuild_index() {
                            Ok(_) => eprintln!("maintenance: index rebuilt"),
                            Err(error) => eprintln!("maintenance: index rebuild failed: {error}"),
                        }
                    }
                    // 2. 向量欠账自动 backfill（成本任务，GSWIKI_AUTOFIX=embed 才开启）。
                    if autofix_embed {
                        let embedder = task_models
                            .read()
                            .unwrap_or_else(|p| p.into_inner())
                            .embedder
                            .clone();
                        if let Some(embedder) = embedder {
                            let index = gswiki_engine::vector::VectorIndex::new(&store);
                            match index.backfill(embedder.as_ref(), 100) {
                                Ok(progress) if progress.embedded > 0 => {
                                    eprintln!("maintenance: embedded {} units", progress.embedded)
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    eprintln!("maintenance: backfill failed: {error}")
                                }
                            }
                        }
                    }
                    // 3. claim_state 自动重算（GSWIKI_AUTOFIX=integrity 才开启）。
                    if autofix_integrity {
                        match gswiki_engine::integrity::rebuild(&store) {
                            Ok(report) => eprintln!(
                                "maintenance: integrity rebuilt (claims={})",
                                report.claims
                            ),
                            Err(error) => {
                                eprintln!("maintenance: integrity rebuild failed: {error}")
                            }
                        }
                    }
                    // 4. outbox 已处理历史行分批有界清理（默认开启，仅删 processed_at 非空且非死信行；
                    // GSWIKI_OUTBOX_PRUNE=off 可显式关闭）。绝不触碰未处理队列、死信或磁盘工件。
                    if prune_outbox_enabled {
                        match gswiki_engine::maintenance::prune_processed_outbox(
                            &mut store, 5_000, 1, 20_000,
                        ) {
                            Ok(deleted) if deleted > 0 => {
                                eprintln!("maintenance: pruned {deleted} processed outbox rows");
                            }
                            Ok(_) => {}
                            Err(error) => {
                                eprintln!("maintenance: outbox prune failed: {error}");
                            }
                        }
                    }
                })
                .await;
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        })
    }

    /// Poll for durable jobs. One worker keeps heavy jobs serialized: they compete for the
    /// same SQLite writer anyway, and running two rebuilds in parallel only makes latency
    /// depend on the corpus.
    fn spawn_job_worker(&self) -> tokio::task::JoinHandle<()> {
        let pool = self.pool.clone();
        let root = self.root.clone();
        let models = self.models.clone();
        tokio::spawn(async move {
            loop {
                let claim_pool = pool.clone();
                let claimed = tokio::task::spawn_blocking(move || {
                    let mut store = claim_pool.writer();
                    gswiki_engine::job::claim_next(&mut store, "serve")
                })
                .await;
                let claimed = match claimed {
                    Ok(Ok(job)) => job,
                    Ok(Err(error)) => {
                        eprintln!("job worker could not claim: {error}");
                        None
                    }
                    Err(error) => {
                        eprintln!("job worker claim task failed: {error}");
                        None
                    }
                };
                let Some(job) = claimed else {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                };
                let job_id = job.job_id.clone();
                eprintln!("job {} claimed ({})", job_id, job.kind);
                let run_pool = pool.clone();
                let run_root = root.clone();
                let run_models = models.clone();
                let result = tokio::task::spawn_blocking(move || {
                    execute_job(&run_pool, &run_root, &run_models, &job)
                })
                .await;
                let finish_pool = pool.clone();
                let finish = tokio::task::spawn_blocking(move || {
                    let mut store = finish_pool.writer();
                    match result {
                        Ok(Ok(value)) => gswiki_engine::job::complete(&mut store, &job_id, value),
                        Ok(Err(error)) => {
                            gswiki_engine::job::fail(&mut store, &job_id, &error.to_string())
                        }
                        Err(error) => gswiki_engine::job::fail(
                            &mut store,
                            &job_id,
                            &format!("job task failed: {error}"),
                        ),
                    }
                })
                .await;
                if let Err(error) = finish {
                    eprintln!("job worker could not record result: {error}");
                }
            }
        })
    }

    /// Drain the outbox every few seconds while serving.
    fn spawn_projection_worker(&self) -> tokio::task::JoinHandle<()> {
        let pool = self.pool.clone();
        tokio::spawn(async move {
            loop {
                let pool = pool.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let store = pool.writer();
                    let worker = gswiki_engine::OutboxWorker::new(&store);
                    match worker.process_pending() {
                        Ok(stats) if stats.failed > 0 || stats.dead > 0 => {
                            eprintln!(
                                "projection worker: processed={} failed={} dead={} watermark={}",
                                stats.processed, stats.failed, stats.dead, stats.watermark
                            );
                        }
                        Ok(_) => {}
                        Err(error) => eprintln!("projection worker failed: {error}"),
                    }
                })
                .await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        })
    }

    fn router(self) -> Router {
        let mut app = Router::new()
            .route("/api/v1/health", get(health))
            .route("/api/v1/openapi.json", get(openapi_spec))
            .route("/api/v1/capabilities", get(capabilities))
            .route(
                "/api/v1/session",
                post(session_login).get(session_info).delete(session_logout),
            )
            .route("/api/v1/stats", get(stats))
            .route("/api/v1/search", post(search))
            .route(
                "/api/v1/search/{operation_id}/exposed",
                post(search_slice_exposed_post),
            )
            .route("/api/v1/audit/{operation_id}", get(audit_status))
            .route("/api/v1/canonical/{knowledge_id}", get(canonical_get))
            .route("/api/v1/legacy/status", get(legacy_status))
            .route("/api/v1/documents", get(document_list))
            .route("/api/v1/documents/import", post(documents_import_post))
            .route("/api/v1/documents/search", get(document_search))
            .route("/api/v1/documents/{document_id}", get(document_get))
            .route("/api/v1/quality", get(quality_report))
            .route(
                "/api/v1/knowledge/{knowledge_id}/document",
                get(knowledge_document),
            )
            .route("/api/v1/evidence/{knowledge_id}", get(evidence_get))
            .route("/api/v1/scene/{operation_id}", get(scene_get))
            .route("/api/v1/memory/inject", post(memory_inject_post))
            .route("/api/v1/msp", post(msp_event))
            .route("/api/v1/msp/protocol", get(msp_protocol))
            .route("/api/v1/guard/check", post(guard_api::guard_check_post))
            .route(
                "/api/v1/recall/pooled",
                post(recall_pooled_api::recall_pooled_post),
            )
            .route("/api/v1/memory/context", post(memory_context_post))
            .route("/api/v1/agent/context", post(agent_context_post))
            .route("/api/v1/agent/learn", post(agent_learn_post))
            .route("/api/v1/agent/autonomy", get(agent_autonomy_stats))
            .route("/api/v1/devices", get(list_devices).post(register_device))
            .route("/api/v1/devices/migrate", post(migrate_session))
            .route("/api/v1/agent/progress", get(agent_learning_progress))
            .route("/api/v1/memory/graph", get(memory_graph_stats))
            .route("/api/v1/health/metrics", get(health_metrics))
            .route("/api/v1/feedback", post(submit_feedback))
            .route("/api/v1/memory/{id}/relations", get(memory_relations))
            .route(
                "/api/v1/memory/staging",
                get(memory_staging_status).post(memory_staging_stage),
            )
            .route("/api/v1/memory/staging/flush", post(memory_staging_flush))
            .route("/api/v1/memory/due", get(memory_due))
            .route("/api/v1/memory/capture", post(capture_post))
            .route("/api/v1/memory/captures", get(captures_get))
            .route("/api/v1/memory/consolidate", post(consolidate_post))
            .route("/api/v1/memory/decay", post(memory_decay_post))
            .route("/api/v1/memory/{knowledge_id}/review", post(memory_review))
            .route(
                "/api/v1/memory/{knowledge_id}/recall",
                post(memory_recall_post),
            )
            .route("/api/v1/metrics", get(metrics_get))
            .route("/api/v1/timeline", get(timeline_get))
            .route("/api/v1/relations/report", get(relation_report))
            .route("/api/v1/relations/predicates", get(predicate_catalogue))
            .route(
                "/api/v1/relations/{relation_id}/dimensions",
                get(relation_dimensions),
            )
            .route("/api/v1/relations/chain", get(relation_chain))
            .route("/api/v1/relations/derive", post(relation_derive))
            .route("/api/v1/domains", get(domain_list))
            .route("/api/v1/domains/derive", post(domain_derive))
            .route("/api/v1/integrity/report", get(integrity_report))
            .route("/api/v1/integrity/conflicts", get(integrity_conflicts))
            .route("/api/v1/integrity/{knowledge_id}", get(integrity_get))
            .route("/api/v1/skills", get(skill_list))
            .route("/api/v1/skills/report", get(skill_report))
            .route("/api/v1/skills/search", get(skill_search))
            .route("/api/v1/agent/tasks", get(agent_tasks))
            .route("/api/v1/agent/runs", get(agent_runs))
            .route("/api/v1/agent/runs/{run_id}", get(agent_run_detail))
            .route("/api/v1/jobs", post(job_create).get(jobs_list))
            .route("/api/v1/jobs/{job_id}", get(job_detail))
            .route("/api/v1/jobs/{job_id}/cancel", post(job_cancel))
            .route("/api/v1/jobs/{job_id}/events", get(job_events))
            .route("/api/v1/eval/queries", get(eval_queries))
            .route("/api/v1/eval/runs", get(eval_runs))
            .route("/api/v1/assets", get(asset_list))
            .route("/api/v1/assets/ingest", post(asset_ingest))
            .route("/api/v1/assets/{asset_id}", get(asset_get))
            .route("/api/v1/assets/{asset_id}/meta", get(asset_meta))
            .route("/api/v1/assets/{asset_id}/thumb", get(asset_thumb))
            .route("/api/v1/assets/{asset_id}/text", get(asset_text))
            .route(
                "/api/v1/settings/models",
                get(crate::settings::get_settings).put(crate::settings::put_settings),
            )
            .route(
                "/api/v1/settings/models/probe",
                post(crate::settings::probe),
            )
            .route(
                "/api/v1/settings/models/apply",
                post(crate::settings::apply_settings),
            )
            .route(
                "/api/v1/models/vectors/rebuild",
                post(crate::settings::rebuild_vectors),
            )
            .route(
                "/api/v1/models/vectors/clear",
                post(crate::settings::clear_vectors),
            )
            .route(
                "/api/v1/models/vectors/adopt",
                post(crate::settings::adopt_vectors),
            )
            .route("/api/v1/dimensions/{knowledge_id}", get(dimensions_get))
            .route("/api/v1/dimensions", post(dimensions_post))
            .route("/api/v1/organize/diagnostics", get(organize_diagnostics))
            .route("/api/v1/workshop/mine", post(workshop_mine))
            .route(
                "/api/v1/workshop/proposals",
                get(workshop_list).post(workshop_propose),
            )
            .route(
                "/api/v1/workshop/proposals/{proposal_id}/apply",
                post(workshop_apply),
            )
            .route(
                "/api/v1/workshop/proposals/{proposal_id}/reject",
                post(workshop_reject),
            )
            .route("/api/v1/workshop/evaluations", get(workshop_evaluations))
            .route(
                "/api/v1/workshop/summaries/{knowledge_id}/draft",
                get(summary_draft),
            )
            .route("/api/v1/recall", post(recall_post))
            .route("/api/v1/mcp", post(mcp_jsonrpc))
            .route(
                "/api/v1/workbench/inquiries",
                get(workbench_api::workbench_inquiries_get)
                    .post(workbench_api::workbench_inquiries_post),
            )
            .route(
                "/api/v1/workbench/shelves",
                get(workbench_api::workbench_shelves_get),
            )
            .route(
                "/api/v1/workbench/immune",
                get(workbench_api::workbench_immune_get),
            )
            .route(
                "/api/v1/workbench/skills",
                get(workbench_api::workbench_skills_get),
            )
            .route(
                "/api/v1/workbench/skill-runs",
                get(workbench_api::workbench_skill_runs_get),
            )
            .route(
                "/api/v1/workbench/timeline",
                get(workbench_api::workbench_timeline_get),
            )
            .route(
                "/api/v1/workbench/blast-radius",
                get(workbench_api::workbench_blast_radius_get),
            )
            .with_state(self.clone())
            // Short budget first so the long router's own budget is not overridden.
            .layer(TimeoutLayer::with_status_code(
                StatusCode::REQUEST_TIMEOUT,
                Duration::from_secs(REQUEST_TIMEOUT_SECONDS),
            ));
        // Operations that are honestly long get their own budget. Applying a
        // per-route layer inside a 30-second global layer does not extend it: the
        // outer one still fires, which is why the eval endpoint kept returning 408.
        let long_app = Router::new()
            .route("/api/v1/integrity/rebuild", post(integrity_rebuild))
            .route("/api/v1/fs/list", get(fs_list))
            .route("/api/v1/fs/read", get(fs_read))
            .route("/api/v1/fs/write", post(fs_write))
            .route("/api/v1/fs/proposals", get(fs_proposals))
            .route("/api/v1/fs/proposals/{proposal_id}", get(fs_proposal))
            .route(
                "/api/v1/fs/proposals/{proposal_id}/approve",
                post(fs_approve),
            )
            .route("/api/v1/fs/proposals/{proposal_id}/reject", post(fs_reject))
            .route("/api/v1/skills/import", post(skill_import))
            .route("/api/v1/agent/run", post(agent_run))
            .route("/api/v1/agent/organize", post(agent_organize))
            .route("/api/v1/eval/seed", post(eval_seed))
            .route("/api/v1/eval/run", post(eval_run))
            .route(
                "/api/v1/skills/register",
                post(workbench_api::workbench_skills_register_post),
            )
            .route(
                "/api/v1/skills/replay",
                post(workbench_api::workbench_skills_replay_post),
            )
            .route(
                "/api/v1/skills/shadow",
                post(workbench_api::workbench_skills_shadow_post),
            )
            .route(
                "/api/v1/skills/promote",
                post(workbench_api::workbench_skills_promote_post),
            )
            .route(
                "/api/v1/skills/invoke",
                post(workbench_api::workbench_skills_invoke_post),
            )
            .route(
                "/api/v1/learning/run",
                post(workbench_api::workbench_learning_run_post),
            )
            .with_state(self.clone())
            .layer(TimeoutLayer::with_status_code(
                StatusCode::REQUEST_TIMEOUT,
                Duration::from_secs(REQUEST_LONG_TIMEOUT_SECONDS),
            ));
        if let Some(web_root) = self.web_root.clone() {
            let index = web_root.join("index.html");
            app = app
                .fallback_service(ServeDir::new(web_root.as_ref()).fallback(ServeFile::new(index)));
        }
        app.merge(long_app)
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .layer(ConcurrencyLimitLayer::new(MAX_CONCURRENT_REQUESTS))
            .layer(middleware::from_fn_with_state(
                self.clone(),
                crate::security::authorize,
            ))
            .layer(middleware::from_fn(security_headers))
            // 最外层计时：覆盖鉴权失败与超时短路，口径即调用方体感。
            .layer(middleware::from_fn(metrics::latency_metrics))
    }
}

async fn shutdown_signal() {
    let interrupt = tokio::signal::ctrl_c();

    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    result = interrupt => {
                        if let Err(error) = result {
                            eprintln!("failed to install shutdown handler: {error}");
                        }
                    }
                    _ = terminate.recv() => {}
                }
            }
            Err(error) => {
                eprintln!("failed to install SIGTERM handler: {error}");
                let _ = interrupt.await;
            }
        }
    }

    #[cfg(not(unix))]
    if let Err(error) = interrupt.await {
        eprintln!("failed to install shutdown handler: {error}");
    }

    eprintln!("gswiki shutting down: draining in-flight requests");
}

async fn security_headers(request: Request<Body>, next: Next) -> Response {
    let request_path = request.uri().path().to_owned();
    let mut response = next.run(request).await;
    let is_success = response.status().is_success();
    let is_html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("text/html"));
    let headers = response.headers_mut();
    if is_success && is_html {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    } else if is_success && request_path.starts_with("/assets/") {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    }
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; font-src 'self' data:; frame-ancestors 'self'; base-uri 'none'",
        ),
    );
    response
}

fn error(status: StatusCode, message: impl ToString) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": message.to_string()})))
}

fn internal(error: impl ToString) -> (StatusCode, Json<Value>) {
    self::error(StatusCode::INTERNAL_SERVER_ERROR, error)
}

fn search_error(error: EngineError) -> (StatusCode, Json<Value>) {
    let status = match error {
        EngineError::InvalidData(_) | EngineError::InvalidState(_) => StatusCode::BAD_REQUEST,
        EngineError::NotFound(_) => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    self::error(status, error)
}

#[cfg(test)]
mod c4_stage3_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use gswiki_domain::CanonicalPayload;
    use gswiki_engine::CommandControl;

    #[test]
    fn import_paths_are_resolved_inside_a_root_not_named() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("imports");
        std::fs::create_dir_all(&root).unwrap();
        let inside = root.join("paper.pdf");
        std::fs::write(&inside, b"pdf").unwrap();
        let roots = vec![root.clone()];
        assert!(path_within_roots(&inside, &roots));
        // `..` escapes lexically but not after canonicalisation.
        let escaped = root.join("../outside.pdf");
        std::fs::write(directory.path().join("outside.pdf"), b"x").unwrap();
        assert!(!path_within_roots(&escaped, &roots));
        // A non-existent file is rejected without becoming an existence oracle.
        assert!(!path_within_roots(&root.join("missing.pdf"), &roots));
        // A root that does not exist cannot authorise anything.
        assert!(!path_within_roots(
            &inside,
            &[directory.path().join("nope")]
        ));
    }

    #[test]
    fn import_roots_default_to_the_data_root() {
        let directory = tempfile::tempdir().unwrap();
        let roots = import_roots(directory.path());
        assert_eq!(roots, vec![directory.path().join("imports")]);
    }

    fn publish(store: &mut Store, id: KnowledgeId, name: &str, operation: &str) {
        CanonicalEngine::new(store)
            .publish(
                id,
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: format!("{name} summary"),
                },
                None,
                CommandControl::new("http-test", "publish fixture", operation),
            )
            .unwrap();
    }

    use gswiki_engine::CanonicalEngine;

    #[tokio::test]
    async fn http_search_audit_and_scoped_scene() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let visible = KnowledgeId::new();
        let hidden = KnowledgeId::new();
        {
            let pool = service.pool.clone();
            let visible_fixture = visible.clone();
            tokio::task::spawn_blocking(move || {
                let mut store = pool.writer();
                publish(
                    &mut store,
                    visible_fixture,
                    "HTTP Test Concept",
                    "http-publish-1",
                );
                publish(&mut store, hidden, "Unrelated Concept", "http-publish-2");
            })
            .await
            .unwrap();
        }
        let app = service.clone().router();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Tests must go through the same peer information path as production; without
            // it the authorization layer cannot tell local from remote and fails closed.
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::new();
        let search_resp = client
            .post(format!("http://{addr}/api/v1/search"))
            .json(&json!({"query": "HTTP Test", "limit": 5}))
            .send()
            .await
            .unwrap();
        let status = search_resp.status();
        let body = search_resp.text().await.unwrap();
        assert_eq!(status, 200, "search failed: {body}");
        let outcome: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            outcome["slice"]["items"][0]["knowledge_id"],
            visible.to_string()
        );
        assert!(!outcome.to_string().contains("splat_id"));

        let operation_id = outcome["operation_id"].as_str().unwrap();
        let audit_resp = client
            .get(format!("http://{addr}/api/v1/audit/{operation_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(audit_resp.status(), 200);
        let manifest: Value = audit_resp.json().await.unwrap();
        assert_eq!(manifest["operation_id"], operation_id);

        let scene_resp = client
            .get(format!("http://{addr}/api/v1/scene/{operation_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(scene_resp.status(), 200);
        let scene: Value = scene_resp.json().await.unwrap();
        assert_eq!(scene["splat_count"], 1);
        assert_eq!(scene["splats"][0]["knowledge_id"], visible.to_string());

        let get_resp = client
            .get(format!("http://{addr}/api/v1/canonical/{visible}"))
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status(), 200);
        server.abort();
    }

    #[tokio::test]
    async fn serves_web_shell_with_security_headers() {
        let directory = tempfile::tempdir().unwrap();
        let web = tempfile::tempdir().unwrap();
        std::fs::write(
            web.path().join("index.html"),
            "<!doctype html><title>GS Wiki</title>",
        )
        .unwrap();
        let service = HttpService::new(directory.path())
            .unwrap()
            .with_web_root(web.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                service
                    .router()
                    .into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let response = reqwest::get(format!("http://{addr}/")).await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert!(response.text().await.unwrap().contains("GS Wiki"));
        server.abort();
    }

    #[tokio::test]
    async fn static_html_uses_no_cache_and_hashed_assets_are_immutable() {
        let directory = tempfile::tempdir().unwrap();
        let web = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(web.path().join("assets")).unwrap();
        std::fs::write(
            web.path().join("index.html"),
            "<!doctype html><title>GS Wiki</title>",
        )
        .unwrap();
        std::fs::write(web.path().join("assets/app-abc123.js"), "console.log(1);").unwrap();
        let service = HttpService::new(directory.path())
            .unwrap()
            .with_web_root(web.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                service
                    .router()
                    .into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let html = reqwest::get(format!("http://{addr}/")).await.unwrap();
        assert_eq!(html.status(), 200);
        assert_eq!(html.headers()["cache-control"], "no-cache");

        let asset = reqwest::get(format!("http://{addr}/assets/app-abc123.js"))
            .await
            .unwrap();
        assert_eq!(asset.status(), 200);
        assert_eq!(
            asset.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );

        let fallback = reqwest::get(format!("http://{addr}/assets/missing.js"))
            .await
            .unwrap();
        let cc = fallback
            .headers()
            .get("cache-control")
            .map(|v| v.to_str().unwrap_or(""))
            .unwrap_or("");
        assert!(
            !cc.contains("immutable") && cc.contains("no-cache"),
            "fallback HTML under /assets must never be cached immutable: {cc}"
        );
        server.abort();
    }
}
