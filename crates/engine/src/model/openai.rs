//! OpenAI-compatible providers.
//!
//! `/v1/embeddings` and `/v1/chat/completions` are the de facto wire formats:
//! llama.cpp, vLLM, Ollama, LM Studio and the hosted APIs all speak them. One
//! implementation therefore covers local and remote deployments.
//!
//! These clients are used from blocking workers, so they use `reqwest::blocking`
//! and never touch the async runtime.

use super::{secret_for, Chat, ChatConfig, ChatMessage, Embedder, EmbeddingConfig};
use crate::{EngineError, Result as EngineResult};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// Fallback cap when the configured limit is unusable. Real deployments set this
/// through `embedding.max_input_chars`; the default is chosen to stay well
/// inside a local server's context window.
const DEFAULT_MAX_INPUT_CHARS: usize = 1024;

/// How many times a transient failure is retried before reporting it.
const MAX_RETRIES: u32 = 4;

/// Upper bound on cached single-query embedding vectors. At 1024 dimensions this
/// keeps roughly 1 MB of vectors (plus map/key overhead) per embedder instance.
const QUERY_CACHE_CAP: usize = 256;

/// A local inference server answers 503 while it loads a model, and loading can
/// take tens of seconds. Backing off briefly guarantees a failed index build, so
/// retries wait progressively longer.
fn retry_delay(attempt: u32) -> Duration {
    Duration::from_millis(match attempt {
        0 => 1_000,
        1 => 3_000,
        2 => 8_000,
        _ => 15_000,
    })
}

/// Statuses worth retrying: rate limiting and server-side unavailability.
fn retryable(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        || status.is_server_error()
}

/// Deterministic context/size overflow responses must NOT be retried with sleeps:
/// retrying an oversized batch never makes it smaller. Return Err immediately so
/// `embed_adaptive` bisects the batch right away instead of burning ~27s per level.
fn is_context_size_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("context_length_exceeded")
        || (lower.contains("context")
            && (lower.contains("exceed")
                || lower.contains("too many")
                || lower.contains("too long")))
        || lower.contains("too many tokens")
}

fn build_client(timeout_ms: u64) -> EngineResult<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(timeout_ms))
        // The endpoint is local by default; a system proxy must not intercept
        // loopback traffic.
        .no_proxy()
        .build()
        .map_err(|error| EngineError::InvalidData(format!("http client: {error}")))
}

/// Join a base URL with a path, tolerating a trailing slash on either side.
fn endpoint(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let path = path.trim_start_matches('/');
    // openai 兼容端点的标准路径都在 /v1 下（de facto wire format）。
    // 裸主机（base_url 不含任何路径）自动补 /v1，消除「漏写 /v1 导致 404」
    // 的配置陷阱；已含路径（/v1、/openai/...、/api/...）的配置尊重不动。
    let bare_host = {
        let after_scheme = base.split("://").nth(1).unwrap_or(base);
        !after_scheme.contains('/')
    };
    if bare_host {
        format!("{base}/v1/{path}")
    } else {
        format!("{base}/{path}")
    }
}

#[cfg(test)]
mod endpoint_tests {
    #[test]
    fn bare_host_gets_v1_but_configured_paths_are_respected() {
        assert_eq!(
            super::endpoint("https://api.openai.com", "chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            super::endpoint("https://token-plan-cn.xiaomimimo.com/", "chat/completions"),
            "https://token-plan-cn.xiaomimimo.com/v1/chat/completions"
        );
        assert_eq!(
            super::endpoint("http://127.0.0.1:5101/v1", "embeddings"),
            "http://127.0.0.1:5101/v1/embeddings"
        );
        assert_eq!(
            super::endpoint(
                "https://azure.example.com/openai/deployments/x",
                "chat/completions"
            ),
            "https://azure.example.com/openai/deployments/x/chat/completions"
        );
    }
}

/// Classify a transport error so the settings page can explain it.
fn classify(error: &reqwest::Error) -> EngineError {
    if error.is_timeout() {
        return EngineError::InvalidData("embedding endpoint timed out".into());
    }
    if let Some(status) = error.status() {
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return EngineError::InvalidData(format!("endpoint rejected credentials ({status})"));
        }
        return EngineError::InvalidData(format!("endpoint returned {status}"));
    }
    EngineError::InvalidData(format!("endpoint unreachable: {error}"))
}

// ---------------------------------------------------------------------------
// Embeddings
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct EmbedRequest<'a> {
    model: &'a str,
    input: &'a [String],
    /// Ask for base64 only when needed; floats are the portable default.
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding_format: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedDatum>,
}

#[derive(Debug, Deserialize)]
struct EmbedDatum {
    embedding: Vec<f32>,
    #[serde(default)]
    index: usize,
}

struct QueryCache {
    map: HashMap<String, Vec<f32>>,
    order: VecDeque<String>,
}

type ChunkSlot = Mutex<Option<EngineResult<Vec<Vec<f32>>>>>;

pub struct OpenAiEmbedder {
    client: reqwest::blocking::Client,
    /// Separate client with a generous timeout for multi-text batch arrays:
    /// bulk batches legitimately take longer than interactive single-query timeouts.
    batch_client: reqwest::blocking::Client,
    url: String,
    model: String,
    dim: usize,
    batch_size: usize,
    max_input_chars: usize,
    max_batch_chars: usize,
    api_key: Option<String>,
    query_cache: Mutex<QueryCache>,
    /// Cached `/props` total_slots probe (None when endpoint does not expose it).
    probed_slots: std::sync::OnceLock<Option<usize>>,
}

