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
use std::path::Path;
use std::time::Duration;

/// Fallback cap when the configured limit is unusable. Real deployments set this
/// through `embedding.max_input_chars`; the default is chosen to stay well
/// inside a local server's context window.
const DEFAULT_MAX_INPUT_CHARS: usize = 1024;

/// How many times a transient failure is retried before reporting it.
const MAX_RETRIES: u32 = 4;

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

pub struct OpenAiEmbedder {
    client: reqwest::blocking::Client,
    url: String,
    model: String,
    dim: usize,
    batch_size: usize,
    max_input_chars: usize,
    max_batch_chars: usize,
    api_key: Option<String>,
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
        })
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
        let payload: Vec<String> = texts
            .iter()
            .map(|text| {
                if text.chars().count() > self.max_input_chars {
                    text.chars().take(self.max_input_chars).collect()
                } else {
                    text.clone()
                }
            })
            .collect();
        let body = EmbedRequest {
            model: &self.model,
            input: &payload,
            encoding_format: None,
        };

        let mut last_error = None;
        for attempt in 0..=MAX_RETRIES {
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
                            "embedding service returned {status}: {}",
                            detail.chars().take(200).collect::<String>()
                        )));
                        // 4xx other than 429 will not succeed on retry.
                        if !retryable(status) {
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
        let mut out = Vec::with_capacity(texts.len());
        let mut current: Vec<String> = Vec::new();
        let mut current_chars = 0usize;
        for text in texts {
            let chars = text.chars().count().min(self.max_input_chars);
            if !current.is_empty()
                && (current.len() >= self.batch_size
                    || current_chars + chars > self.max_batch_chars)
            {
                out.extend(self.embed_adaptive(&current)?);
                current.clear();
                current_chars = 0;
            }
            current_chars += chars;
            current.push(text.clone());
        }
        if !current.is_empty() {
            out.extend(self.embed_adaptive(&current)?);
        }
        Ok(out)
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
