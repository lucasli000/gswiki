//! Model provider configuration and the abstraction that lets GS Wiki use any
//! embedding, rerank or chat endpoint.
//!
//! Before this module the embedding endpoint was four constants in `vector.rs`:
//! changing the model meant editing source. The three roles have different call
//! shapes and very different failure modes, so each gets its own trait and its
//! own configuration block.
//!
//! Four rules are load-bearing:
//!
//! 1. Models are optional and every one of them degrades. A dead embedding
//!    endpoint must never take search down — it falls back to lexical only.
//! 2. Remote endpoints are denied unless the operator explicitly allows them.
//!    Sending a local knowledge base to a third party is a data-egress decision,
//!    not a configuration default.
//! 3. Provider health is typed state, not a warning string. The settings page has
//!    to tell the operator *why* a role is unavailable, and search has to know
//!    whether it may use the semantic channel at all.
//! 4. A failing provider is circuit-broken. A dead endpoint that is retried on
//!    every query turns a degraded feature into a global latency tax.

use crate::{EngineError, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Current config layout version. Bumped when the file shape changes so a future
/// release can migrate instead of silently dropping unknown keys.
pub const CONFIG_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Embedding,
    Rerank,
    Llm,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Embedding => "embedding",
            Self::Rerank => "rerank",
            Self::Llm => "llm",
        }
    }
}

/// Which endpoint shape a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingProvider {
    /// OpenAI-compatible `/v1/embeddings`. Also spoken by llama.cpp, vLLM,
    /// Ollama and LM Studio, which covers nearly every local deployment.
    OpenAi,
    None,
}

impl EmbeddingProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::None => "none",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai" => Self::OpenAi,
            _ => Self::None,
        }
    }
}

/// Rerank endpoints disagree on both request and response shape, so the provider
/// value selects an adapter rather than just a base URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RerankProvider {
    /// Cohere / vLLM-v1: `POST /v1/rerank` `{query, documents}`.
    Cohere,
    /// Jina / vLLM-v2: same request shape, separate name for diagnostics.
    Jina,
    /// HuggingFace text-embeddings-inference: `POST /rerank` `{query, texts}`,
    /// answering with a bare array.
    Tei,
    None,
}

impl RerankProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cohere => "cohere",
            Self::Jina => "jina",
            Self::Tei => "tei",
            Self::None => "none",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "cohere" => Self::Cohere,
            "jina" => Self::Jina,
            "tei" => Self::Tei,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatProvider {
    /// OpenAI-compatible `/v1/chat/completions`.
    OpenAi,
    None,
}

impl ChatProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::None => "none",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai" => Self::OpenAi,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingConfig {
    #[serde(default = "none_string")]
    pub provider: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_dim")]
    pub dim: usize,
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    /// Per-text character cap. Embedding servers crash on oversized input
    /// (verified: a 2000-char batch killed llama-server), so this is a safety
    /// limit, not a quality knob.
    #[serde(default = "default_max_input_chars")]
    pub max_input_chars: usize,
    /// Total characters per request. Split further when a provider chokes.
    #[serde(default = "default_max_batch_chars")]
    pub max_batch_chars: usize,
    #[serde(default = "default_embedding_timeout")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub allow_remote: bool,
}