impl OpenAiEmbedder {
    pub fn new(config: &EmbeddingConfig, root: &Path) -> EngineResult<Self> {
        if config.base_url.trim().is_empty() {
            return Err(EngineError::InvalidData(
                "embedding.base_url is empty".into(),
            ));
        }
        Ok(Self {
            client: build_client(config.timeout_ms)?,
            batch_client: build_client(config.timeout_ms.max(60_000))?,
            url: endpoint(&config.base_url, "embeddings"),
            model: config.model.clone(),
            dim: config.dim,
            batch_size: config.batch_size.max(1),
            max_input_chars: if config.max_input_chars == 0 {
                DEFAULT_MAX_INPUT_CHARS
            } else {
                config.max_input_chars
            },
            max_batch_chars: config.max_batch_chars.max(1024),
            api_key: secret_for(root, "embedding"),
            query_cache: Mutex::new(QueryCache {
                map: HashMap::new(),
                order: VecDeque::new(),
            }),
            probed_slots: std::sync::OnceLock::new(),
        })
    }

    /// Probe llama.cpp-compatible `/props` once per client instance to learn actual
    /// inference slots (`total_slots`). Fail-open to None for non-llama servers.
    fn server_slots(&self) -> Option<usize> {
        *self
            .probed_slots
            .get_or_init(|| probe_server_slots(&self.client, &self.url))
    }

    /// Lock the query cache, recovering the contents if a previous holder panicked.
    fn lock_query_cache(&self) -> MutexGuard<'_, QueryCache> {
        self.query_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn truncate_input(&self, text: &str) -> String {
        if text.chars().count() > self.max_input_chars {
            text.chars().take(self.max_input_chars).collect()
        } else {
            text.to_owned()
        }
    }

    fn parallel_workers(&self) -> usize {
        let env_value = std::env::var("GSWIKI_EMBED_PARALLELISM").ok();
        resolve_parallel_workers(&self.url, env_value.as_deref(), self.server_slots())
    }

    /// Split texts into batches by count and character budget, preserving order.
    fn chunk_inputs(&self, texts: &[String]) -> Vec<Vec<String>> {
        let mut chunks = Vec::new();
        let mut current: Vec<String> = Vec::new();
        let mut current_chars = 0usize;
        for text in texts {
            let chars = text.chars().count().min(self.max_input_chars);
            if !current.is_empty()
                && (current.len() >= self.batch_size
                    || current_chars + chars > self.max_batch_chars)
            {
                chunks.push(std::mem::take(&mut current));
                current_chars = 0;
            }
            current_chars += chars;
            current.push(text.clone());
        }
        if !current.is_empty() {
            chunks.push(current);
        }
        chunks
    }

    /// Run chunk requests on a fixed pool of scoped worker threads, reassembling
    /// results in original chunk order and returning the lowest-index error.
    fn embed_parallel(
        &self,
        chunks: &[Vec<String>],
        workers: usize,
    ) -> EngineResult<Vec<Vec<f32>>> {
        let slots: Vec<ChunkSlot> = (0..chunks.len()).map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        let worker_count = workers.min(chunks.len());
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= chunks.len() {
                        break;
                    }
                    let result = self.embed_adaptive(&chunks[idx]);
                    let mut slot = slots[idx]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *slot = Some(result);
                });
            }
        });

        let mut out = Vec::new();
        for slot in &slots {
            let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.take() {
                Some(Ok(vectors)) => out.extend(vectors),
                Some(Err(error)) => return Err(error),
                None => {
                    return Err(EngineError::InvalidData(
                        "parallel embedding chunk did not produce a result".into(),
                    ));
                }
            }
        }
        Ok(out)
    }

    /// Send a batch, halving it on failure until it succeeds or reaches one item.
    ///
    /// Providers die on oversized requests rather than returning a clean error;
    /// bisecting the batch turns that into a slower success instead of a failed
    /// index build.
    fn embed_adaptive(&self, texts: &[String]) -> EngineResult<Vec<Vec<f32>>> {
        match self.embed_batch(texts) {
            Ok(vectors) => Ok(vectors),
            Err(_error) if texts.len() > 1 => {
                let mid = texts.len() / 2;
                let mut out = self.embed_adaptive(&texts[..mid])?;
                out.extend(self.embed_adaptive(&texts[mid..])?);
                Ok(out)
            }
            Err(error) => Err(error),
        }
    }

    fn embed_batch(&self, texts: &[String]) -> EngineResult<Vec<Vec<f32>>> {
        self.embed_batch_with_qos(texts, crate::qos::global_embed_qos())
    }

    fn embed_batch_with_qos(
        &self,
        texts: &[String],
        qos: &crate::qos::EmbedQos,
    ) -> EngineResult<Vec<Vec<f32>>> {
        // Offline multi-text batches hold one offline slot for the batch lifetime.
        // Online single-text requests (texts.len() == 1, including embed_one and
        // adaptive-bisected len=1 retries) never touch the offline semaphore.
        // Permit acquisition times out after 60s and degrades to direct execution
        // (counted in qos::offline_qos_timeout_degradations) instead of hanging.
        let _offline_permit = if texts.len() > 1 {
            match qos.acquire_offline(Duration::from_secs(60)) {
                Some(permit) => Some(permit),
                None => {
                    crate::qos::record_offline_timeout_degradation();
                    None
                }
            }
        } else {
            None
        };
        let payload: Vec<String> = texts.iter().map(|text| self.truncate_input(text)).collect();
        let body = EmbedRequest {
            model: &self.model,
            input: &payload,
            encoding_format: None,
        };

        let mut last_error = None;
        for attempt in 0..=MAX_RETRIES {
            let client = if texts.len() > 1 {
                &self.batch_client
            } else {
                &self.client
            };
            let mut request = client.post(&self.url).json(&body);
            if let Some(key) = &self.api_key {
                request = request.bearer_auth(key);
            }
            match request.send() {
                Ok(response) => {
                    if !response.status().is_success() {
                        let status = response.status();
                        let detail = response.text().unwrap_or_default();
                        last_error = Some(EngineError::InvalidData(format!(
                            "embedding service returned {status}: {}",
                            detail.chars().take(200).collect::<String>()
                        )));
                        // 4xx other than 429 or deterministic context overflow never succeed on retry.
                        if !retryable(status) || is_context_size_error(&detail) {
                            break;
                        }
                        if attempt < MAX_RETRIES {
                            std::thread::sleep(retry_delay(attempt));
                        }
                        continue;
                    }
                    let parsed: EmbedResponse = response.json().map_err(|error| {
                        EngineError::InvalidData(format!("embedding response: {error}"))
                    })?;
                    if parsed.data.len() != payload.len() {
                        return Err(EngineError::InvalidData(format!(
                            "expected {} embeddings, got {}",
                            payload.len(),
                            parsed.data.len()
                        )));
                    }
                    // Restore order: providers are allowed to answer out of order.
                    let mut ordered: Vec<Option<Vec<f32>>> = vec![None; payload.len()];
                    for (position, datum) in parsed.data.into_iter().enumerate() {
                        let slot = if datum.index < ordered.len() {
                            datum.index
                        } else {
                            position
                        };
                        ordered[slot] = Some(datum.embedding);
                    }
                    let mut vectors = Vec::with_capacity(ordered.len());
                    for slot in ordered {
                        let Some(vector) = slot else {
                            return Err(EngineError::InvalidData(
                                "embedding response was missing an entry".into(),
                            ));
                        };
                        if vector.len() != self.dim {
                            return Err(EngineError::InvalidData(format!(
                                "embedding service returned {}-dim vectors but config says {}",
                                vector.len(),
                                self.dim
                            )));
                        }
                        vectors.push(vector);
                    }
                    return Ok(vectors);
                }
                Err(error) => {
                    last_error = Some(classify(&error));
                    if attempt < MAX_RETRIES {
                        std::thread::sleep(retry_delay(attempt));
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            EngineError::InvalidData("embedding request failed without a response".into())
        }))
    }
}

