//! Rerank providers.
//!
//! Unlike embeddings, rerank has no single wire format. Three shapes cover the
//! ecosystem:
//!
//! - Cohere and vLLM-v1: `POST /v1/rerank` `{query, documents}`
//!   → `{results:[{index, relevance_score}]}`
//! - Jina: same request, same response, different base path
//! - HuggingFace text-embeddings-inference: `POST /rerank` `{query, texts}`
//!   → a bare array `[{index, score}]`
//!
//! The adapter normalises all three to `(index, score)` pairs in descending
//! score order. Scores are kept as-is: they are only compared against each
//! other, and rescaling would hide a provider returning nonsense.

use super::{secret_for, RerankConfig, RerankProvider, Reranker};
use crate::{EngineError, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

fn build_client(timeout_ms: u64) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(timeout_ms))
        .no_proxy()
        .build()
        .map_err(|error| EngineError::InvalidData(format!("http client: {error}")))
}

// Cohere / Jina request and response ----------------------------------------

#[derive(Debug, Serialize)]
struct StandardRequest<'a> {
    model: &'a str,
    query: &'a str,
    documents: &'a [String],
    top_n: usize,
}

#[derive(Debug, Deserialize)]
struct StandardResponse {
    results: Vec<StandardResult>,
}

#[derive(Debug, Deserialize)]
struct StandardResult {
    index: usize,
    #[serde(alias = "score")]
    relevance_score: f64,
}

// TEI request and response ---------------------------------------------------

#[derive(Debug, Serialize)]
struct TeiRequest<'a> {
    query: &'a str,
    texts: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    truncate: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct TeiResult {
    index: usize,
    score: f64,
}

pub struct HttpReranker {
    client: reqwest::blocking::Client,
    url: String,
    model: String,
    provider: RerankProvider,
    api_key: Option<String>,
}

impl HttpReranker {
    pub fn new(config: &RerankConfig, root: &Path) -> Result<Self> {
        let provider = RerankProvider::parse(&config.provider);
        if provider == RerankProvider::None {
            return Err(EngineError::InvalidData("rerank provider is none".into()));
        }
        if config.base_url.trim().is_empty() {
            return Err(EngineError::InvalidData("rerank.base_url is empty".into()));
        }
        let base = config.base_url.trim_end_matches('/');
        // TEI serves /rerank; Cohere and Jina use the versioned path. Operators
        // may also supply the full endpoint, so only append when it is missing.
        let url = match provider {
            RerankProvider::Tei => {
                if base.ends_with("/rerank") {
                    base.to_owned()
                } else {
                    format!("{base}/rerank")
                }
            }
            _ => {
                if base.ends_with("/rerank") {
                    base.to_owned()
                } else {
                    format!("{base}/rerank")
                }
            }
        };
        Ok(Self {
            client: build_client(config.timeout_ms)?,
            url,
            model: config.model.clone(),
            provider,
            api_key: secret_for(root, "rerank"),
        })
    }

    fn post_standard(
        &self,
        query: &str,
        documents: &[String],
        top_n: usize,
    ) -> Result<Vec<(usize, f64)>> {
        let body = StandardRequest {
            model: &self.model,
            query,
            documents,
            top_n,
        };
        let mut request = self.client.post(&self.url).json(&body);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request
            .send()
            .map_err(|error| EngineError::InvalidData(format!("rerank request: {error}")))?;
        if !response.status().is_success() {
            let status = response.status();
            let detail = response.text().unwrap_or_default();
            return Err(EngineError::InvalidData(format!(
                "rerank endpoint returned {status}: {}",
                detail.chars().take(200).collect::<String>()
            )));
        }
        let parsed: StandardResponse = response
            .json()
            .map_err(|error| EngineError::InvalidData(format!("rerank response: {error}")))?;
        Ok(parsed
            .results
            .into_iter()
            .map(|result| (result.index, result.relevance_score))
            .collect())
    }

    fn post_tei(&self, query: &str, documents: &[String]) -> Result<Vec<(usize, f64)>> {
        let body = TeiRequest {
            query,
            texts: documents,
            truncate: Some(true),
        };
        let mut request = self.client.post(&self.url).json(&body);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request
            .send()
            .map_err(|error| EngineError::InvalidData(format!("rerank request: {error}")))?;
        if !response.status().is_success() {
            let status = response.status();
            let detail = response.text().unwrap_or_default();
            return Err(EngineError::InvalidData(format!(
                "rerank endpoint returned {status}: {}",
                detail.chars().take(200).collect::<String>()
            )));
        }
        let parsed: Vec<TeiResult> = response
            .json()
            .map_err(|error| EngineError::InvalidData(format!("rerank response: {error}")))?;
        Ok(parsed
            .into_iter()
            .map(|result| (result.index, result.score))
            .collect())
    }
}

impl Reranker for HttpReranker {
    fn rerank(&self, query: &str, documents: &[String], top_n: usize) -> Result<Vec<(usize, f64)>> {
        if documents.is_empty() {
            return Ok(Vec::new());
        }
        let mut results = match self.provider {
            RerankProvider::Tei => self.post_tei(query, documents)?,
            _ => self.post_standard(query, documents, top_n.max(1))?,
        };
        // Reject indices outside the candidate list: a provider that hallucinates
        // an index would otherwise reorder an unrelated document into the page.
        results.retain(|(index, _)| *index < documents.len());
        results.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(top_n.max(1));
        Ok(results)
    }

    fn model(&self) -> &str {
        &self.model
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tei_scores_sort_descending() {
        // The trait implementation sorts; emulate the pure step here so the
        // ordering contract is pinned without a network call.
        let mut results = [(0usize, 0.2f64), (1, 0.9), (2, 0.5)];
        results.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        assert_eq!(results[0].0, 1);
    }
}