fn none_string() -> String {
    "none".into()
}
fn default_dim() -> usize {
    1024
}
fn default_batch_size() -> usize {
    8
}
fn default_max_input_chars() -> usize {
    1024
}
fn default_max_batch_chars() -> usize {
    24_000
}
fn default_embedding_timeout() -> u64 {
    60_000
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            provider: none_string(),
            base_url: String::new(),
            model: String::new(),
            dim: default_dim(),
            batch_size: default_batch_size(),
            max_input_chars: default_max_input_chars(),
            max_batch_chars: default_max_batch_chars(),
            timeout_ms: default_embedding_timeout(),
            allow_remote: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RerankConfig {
    #[serde(default = "none_string")]
    pub provider: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_top_n")]
    pub top_n: usize,
    #[serde(default = "default_rerank_timeout")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub allow_remote: bool,
}

fn default_top_n() -> usize {
    30
}
fn default_rerank_timeout() -> u64 {
    3_000
}

impl Default for RerankConfig {
    fn default() -> Self {
        Self {
            provider: none_string(),
            base_url: String::new(),
            model: String::new(),
            top_n: default_top_n(),
            timeout_ms: default_rerank_timeout(),
            allow_remote: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatConfig {
    #[serde(default = "none_string")]
    pub provider: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_max_tokens")]
    pub max_output_tokens: u32,
    #[serde(default = "default_chat_timeout")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub allow_remote: bool,
}

fn default_max_tokens() -> u32 {
    2048
}
fn default_chat_timeout() -> u64 {
    60_000
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            provider: none_string(),
            base_url: String::new(),
            model: String::new(),
            max_output_tokens: default_max_tokens(),
            timeout_ms: default_chat_timeout(),
            allow_remote: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    #[serde(default = "default_config_version")]
    pub version: u32,
    #[serde(default)]
    pub embedding: EmbeddingConfig,
    #[serde(default)]
    pub rerank: RerankConfig,
    #[serde(default)]
    pub llm: ChatConfig,
}

fn default_config_version() -> u32 {
    CONFIG_VERSION
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            embedding: EmbeddingConfig::default(),
            rerank: RerankConfig::default(),
            llm: ChatConfig::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Provider status
// ---------------------------------------------------------------------------

/// Which stage of a provider handshake failed. The settings page shows this
/// verbatim so the operator knows whether the host, the model name or the
/// response shape is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStage {
    /// No provider configured for this role.
    NotConfigured,
    /// The endpoint rejected the connection.
    Unreachable,
    /// Authorization was refused.
    Unauthorized,
    /// The endpoint answered but the payload was not usable.
    BadResponse,
    /// The endpoint answered, but the model is not what config says.
    ModelMismatch,
    /// The embedding dimension differs from `embedding.dim`.
    DimensionMismatch,
    /// The provider has failed repeatedly and is temporarily bypassed.
    CircuitOpen,
}

impl ProbeStage {
    pub fn hint(self) -> &'static str {
        match self {
            Self::NotConfigured => "未配置该角色，相关功能关闭",
            Self::Unreachable => "端点不可达，检查地址与服务是否启动",
            Self::Unauthorized => "鉴权失败，检查 API Key",
            Self::BadResponse => "响应格式不符合预期，检查 provider 类型",
            Self::ModelMismatch => "服务返回的模型与配置不一致",
            Self::DimensionMismatch => "向量维度与配置不一致，需要重建索引",
            Self::CircuitOpen => "连续失败，已临时熔断，稍后自动重试",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProviderState {
    /// The role is turned off by configuration.
    Disabled,
    /// Configured and the last handshake succeeded.
    Ready {
        model: String,
        dim: Option<usize>,
        latency_ms: u64,
    },
    /// Configured but the last handshake failed.
    Failed {
        stage: ProbeStage,
        message: String,
        at: DateTime<Utc>,
    },
    /// Configured, never probed in this process.
    Unverified { model: String },
}

impl ProviderState {
    pub fn usable(&self) -> bool {
        matches!(self, Self::Ready { .. } | Self::Unverified { .. })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleStatus {
    pub role: String,
    pub provider: String,
    pub state: ProviderState,
    /// Consecutive failures since the last success; drives the circuit breaker.
    pub consecutive_failures: u32,
}

// ---------------------------------------------------------------------------
// Circuit breaker
// ---------------------------------------------------------------------------

/// Stop calling a provider that keeps failing.
///
/// Retrying a dead embedding endpoint on every query converts "semantic search
/// is down" into "every query waits for a timeout". After `threshold`
/// consecutive failures the provider is bypassed for `cooldown`.
pub struct CircuitBreaker {
    failures: std::sync::atomic::AtomicU32,
    opened_at: std::sync::Mutex<Option<std::time::Instant>>,
    threshold: u32,
    cooldown: std::time::Duration,
}

impl CircuitBreaker {
    pub fn new(threshold: u32, cooldown: std::time::Duration) -> Self {
        Self {
            failures: std::sync::atomic::AtomicU32::new(0),
            opened_at: std::sync::Mutex::new(None),
            threshold,
            cooldown,
        }
    }

    /// True when calls should be skipped right now.
    pub fn is_open(&self) -> bool {
        let guard = match self.opened_at.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match *guard {
            Some(opened) if opened.elapsed() >= self.cooldown => {
                // Cooldown elapsed: allow one trial call through.
                false
            }
            Some(_) => true,
            None => false,
        }
    }

    pub fn record_success(&self) {
        self.failures.store(0, Ordering::Relaxed);
        if let Ok(mut guard) = self.opened_at.lock() {
            *guard = None;
        }
    }

    pub fn record_failure(&self) {
        let previous = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        if previous >= self.threshold {
            if let Ok(mut guard) = self.opened_at.lock() {
                if guard.is_none() {
                    *guard = Some(std::time::Instant::now());
                }
            }
        }
    }

    pub fn failures(&self) -> u32 {
        self.failures.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Configuration IO
// ---------------------------------------------------------------------------

pub fn config_path(root: &Path) -> PathBuf {
    root.join("config.toml")
}

/// Load configuration, falling back to defaults when the file is absent.
///
/// Environment variables override file values so a container deployment never
/// needs a writable config file.
pub fn load_config(root: &Path) -> Result<ModelConfig> {
    let path = config_path(root);
    let mut config = if path.exists() {
        let text = std::fs::read_to_string(&path)?;
        toml::from_str::<ModelConfig>(&text)
            .map_err(|error| EngineError::InvalidData(format!("config.toml: {error}")))?
    } else {
        ModelConfig::default()
    };
    apply_env_overrides(&mut config);
    Ok(config)
}

fn apply_env_overrides(config: &mut ModelConfig) {
    let set = |target: &mut String, name: &str| {
        if let Ok(value) = std::env::var(name) {
            if !value.trim().is_empty() {
                *target = value;
            }
        }
    };
    let set_remote = |target: &mut bool, name: &str| {
        if let Ok(value) = std::env::var(name) {
            *target = value == "1" || value.eq_ignore_ascii_case("true");
        }
    };
    set(&mut config.embedding.provider, "GSWIKI_EMBEDDING_PROVIDER");
    set(&mut config.embedding.base_url, "GSWIKI_EMBEDDING_BASE_URL");
    set(&mut config.embedding.model, "GSWIKI_EMBEDDING_MODEL");
    if let Ok(value) = std::env::var("GSWIKI_EMBEDDING_DIM") {
        if let Ok(dim) = value.parse() {
            config.embedding.dim = dim;
        }
    }
    set_remote(
        &mut config.embedding.allow_remote,
        "GSWIKI_EMBEDDING_ALLOW_REMOTE",
    );
    set(&mut config.rerank.provider, "GSWIKI_RERANK_PROVIDER");
    set(&mut config.rerank.base_url, "GSWIKI_RERANK_BASE_URL");
    set(&mut config.rerank.model, "GSWIKI_RERANK_MODEL");
    set_remote(
        &mut config.rerank.allow_remote,
        "GSWIKI_RERANK_ALLOW_REMOTE",
    );
    set(&mut config.llm.provider, "GSWIKI_LLM_PROVIDER");
    set(&mut config.llm.base_url, "GSWIKI_LLM_BASE_URL");
    set(&mut config.llm.model, "GSWIKI_LLM_MODEL");
    set_remote(&mut config.llm.allow_remote, "GSWIKI_LLM_ALLOW_REMOTE");
}

/// Persist configuration, validating it first.
pub fn save_config(root: &Path, config: &ModelConfig) -> Result<()> {
    validate_config(config)?;
    let path = config_path(root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = toml::to_string_pretty(config)
        .map_err(|error| EngineError::InvalidData(format!("serialise config: {error}")))?;
    // Write to a temporary file then rename so a crash never leaves a truncated
    // config that fails to parse on next start.
    let temporary = path.with_extension("toml.partial");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, &path)?;
    Ok(())
}

/// Reject configurations that cannot work, before they reach the running service.
pub fn validate_config(config: &ModelConfig) -> Result<()> {
    if EmbeddingProvider::parse(&config.embedding.provider) != EmbeddingProvider::None {
        validate_endpoint(
            "embedding",
            &config.embedding.base_url,
            config.embedding.allow_remote,
        )?;
        if config.embedding.model.trim().is_empty() {
            return Err(EngineError::InvalidData(
                "embedding.model must not be empty".into(),
            ));
        }
        if config.embedding.dim == 0 || config.embedding.dim > 8192 {
            return Err(EngineError::InvalidData(
                "embedding.dim must be within 1..=8192".into(),
            ));
        }
        if config.embedding.batch_size == 0 || config.embedding.batch_size > 256 {
            return Err(EngineError::InvalidData(
                "embedding.batch_size must be within 1..=256".into(),
            ));
        }
        if config.embedding.max_input_chars < 64 || config.embedding.max_input_chars > 32_000 {
            return Err(EngineError::InvalidData(
                "embedding.max_input_chars must be within 64..=32000".into(),
            ));
        }
        if config.embedding.max_batch_chars < config.embedding.max_input_chars {
            return Err(EngineError::InvalidData(
                "embedding.max_batch_chars must be at least max_input_chars".into(),
            ));
        }
    }
    if RerankProvider::parse(&config.rerank.provider) != RerankProvider::None {
        validate_endpoint(
            "rerank",
            &config.rerank.base_url,
            config.rerank.allow_remote,
        )?;
        if config.rerank.model.trim().is_empty() {
            return Err(EngineError::InvalidData(
                "rerank.model must not be empty".into(),
            ));
        }
    }
    if ChatProvider::parse(&config.llm.provider) != ChatProvider::None {
        validate_endpoint("llm", &config.llm.base_url, config.llm.allow_remote)?;
        if config.llm.model.trim().is_empty() {
            return Err(EngineError::InvalidData(
                "llm.model must not be empty".into(),
            ));
        }
    }
    Ok(())
}

/// A configured endpoint must be a well-formed HTTP(S) URL and, unless the
/// operator opted in, resolve to loopback.
fn validate_endpoint(label: &str, base_url: &str, allow_remote: bool) -> Result<()> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err(EngineError::InvalidData(format!(
            "{label}.base_url must not be empty"
        )));
    }
    let parsed = url::Url::parse(trimmed).map_err(|error| {
        EngineError::InvalidData(format!("{label}.base_url is not a valid URL: {error}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(EngineError::InvalidData(format!(
            "{label}.base_url must use http or https"
        )));
    }
    let host = parsed.host_str().unwrap_or("");
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "::1") || host.starts_with("127.");
    if !loopback && !allow_remote {
        return Err(EngineError::InvalidData(format!(
            "{label}.base_url points at {host}; set {label}.allow_remote = true to permit sending local knowledge there"
        )));
    }
    Ok(())
}

/// Read an API key: environment first, then `secrets.toml`.
///
/// Keys are never returned through the HTTP API and never written to
/// `config.toml`, which is meant to be copyable and shareable.
pub fn secret_for(root: &Path, role: &str) -> Option<String> {
    let env_name = format!("GSWIKI_{}_API_KEY", role.to_ascii_uppercase());
    if let Ok(value) = std::env::var(&env_name) {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    let path = root.join("secrets.toml");
    let text = std::fs::read_to_string(path).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    value
        .get(role)
        .and_then(|section| section.get("api_key"))
        .and_then(|key| key.as_str())
        .map(str::to_owned)
        .filter(|key| !key.trim().is_empty())
}

/// Persist an API key in `secrets.toml` with owner-only permissions.
pub fn set_secret(root: &Path, role: &str, api_key: Option<&str>) -> Result<()> {
    let path = root.join("secrets.toml");
    let mut value: toml::Value = if path.exists() {
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()))
    } else {
        toml::Value::Table(toml::map::Map::new())
    };
    let Some(table) = value.as_table_mut() else {
        return Err(EngineError::InvalidState(
            "secrets.toml is not a table".into(),
        ));
    };
    match api_key {
        Some(key) if !key.trim().is_empty() => {
            let mut section = toml::map::Map::new();
            section.insert("api_key".into(), toml::Value::String(key.trim().into()));
            table.insert(role.into(), toml::Value::Table(section));
        }
        _ => {
            table.remove(role);
        }
    }
    let text = toml::to_string_pretty(&value)
        .map_err(|error| EngineError::InvalidData(format!("serialise secrets: {error}")))?;
    std::fs::write(&path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Mask a key for display: keep the last four characters only.
pub fn mask_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.chars().count() <= 4 {
        return "…".into();
    }
    let tail: String = trimmed
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

// ---------------------------------------------------------------------------
// Provider traits
// ---------------------------------------------------------------------------

/// Turn text into vectors. Synchronous because the retrieval pipeline is
/// synchronous and already runs inside a blocking worker.
pub trait Embedder: Send + Sync {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
    fn model(&self) -> &str;
    fn dim(&self) -> usize;

    fn embed_one(&self, text: &str) -> Result<Vec<f32>> {
        let mut vectors = self.embed(std::slice::from_ref(&text.to_owned()))?;
        vectors
            .pop()
            .ok_or_else(|| EngineError::InvalidData("embedding service returned no vector".into()))
    }
}

/// Reorder candidate documents by relevance to a query.
///
/// Results carry the original index so duplicates in the candidate list cannot
/// be confused with each other.
pub trait Reranker: Send + Sync {
    fn rerank(&self, query: &str, documents: &[String], top_n: usize) -> Result<Vec<(usize, f64)>>;
    fn model(&self) -> &str;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
        }
    }
}

/// A chat completion endpoint. Used only for asynchronous knowledge work —
/// mining, consolidation judgment and summarisation — never on the query path.
pub trait Chat: Send + Sync {
    fn complete(&self, messages: &[ChatMessage], max_tokens: u32) -> Result<String>;
    fn model(&self) -> &str;
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// The live provider set, swapped atomically when configuration changes.
///
/// `generation` increments on every swap so caches keyed on the provider set can
/// be invalidated without inspecting the config.
pub struct ModelRegistry {
    pub config: ModelConfig,
    pub embedder: Option<Arc<dyn Embedder>>,
    pub reranker: Option<Arc<dyn Reranker>>,
    pub chat: Option<Arc<dyn Chat>>,
    pub status: Vec<RoleStatus>,
    pub warnings: Vec<String>,
    embedder_breaker: Option<CircuitBreaker>,
    generation: AtomicU64,
}

impl std::fmt::Debug for ModelRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelRegistry")
            .field("embedding", &self.config.embedding.provider)
            .field("rerank", &self.config.rerank.provider)
            .field("llm", &self.config.llm.provider)
            .field("embedder_ready", &self.embedder.is_some())
            .finish()
    }
}

impl ModelRegistry {
    /// Build providers from configuration, recording per-role status.
    ///
    /// A failing role is recorded and left unavailable — a broken model must not
    /// prevent the service from starting or take lexical search down with it.
    pub fn build(config: ModelConfig, root: &Path) -> Self {
        let mut warnings = Vec::new();
        let mut status = Vec::new();
        let mut embedder: Option<Arc<dyn Embedder>> = None;
        let mut reranker: Option<Arc<dyn Reranker>> = None;
        let mut chat: Option<Arc<dyn Chat>> = None;

        let embedding_provider = EmbeddingProvider::parse(&config.embedding.provider);
        if embedding_provider == EmbeddingProvider::None {
            status.push(RoleStatus {
                role: Role::Embedding.as_str().into(),
                provider: embedding_provider.as_str().into(),
                state: ProviderState::Disabled,
                consecutive_failures: 0,
            });
        } else {
            match openai::OpenAiEmbedder::new(&config.embedding, root) {
                Ok(provider) => {
                    status.push(RoleStatus {
                        role: Role::Embedding.as_str().into(),
                        provider: embedding_provider.as_str().into(),
                        state: ProviderState::Unverified {
                            model: provider.model().to_owned(),
                        },
                        consecutive_failures: 0,
                    });
                    embedder = Some(Arc::new(provider));
                }
                Err(error) => {
                    warnings.push(format!("embedding unavailable: {error}"));
                    status.push(RoleStatus {
                        role: Role::Embedding.as_str().into(),
                        provider: embedding_provider.as_str().into(),
                        state: ProviderState::Failed {
                            stage: ProbeStage::BadResponse,
                            message: error.to_string(),
                            at: Utc::now(),
                        },
                        consecutive_failures: 0,
                    });
                }
            }
        }

        let rerank_provider = RerankProvider::parse(&config.rerank.provider);
        if rerank_provider == RerankProvider::None {
            status.push(RoleStatus {
                role: Role::Rerank.as_str().into(),
                provider: rerank_provider.as_str().into(),
                state: ProviderState::Disabled,
                consecutive_failures: 0,
            });
        } else {
            match rerank::HttpReranker::new(&config.rerank, root) {
                Ok(provider) => {
                    status.push(RoleStatus {
                        role: Role::Rerank.as_str().into(),
                        provider: rerank_provider.as_str().into(),
                        state: ProviderState::Unverified {
                            model: provider.model().to_owned(),
                        },
                        consecutive_failures: 0,
                    });
                    reranker = Some(Arc::new(provider));
                }
                Err(error) => {
                    warnings.push(format!("rerank unavailable: {error}"));
                    status.push(RoleStatus {
                        role: Role::Rerank.as_str().into(),
                        provider: rerank_provider.as_str().into(),
                        state: ProviderState::Failed {
                            stage: ProbeStage::BadResponse,
                            message: error.to_string(),
                            at: Utc::now(),
                        },
                        consecutive_failures: 0,
                    });
                }
            }
        }

        let chat_provider = ChatProvider::parse(&config.llm.provider);
        if chat_provider == ChatProvider::None {
            status.push(RoleStatus {
                role: Role::Llm.as_str().into(),
                provider: chat_provider.as_str().into(),
                state: ProviderState::Disabled,
                consecutive_failures: 0,
            });
        } else {
            match openai::OpenAiChat::new(&config.llm, root) {
                Ok(provider) => {
                    status.push(RoleStatus {
                        role: Role::Llm.as_str().into(),
                        provider: chat_provider.as_str().into(),
                        state: ProviderState::Unverified {
                            model: provider.model().to_owned(),
                        },
                        consecutive_failures: 0,
                    });
                    chat = Some(Arc::new(provider));
                }
                Err(error) => {
                    warnings.push(format!("llm unavailable: {error}"));
                    status.push(RoleStatus {
                        role: Role::Llm.as_str().into(),
                        provider: chat_provider.as_str().into(),
                        state: ProviderState::Failed {
                            stage: ProbeStage::BadResponse,
                            message: error.to_string(),
                            at: Utc::now(),
                        },
                        consecutive_failures: 0,
                    });
                }
            }
        }

        Self {
            config,
            embedder,
            reranker,
            chat,
            status,
            warnings,
            embedder_breaker: Some(CircuitBreaker::new(3, std::time::Duration::from_secs(30))),
            generation: AtomicU64::new(1),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Embedding call wrapped in the circuit breaker.
    pub fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let Some(embedder) = &self.embedder else {
            return Err(EngineError::InvalidState(
                "embedding provider is not configured".into(),
            ));
        };
        if let Some(breaker) = &self.embedder_breaker {
            if breaker.is_open() {
                return Err(EngineError::InvalidState(
                    "embedding provider circuit is open after repeated failures".into(),
                ));
            }
        }
        match embedder.embed(texts) {
            Ok(vectors) => {
                if let Some(breaker) = &self.embedder_breaker {
                    breaker.record_success();
                }
                Ok(vectors)
            }
            Err(error) => {
                if let Some(breaker) = &self.embedder_breaker {
                    breaker.record_failure();
                }
                Err(error)
            }
        }
    }

    /// Probe a role by issuing a real request. A TCP check would pass while the
    /// model name is wrong, which is the most common misconfiguration.
    pub fn probe(&self, role: Role) -> Result<ProviderState> {
        let started = std::time::Instant::now();
        match role {
            Role::Embedding => {
                let Some(embedder) = &self.embedder else {
                    return Ok(ProviderState::Disabled);
                };
                let vectors = embedder.embed(&["probe".to_owned()])?;
                let dim = vectors.first().map(Vec::len).unwrap_or(0);
                let latency_ms = started.elapsed().as_millis() as u64;
                if dim != embedder.dim() {
                    return Ok(ProviderState::Failed {
                        stage: ProbeStage::DimensionMismatch,
                        message: format!(
                            "service returned {dim}-dim vectors but config says {}",
                            embedder.dim()
                        ),
                        at: Utc::now(),
                    });
                }
                Ok(ProviderState::Ready {
                    model: embedder.model().to_owned(),
                    dim: Some(dim),
                    latency_ms,
                })
            }
            Role::Rerank => {
                let Some(reranker) = &self.reranker else {
                    return Ok(ProviderState::Disabled);
                };
                let results = reranker.rerank(
                    "probe",
                    &["first candidate".to_owned(), "second candidate".to_owned()],
                    2,
                )?;
                if results.is_empty() {
                    return Ok(ProviderState::Failed {
                        stage: ProbeStage::BadResponse,
                        message: "rerank returned no results".into(),
                        at: Utc::now(),
                    });
                }
                Ok(ProviderState::Ready {
                    model: reranker.model().to_owned(),
                    dim: None,
                    latency_ms: started.elapsed().as_millis() as u64,
                })
            }
            Role::Llm => {
                let Some(chat) = &self.chat else {
                    return Ok(ProviderState::Disabled);
                };
                // Reasoning models spend tokens on hidden reasoning before emitting
                // content; a small budget yields an empty completion and a false
                // "provider broken" verdict.
                let reply = chat.complete(&[ChatMessage::user("reply with the word ok")], 256)?;
                if reply.trim().is_empty() {
                    return Ok(ProviderState::Failed {
                        stage: ProbeStage::BadResponse,
                        message: "model returned an empty completion".into(),
                        at: Utc::now(),
                    });
                }
                Ok(ProviderState::Ready {
                    model: chat.model().to_owned(),
                    dim: None,
                    latency_ms: started.elapsed().as_millis() as u64,
                })
            }
        }
    }
}

pub mod openai;
pub mod rerank;