impl Embedder for OpenAiEmbedder {
    fn embed(&self, texts: &[String]) -> EngineResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        // Chunk by count first, then by total characters: a batch of 32 short
        // strings and a batch of 32 long ones stress a server very differently.
        let chunks = self.chunk_inputs(texts);
        let workers = self.parallel_workers();
        if workers > 1 && chunks.len() > 1 {
            return self.embed_parallel(&chunks, workers);
        }
        let mut out = Vec::with_capacity(texts.len());
        for chunk in &chunks {
            out.extend(self.embed_adaptive(chunk)?);
        }
        Ok(out)
    }

    /// Embed one query with a bounded FIFO cache. The mutex is never held across
    /// HTTP requests, so distinct uncached queries proceed concurrently.
    fn embed_one(&self, text: &str) -> EngineResult<Vec<f32>> {
        let key = self.truncate_input(text);
        if let Some(cached) = self.lock_query_cache().map.get(&key) {
            return Ok(cached.clone());
        }

        let mut vectors = self.embed_adaptive(std::slice::from_ref(&key))?;
        let vector = vectors.pop().ok_or_else(|| {
            EngineError::InvalidData("embedding service returned no vector".into())
        })?;

        let mut cache = self.lock_query_cache();
        if !cache.map.contains_key(&key) {
            while cache.map.len() >= QUERY_CACHE_CAP {
                match cache.order.pop_front() {
                    Some(oldest) => {
                        cache.map.remove(&oldest);
                    }
                    None => break,
                }
            }
            cache.order.push_back(key.clone());
        }
        cache.map.insert(key, vector.clone());
        Ok(vector)
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }
}

// ---------------------------------------------------------------------------
// Chat
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [WireMessage<'a>],
    max_tokens: u32,
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat<'a>>,
}

#[derive(Debug, Serialize)]
struct WireMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Debug, Serialize)]
struct ResponseFormat<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessageWire,
}

#[derive(Debug, Deserialize)]
struct ChatMessageWire {
    #[serde(default)]
    content: String,
}

pub struct OpenAiChat {
    client: reqwest::blocking::Client,
    url: String,
    model: String,
    default_max_tokens: u32,
    api_key: Option<String>,
}

impl OpenAiChat {
    pub fn new(config: &ChatConfig, root: &Path) -> EngineResult<Self> {
        if config.base_url.trim().is_empty() {
            return Err(EngineError::InvalidData("llm.base_url is empty".into()));
        }
        Ok(Self {
            client: build_client(config.timeout_ms)?,
            url: endpoint(&config.base_url, "chat/completions"),
            model: config.model.clone(),
            default_max_tokens: config.max_output_tokens,
            api_key: secret_for(root, "llm"),
        })
    }

    /// Ask for a JSON object. Mining needs structured output, and letting the
    /// model free-form it means parsing prose on every call.
    pub fn complete_json(
        &self,
        messages: &[ChatMessage],
        max_tokens: u32,
    ) -> EngineResult<serde_json::Value> {
        let text = self.complete_with(messages, max_tokens, Some("json_object"))?;
        // Models occasionally wrap JSON in a code fence despite json mode.
        let cleaned = text
            .trim()
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim();
        serde_json::from_str(cleaned).map_err(|error| {
            EngineError::InvalidData(format!("model did not return valid JSON: {error}"))
        })
    }

    fn complete_with(
        &self,
        messages: &[ChatMessage],
        max_tokens: u32,
        response_format: Option<&str>,
    ) -> EngineResult<String> {
        let wire: Vec<WireMessage<'_>> = messages
            .iter()
            .map(|message| WireMessage {
                role: &message.role,
                content: &message.content,
            })
            .collect();
        let mut budget = if max_tokens == 0 {
            self.default_max_tokens
        } else {
            max_tokens
        };
        let mut last_error = None;
        for attempt in 0..=MAX_RETRIES {
            let body = ChatRequest {
                model: &self.model,
                messages: &wire,
                max_tokens: budget,
                temperature: 0.2,
                response_format: response_format.map(|kind| ResponseFormat { kind }),
            };
            let mut request = self.client.post(&self.url).json(&body);
            if let Some(key) = &self.api_key {
                request = request.bearer_auth(key);
            }
            match request.send() {
                Ok(response) => {
                    if !response.status().is_success() {
                        let status = response.status();
                        let detail = response.text().unwrap_or_default();
                        last_error = Some(EngineError::InvalidData(format!(
                            "chat endpoint returned {status}: {}",
                            detail.chars().take(200).collect::<String>()
                        )));
                        if !retryable(status) {
                            break;
                        }
                        if attempt < MAX_RETRIES {
                            std::thread::sleep(retry_delay(attempt));
                        }
                        continue;
                    }
                    let parsed: ChatResponse = response.json().map_err(|error| {
                        EngineError::InvalidData(format!("chat response: {error}"))
                    })?;
                    let Some(choice) = parsed.choices.into_iter().next() else {
                        return Err(EngineError::InvalidData(
                            "chat response contained no choices".into(),
                        ));
                    };
                    // A truncated completion with no content means the budget was spent
                    // before any visible text; give it more room and try again.
                    if choice.message.content.trim().is_empty() && attempt < MAX_RETRIES {
                        budget = budget.saturating_mul(4).min(8192);
                        last_error = Some(EngineError::InvalidData(
                            "model produced an empty completion".into(),
                        ));
                        std::thread::sleep(retry_delay(attempt));
                        continue;
                    }
                    return Ok(choice.message.content);
                }
                Err(error) => {
                    last_error = Some(classify(&error));
                    if attempt < MAX_RETRIES {
                        std::thread::sleep(retry_delay(attempt));
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            EngineError::InvalidData("chat request failed without a response".into())
        }))
    }
}

impl Chat for OpenAiChat {
    fn complete(&self, messages: &[ChatMessage], max_tokens: u32) -> EngineResult<String> {
        self.complete_with(messages, max_tokens, None)
    }

    fn model(&self) -> &str {
        &self.model
    }
}

/// Resolve embedding batch parallelism for a URL and optional env override.
/// Loopback servers default to 4 concurrent sub-batches; remote APIs stay at 1
/// unless `GSWIKI_EMBED_PARALLELISM` explicitly requests 1..=8.
/// Resolve effective parallel chunk workers, capping default loopback workers by
/// the server's real `total_slots` so a single-slot (`--parallel 1`) server never
/// gets flooded with concurrent large arrays (which caused timeout storms).
fn resolve_parallel_workers(
    url: &str,
    env_opt: Option<&str>,
    server_slots: Option<usize>,
) -> usize {
    let base = parallel_workers_for(url, env_opt);
    let explicit_env = env_opt
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .is_some_and(|n| n > 0);
    if explicit_env {
        return base;
    }
    match server_slots {
        Some(slots) if slots >= 1 => base.min(slots).max(1),
        _ => base,
    }
}

fn probe_server_slots(client: &reqwest::blocking::Client, embed_url: &str) -> Option<usize> {
    let (scheme, rest) = embed_url.split_once("://").unwrap_or(("http", embed_url));
    let host_port = rest.split('/').next().unwrap_or("");
    if host_port.is_empty() {
        return None;
    }
    let props_url = format!("{scheme}://{host_port}/props");
    let resp = client
        .get(&props_url)
        .timeout(Duration::from_millis(800))
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let value: serde_json::Value = resp.json().ok()?;
    value
        .get("total_slots")
        .and_then(serde_json::Value::as_u64)
        .filter(|&n| n >= 1)
        .map(|n| n.min(64) as usize)
}

fn parallel_workers_for(url: &str, env_opt: Option<&str>) -> usize {
    if let Some(raw) = env_opt {
        if let Ok(parsed) = raw.trim().parse::<usize>() {
            if parsed > 0 {
                return parsed.clamp(1, 8);
            }
        }
    }
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let host_port = after_scheme.split('/').next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    if host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") {
        4
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_join_handles_slashes() {
        assert_eq!(
            endpoint("http://127.0.0.1:5101/v1", "embeddings"),
            "http://127.0.0.1:5101/v1/embeddings"
        );
        assert_eq!(
            endpoint("http://127.0.0.1:5101/v1/", "embeddings"),
            "http://127.0.0.1:5101/v1/embeddings"
        );
    }
}

#[cfg(test)]
mod embed_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    const TEST_DIM: usize = 4;

    fn mock_vector(text: &str) -> Vec<f32> {
        let count = text.chars().count() as f32;
        let first = text.chars().next().map(u32::from).unwrap_or(0) as f32;
        let last = text.chars().next_back().map(u32::from).unwrap_or(0) as f32;
        let sum = (text.chars().map(u32::from).sum::<u32>() % 100_000) as f32;
        vec![count, first, last, sum]
    }

    struct MockState {
        requests: AtomicUsize,
        active: AtomicUsize,
        peak_active: AtomicUsize,
        delay_ms: AtomicU64,
    }

    struct MockServer {
        url: String,
        state: Arc<MockState>,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(delay_ms: u64) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind: {e}"));
            listener
                .set_nonblocking(true)
                .unwrap_or_else(|e| panic!("nonblocking: {e}"));
            let addr = listener
                .local_addr()
                .unwrap_or_else(|e| panic!("local_addr: {e}"));
            let state = Arc::new(MockState {
                requests: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                peak_active: AtomicUsize::new(0),
                delay_ms: AtomicU64::new(delay_ms),
            });
            let stop = Arc::new(AtomicBool::new(false));
            let accept_state = Arc::clone(&state);
            let accept_stop = Arc::clone(&stop);
            let join = std::thread::spawn(move || {
                while !accept_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let state = Arc::clone(&accept_state);
                            std::thread::spawn(move || handle_conn(stream, state));
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
            Self {
                url: format!("http://{addr}/v1"),
                state,
                stop,
                join: Some(join),
            }
        }

        fn requests(&self) -> usize {
            self.state.requests.load(Ordering::Relaxed)
        }

        fn peak_active(&self) -> usize {
            self.state.peak_active.load(Ordering::Relaxed)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn handle_conn(stream: TcpStream, state: Arc<MockState>) {
        // Accepted sockets inherit O_NONBLOCK from nonblocking listeners on macOS/BSD.
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut reader = BufReader::new(&stream);
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; content_length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let parsed: serde_json::Value = match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => return,
        };
        let inputs: Vec<&str> = parsed["input"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();

        let active_now = state.active.fetch_add(1, Ordering::Relaxed) + 1;
        state.peak_active.fetch_max(active_now, Ordering::Relaxed);
        state.requests.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(
            state.delay_ms.load(Ordering::Relaxed),
        ));

        let data: Vec<serde_json::Value> = inputs
            .iter()
            .enumerate()
            .map(|(index, text)| {
                serde_json::json!({ "index": index, "embedding": mock_vector(text) })
            })
            .collect();
        let response = serde_json::to_string(&serde_json::json!({ "data": data }))
            .unwrap_or_else(|e| panic!("serialize: {e}"));
        let mut writer = stream;
        let _ = writer.set_nodelay(true);
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.len()
        );
        let packet = format!("{header}{response}");
        let _ = writer.write_all(packet.as_bytes());
        let _ = writer.flush();
        state.active.fetch_sub(1, Ordering::Relaxed);
    }

    fn make_embedder(url: &str, batch_size: usize) -> (OpenAiEmbedder, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let config = EmbeddingConfig {
            provider: "openai".into(),
            base_url: url.to_owned(),
            model: "mock-model".into(),
            dim: TEST_DIM,
            batch_size,
            max_input_chars: 1024,
            max_batch_chars: 24_000,
            timeout_ms: 5_000,
            allow_remote: true,
        };
        let embedder = OpenAiEmbedder::new(&config, dir.path())
            .unwrap_or_else(|e| panic!("embedder new: {e}"));
        (embedder, dir)
    }

    #[test]
    fn multi_chunk_parallel_embed_overlaps_and_preserves_order() {
        let server = MockServer::start(30);
        // Loopback URL defaults to 4 workers without touching process env.
        // Offline multi-text chunks are now globally gated by EmbedQos (default 1 slot),
        // so parallel chunk overlap is exercised with online-sized single-text chunks
        // (which bypass the offline semaphore); multi-text slots are tested in qos_tests.
        let (embedder, _dir) = make_embedder(&server.url, 1);
        let texts: Vec<String> = (0..10)
            .map(|i| format!("第 {i} 条测试文本 alpha-{i}"))
            .collect();

        let vectors = embedder
            .embed(&texts)
            .unwrap_or_else(|e| panic!("embed: {e}"));
        assert_eq!(vectors.len(), texts.len());
        for (idx, text) in texts.iter().enumerate() {
            assert_eq!(vectors[idx], mock_vector(text), "order mismatch at {idx}");
        }
        assert!(
            server.peak_active() >= 2,
            "expected overlapping requests on loopback, peak in-flight was {}",
            server.peak_active()
        );
    }

    #[test]
    fn remote_url_defaults_to_sequential_batches() {
        assert_eq!(parallel_workers_for("https://api.example.com/v1", None), 1);
        assert_eq!(parallel_workers_for("http://127.0.0.1:5101/v1", None), 4);
        assert_eq!(parallel_workers_for("http://localhost:8080/v1", None), 4);
        assert_eq!(
            parallel_workers_for("https://api.example.com/v1", Some("3")),
            3
        );
        assert_eq!(
            parallel_workers_for("https://api.example.com/v1", Some("99")),
            8
        );
    }

    #[test]
    fn embed_one_caches_query_vectors_without_breaking_semantics() {
        let server = MockServer::start(1);
        let (embedder, _dir) = make_embedder(&server.url, 8);

        let first = embedder
            .embed_one("同一个查询")
            .unwrap_or_else(|e| panic!("embed_one: {e}"));
        for _ in 0..2 {
            let again = embedder
                .embed_one("同一个查询")
                .unwrap_or_else(|e| panic!("embed_one: {e}"));
            assert_eq!(again, first);
        }
        assert_eq!(server.requests(), 1, "expected cache hits without HTTP");

        let second = embedder
            .embed_one("另一个查询")
            .unwrap_or_else(|e| panic!("embed_one: {e}"));
        assert_eq!(second, mock_vector("另一个查询"));
        assert_eq!(server.requests(), 2);

        // Uncached batch path must agree bit-for-bit with cached embed_one.
        let batch = embedder
            .embed(&["同一个查询".to_owned(), "另一个查询".to_owned()])
            .unwrap_or_else(|e| panic!("embed: {e}"));
        assert_eq!(batch[0], first);
        assert_eq!(batch[1], second);

        // Overflow FIFO capacity with distinct queries: oldest entries are evicted.
        for i in 0..300 {
            embedder
                .embed_one(&format!("cache-fill-query-{i}"))
                .unwrap_or_else(|e| panic!("embed_one fill {i}: {e}"));
        }
        let before = server.requests();
        embedder
            .embed_one("cache-fill-query-0")
            .unwrap_or_else(|e| panic!("evicted re-fetch: {e}"));
        assert_eq!(
            server.requests(),
            before + 1,
            "oldest evicted query must hit the backend again"
        );
        embedder
            .embed_one("cache-fill-query-299")
            .unwrap_or_else(|e| panic!("recent query: {e}"));
        assert_eq!(
            server.requests(),
            before + 1,
            "recent query must still be cached"
        );
    }

    #[test]
    fn concurrent_distinct_queries_do_not_serialize_on_cache_lock() {
        let server = MockServer::start(40);
        let (embedder, _dir) = make_embedder(&server.url, 8);
        let embedder = Arc::new(embedder);

        let started = std::time::Instant::now();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let embedder = Arc::clone(&embedder);
                std::thread::spawn(move || {
                    embedder.embed_one(&format!("distinct concurrent query {i}"))
                })
            })
            .collect();
        for handle in handles {
            let result = handle.join().unwrap_or_else(|_| panic!("worker panicked"));
            result.unwrap_or_else(|e| panic!("embed_one: {e}"));
        }
        let elapsed = started.elapsed();
        // Overlap at the mock backend is deterministic and immune to host CPU load:
        // holding the cache mutex across HTTP would cap peak in-flight at 1.
        assert!(
            server.peak_active() >= 2,
            "distinct queries serialized on cache lock (peak={}, elapsed={elapsed:?})",
            server.peak_active()
        );
    }
}

#[cfg(test)]
mod context_overflow_retry_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn context_size_overflow_is_not_retried_and_bisects_immediately() {
        for msg in [
            "request (2531 tokens) exceeds the available context size (2048 tokens), try increasing it",
            "{\"error\":{\"code\":\"context_length_exceeded\"}}",
            "too many tokens in input",
        ] {
            assert!(is_context_size_error(msg), "should detect {msg}");
        }
        assert!(!is_context_size_error(
            "upstream temporarily unavailable, please retry"
        ));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let sizes = Arc::new(Mutex::new(Vec::<usize>::new()));
        let sizes_thread = Arc::clone(&sizes);
        let handle = std::thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(8) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let sizes_c = Arc::clone(&sizes_thread);
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut content_len = 0usize;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            let mut buf = vec![0u8; content_len];
                            reader.read_exact(&mut buf).unwrap_or(());
                            if buf.is_empty() {
                                let body = "{\"total_slots\":4}";
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(body.as_bytes());
                                return;
                            }
                            let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
                            let n = v["input"].as_array().map(|a| a.len()).unwrap_or(0);
                            sizes_c.lock().unwrap().push(n);
                            if n > 8 {
                                let body = "{\"error\":\"request exceeds the available context size (2048 tokens)\"}";
                                let hdr = format!(
                                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(body.as_bytes());
                            } else {
                                let data: Vec<String> = (0..n)
                                    .map(|i| {
                                        format!(
                                            "{{\"index\":{i},\"embedding\":[{i}.0,1.0,2.0,3.0]}}"
                                        )
                                    })
                                    .collect();
                                let body = format!("{{\"data\":[{}]}}", data.join(","));
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(body.as_bytes());
                            }
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let config = EmbeddingConfig {
            provider: "openai".into(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
            model: "mock-model".into(),
            dim: 4,
            batch_size: 16,
            max_input_chars: 1024,
            max_batch_chars: 24_000,
            timeout_ms: 5_000,
            allow_remote: true,
        };
        let embedder = OpenAiEmbedder::new(&config, dir.path()).unwrap();
        let texts: Vec<String> = (0..16).map(|i| format!("item-{i}-abc")).collect();
        let t0 = Instant::now();
        let vectors = embedder.embed(&texts).unwrap();
        let elapsed_ms = t0.elapsed().as_millis();
        assert_eq!(vectors.len(), 16);
        let recorded = sizes.lock().unwrap().clone();
        assert_eq!(
            recorded.iter().filter(|&&n| n == 16).count(),
            1,
            "oversized batch must be attempted once only, got {recorded:?}"
        );
        assert_eq!(recorded.iter().filter(|&&n| n == 8).count(), 2);
        assert!(
            elapsed_ms < 3000,
            "context overflow retry wasted too much time: {elapsed_ms}ms"
        );
        drop(embedder);
        handle.join().ok();
    }
}

#[cfg(test)]
mod slot_aware_parallel_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn default_workers_capped_by_probed_slots_and_env_overrides() {
        assert_eq!(
            resolve_parallel_workers("http://127.0.0.1:5101/v1/embeddings", None, Some(1)),
            1
        );
        assert_eq!(
            resolve_parallel_workers("http://127.0.0.1:5101/v1/embeddings", None, Some(4)),
            4
        );
        assert_eq!(
            resolve_parallel_workers("http://127.0.0.1:5101/v1/embeddings", None, None),
            4
        );
        assert_eq!(
            resolve_parallel_workers("http://127.0.0.1:5101/v1/embeddings", Some("3"), Some(1)),
            3
        );
        assert_eq!(
            resolve_parallel_workers("https://api.example.com/v1/embeddings", None, Some(8)),
            1
        );
    }

    #[test]
    fn server_reported_single_slot_serializes_chunks_and_props_probed_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let props_hits = Arc::new(AtomicUsize::new(0));
        let active_posts = Arc::new(AtomicUsize::new(0));
        let peak_posts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let (ph_t, ac_t, pk_t) = (
            Arc::clone(&props_hits),
            Arc::clone(&active_posts),
            Arc::clone(&peak_posts),
        );
        let handle = std::thread::spawn(move || {
            let start = Instant::now();
            while !stop_t.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(15) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let (ph, ac, pk) =
                            (Arc::clone(&ph_t), Arc::clone(&ac_t), Arc::clone(&pk_t));
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut first_line = String::new();
                            if reader.read_line(&mut first_line).unwrap_or(0) == 0 {
                                return;
                            }
                            let mut content_len = 0usize;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            let mut buf = vec![0u8; content_len];
                            let _ = reader.read_exact(&mut buf);
                            if first_line.contains("GET /props") {
                                ph.fetch_add(1, Ordering::SeqCst);
                                let body = "{\"total_slots\":1}";
                                let hdr = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(body.as_bytes());
                                return;
                            }
                            let cur = ac.fetch_add(1, Ordering::SeqCst) + 1;
                            pk.fetch_max(cur, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(30));
                            ac.fetch_sub(1, Ordering::SeqCst);
                            let v: serde_json::Value =
                                serde_json::from_slice(&buf).unwrap_or_default();
                            let n = v["input"].as_array().map(|a| a.len()).unwrap_or(1);
                            let data: Vec<String> = (0..n)
                                .map(|i| {
                                    format!("{{\"index\":{i},\"embedding\":[{i}.0,1.0,2.0,3.0]}}")
                                })
                                .collect();
                            let body = format!("{{\"data\":[{}]}}", data.join(","));
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.write_all(body.as_bytes());
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(_) => break,
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let config = EmbeddingConfig {
            provider: "openai".into(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
            model: "m".into(),
            dim: 4,
            batch_size: 2,
            max_input_chars: 1024,
            max_batch_chars: 24_000,
            timeout_ms: 5_000,
            allow_remote: true,
        };
        let embedder = OpenAiEmbedder::new(&config, dir.path()).unwrap();
        let texts: Vec<String> = (0..8).map(|i| format!("t{i}")).collect();
        embedder.embed(&texts).unwrap();
        embedder.embed(&texts).unwrap();
        assert_eq!(
            peak_posts.load(Ordering::SeqCst),
            1,
            "server total_slots=1 must cap concurrent chunk POSTs to 1"
        );
        assert_eq!(
            props_hits.load(Ordering::SeqCst),
            1,
            "/props must be probed only once per client instance"
        );
        drop(embedder);
        stop.store(true, Ordering::Relaxed);
        handle.join().ok();
    }
}

#[cfg(test)]
mod qos_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    const DIM: usize = 4;

    struct QosMockState {
        active_multi: AtomicUsize,
        peak_multi: AtomicUsize,
        hold_offline: AtomicBool,
        release_held: AtomicBool,
        held_done: AtomicBool,
        held_signal: (Mutex<usize>, Condvar),
        delay_ms: u64,
    }

    struct QosMockServer {
        url: String,
        state: Arc<QosMockState>,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl QosMockServer {
        fn start(delay_ms: u64) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let state = Arc::new(QosMockState {
                active_multi: AtomicUsize::new(0),
                peak_multi: AtomicUsize::new(0),
                hold_offline: AtomicBool::new(false),
                release_held: AtomicBool::new(false),
                held_done: AtomicBool::new(false),
                held_signal: (Mutex::new(0), Condvar::new()),
                delay_ms,
            });
            let stop = Arc::new(AtomicBool::new(false));
            let accept_state = Arc::clone(&state);
            let accept_stop = Arc::clone(&stop);
            let join = std::thread::spawn(move || {
                while !accept_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let st = Arc::clone(&accept_state);
                            std::thread::spawn(move || handle_qos_conn(stream, st));
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
            Self {
                url: format!("http://{addr}/v1"),
                state,
                stop,
                join: Some(join),
            }
        }
    }

    impl Drop for QosMockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    fn handle_qos_conn(stream: TcpStream, state: Arc<QosMockState>) {
        // Accepted sockets inherit O_NONBLOCK on BSD/macOS from a nonblocking listener.
        // Restore blocking mode so set_read_timeout works and reads block for the body.
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut reader = BufReader::new(&stream);
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; content_length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return;
        };
        let n = parsed["input"].as_array().map(|arr| arr.len()).unwrap_or(0);
        if n == 0 {
            return;
        }

        let multi = n > 1;
        if multi {
            let cur = state.active_multi.fetch_add(1, Ordering::SeqCst) + 1;
            state.peak_multi.fetch_max(cur, Ordering::SeqCst);
        }
        std::thread::sleep(Duration::from_millis(state.delay_ms));
        if multi && state.hold_offline.load(Ordering::SeqCst) {
            {
                let mut count = state.held_signal.0.lock().unwrap();
                *count += 1;
                state.held_signal.1.notify_all();
            }
            // Hold the response open until the test explicitly releases it (2s guard
            // only prevents server hang if the test fails early).
            for _ in 0..400 {
                if state.release_held.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let data: Vec<serde_json::Value> = (0..n)
            .map(|i| serde_json::json!({ "index": i, "embedding": vec![0.1_f32; DIM] }))
            .collect();
        let response = serde_json::to_string(&serde_json::json!({ "data": data })).unwrap();
        let mut writer = stream;
        let _ = writer.set_nodelay(true);
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.len()
        );
        let _ = writer.write_all(header.as_bytes());
        let _ = writer.write_all(response.as_bytes());
        let _ = writer.flush();
        if multi {
            state.active_multi.fetch_sub(1, Ordering::SeqCst);
            state.held_done.store(true, Ordering::SeqCst);
        }
    }

    fn make_qos_embedder(url: &str) -> (OpenAiEmbedder, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = EmbeddingConfig {
            provider: "openai".into(),
            base_url: url.to_owned(),
            model: "qos-mock".into(),
            dim: DIM,
            batch_size: 16,
            max_input_chars: 1024,
            max_batch_chars: 24_000,
            timeout_ms: 5_000,
            allow_remote: true,
        };
        let embedder = OpenAiEmbedder::new(&config, dir.path()).unwrap();
        (embedder, dir)
    }

    #[test]
    fn single_slot_qos_serializes_offline_batches_and_online_bypasses() {
        let server = QosMockServer::start(40);
        let (embedder, _dir) = make_qos_embedder(&server.url);
        let qos = crate::qos::EmbedQos::new(1);
        let offline_batch: Vec<String> =
            (0..4).map(|i| format!("offline chunk item {i}")).collect();
        let embedder_ref = &embedder;
        let qos_ref = &qos;
        let offline_batch_ref = &offline_batch;

        // 1. Four concurrent multi-text batches with slots=1 -> at most 1 in flight.
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..4 {
                handles.push(
                    scope.spawn(move || {
                        embedder_ref.embed_batch_with_qos(offline_batch_ref, qos_ref)
                    }),
                );
            }
            for h in handles {
                let vectors = h.join().unwrap().expect("offline batch ok");
                assert_eq!(vectors.len(), offline_batch.len());
            }
        });
        assert_eq!(
            server.state.peak_multi.load(Ordering::SeqCst),
            1,
            "offline multi-text concurrency must be capped at 1 when slots=1"
        );
        assert_eq!(
            qos.offline_in_use(),
            0,
            "all offline permits released by RAII drop"
        );

        // 2. Park one offline batch on the server (holding the only offline slot of
        // `qos`) while other offline batches compete for it. All 3 online queries
        // must return to their callers BEFORE the server finishes that held batch.
        server.state.hold_offline.store(true, Ordering::SeqCst);
        server.state.release_held.store(false, Ordering::SeqCst);
        server.state.held_done.store(false, Ordering::SeqCst);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                let batch = offline_batch.clone();
                scope.spawn(move || embedder_ref.embed_batch_with_qos(&batch, qos_ref).unwrap());
            }
            // Deterministic barrier: one offline batch is now parked on the server.
            wait_for_held_count(&server, 1);
            assert_eq!(qos.offline_in_use(), 1);

            // Online queries report over mpsc with a generous 2s deadlock guard;
            // pass/fail is decided by causal completion order, never wall-clock ms.
            let (tx, rx) = std::sync::mpsc::channel();
            for i in 0..3 {
                let tx = tx.clone();
                scope.spawn(move || {
                    let res = embedder_ref.embed_one(&format!("distinct online query {i}"));
                    let _ = tx.send(res);
                });
            }
            drop(tx);
            for _ in 0..3 {
                let got = rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("online query must not block behind offline batches")
                    .expect("online query ok");
                assert_eq!(got.len(), DIM);
            }
            assert!(
                !server.state.held_done.load(Ordering::SeqCst)
                    && server.state.active_multi.load(Ordering::SeqCst) >= 1,
                "all 3 online queries must finish while the held offline batch is still unfinished on the server"
            );

            // Release offline gate and let all queued offline batches finish.
            server.state.release_held.store(true, Ordering::SeqCst);
            server.state.hold_offline.store(false, Ordering::SeqCst);
        });
        assert_eq!(qos.offline_in_use(), 0);
        assert_eq!(
            server.state.peak_multi.load(Ordering::SeqCst),
            1,
            "offline multi-text peak must stay at 1 across the whole test"
        );
    }

    fn wait_for_held_count(server: &QosMockServer, target: usize) {
        let mut count = server.state.held_signal.0.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while *count < target {
            let now = std::time::Instant::now();
            assert!(
                now < deadline,
                "expected {target} held offline batches on server, got {count}"
            );
            let (guard, _) = server
                .state
                .held_signal
                .1
                .wait_timeout(count, deadline - now)
                .unwrap();
            count = guard;
        }
    }

    #[test]
    fn two_slot_qos_allows_exactly_two_concurrent_offline_batches() {
        let server = QosMockServer::start(40);
        let (embedder, _dir) = make_qos_embedder(&server.url);
        let qos = crate::qos::EmbedQos::new(2);
        let offline_batch: Vec<String> = vec!["alpha".into(), "beta".into(), "gamma".into()];
        server.state.hold_offline.store(true, Ordering::SeqCst);
        let embedder_ref = &embedder;
        let qos_ref = &qos;

        std::thread::scope(|scope| {
            for _ in 0..4 {
                let batch = offline_batch.clone();
                scope.spawn(move || embedder_ref.embed_batch_with_qos(&batch, qos_ref).unwrap());
            }
            // Two batches hold the 2 permits and both park on the server gate;
            // the remaining 2 batches stay blocked on `qos`.
            wait_for_held_count(&server, 2);
            assert_eq!(qos.offline_in_use(), 2);
            assert_eq!(
                server.state.active_multi.load(Ordering::SeqCst),
                2,
                "exactly 2 offline batches must be concurrently active on server"
            );
            assert_eq!(server.state.peak_multi.load(Ordering::SeqCst), 2);

            server.state.release_held.store(true, Ordering::SeqCst);
            server.state.hold_offline.store(false, Ordering::SeqCst);
        });
        assert_eq!(qos.offline_in_use(), 0);
        assert_eq!(
            server.state.peak_multi.load(Ordering::SeqCst),
            2,
            "peak must stay at slots=2 after remaining batches run"
        );
    }
}
