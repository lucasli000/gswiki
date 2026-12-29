//! Settings API: model provider configuration managed from the web UI.
//!
//! Three constraints shape this module:
//!
//! 1. API keys never leave the process. Reads return a mask, writes accept a key
//!    but store it in `secrets.toml` (0600), never in `config.toml`.
//! 2. Nothing is applied until the operator asks. `PUT` persists; `apply` swaps
//!    the live registry. That separation is what makes "test connection then
//!    save" possible.
//! 3. A model change that invalidates stored vectors says so loudly. Silently
//!    degrading semantic search is the failure this whole layer exists to avoid.

use crate::http::HttpService;
use axum::{extract::State, http::StatusCode, response::Json, Json as JsonBody};
use serde::Deserialize;
use serde_json::{json, Value};

type ApiResult<T> = std::result::Result<T, (StatusCode, Json<Value>)>;

fn fail(status: StatusCode, message: impl ToString) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": message.to_string()})))
}

fn bad_request(error: impl ToString) -> (StatusCode, Json<Value>) {
    fail(StatusCode::BAD_REQUEST, error)
}

/// Read the current configuration and per-role status.
///
/// Keys are reported as a mask with a `configured` flag so the UI can show
/// "set / not set" without ever receiving the secret.
pub async fn get_settings(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let registry = service.models();
    let root = service.root();
    let config = registry.config.clone();
    let vector_state = crate::engine_state::vector_state(&service, &registry);
    let config_path = gswiki_engine::model::config_path(&root)
        .display()
        .to_string();
    Ok(Json(json!({
        "config_path": config_path,
        "config": {
            "version": config.version,
            "embedding": {
                "provider": config.embedding.provider,
                "base_url": config.embedding.base_url,
                "model": config.embedding.model,
                "dim": config.embedding.dim,
                "batch_size": config.embedding.batch_size,
                "timeout_ms": config.embedding.timeout_ms,
                "allow_remote": config.embedding.allow_remote,
                "api_key": mask_for(&root, "embedding"),
            },
            "rerank": {
                "provider": config.rerank.provider,
                "base_url": config.rerank.base_url,
                "model": config.rerank.model,
                "top_n": config.rerank.top_n,
                "timeout_ms": config.rerank.timeout_ms,
                "allow_remote": config.rerank.allow_remote,
                "api_key": mask_for(&root, "rerank"),
            },
            "llm": {
                "provider": config.llm.provider,
                "base_url": config.llm.base_url,
                "model": config.llm.model,
                "max_output_tokens": config.llm.max_output_tokens,
                "timeout_ms": config.llm.timeout_ms,
                "allow_remote": config.llm.allow_remote,
                "api_key": mask_for(&root, "llm"),
            },
        },
        "status": registry.status,
        "warnings": registry.warnings,
        "vectors": vector_state,
    })))
}

fn mask_for(root: &std::path::Path, role: &str) -> Value {
    match gswiki_engine::model::secret_for(root, role) {
        Some(key) => json!({"configured": true, "mask": gswiki_engine::model::mask_key(&key)}),
        None => json!({"configured": false, "mask": null}),
    }
}

#[derive(Debug, Deserialize)]
pub struct RolePayload {
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub dim: Option<usize>,
    pub batch_size: Option<usize>,
    pub top_n: Option<usize>,
    pub max_output_tokens: Option<u32>,
    pub timeout_ms: Option<u64>,
    pub allow_remote: Option<bool>,
    /// New key. Omit to keep the stored one, send empty string to clear it.
    pub api_key: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SettingsPayload {
    pub embedding: Option<RolePayload>,
    pub rerank: Option<RolePayload>,
    pub llm: Option<RolePayload>,
    /// Persist and swap providers immediately. When false the change is only
    /// written to disk and takes effect on next apply/restart.
    #[serde(default)]
    pub apply: bool,
}

/// Persist configuration. Validates first, so a malformed payload never reaches
/// disk; the old config stays intact on failure.
pub async fn put_settings(
    State(service): State<HttpService>,
    JsonBody(payload): JsonBody<SettingsPayload>,
) -> ApiResult<Json<Value>> {
    let root = service.root();
    let mut config = gswiki_engine::model::load_config(&root).map_err(bad_request)?;

    if let Some(embedding) = &payload.embedding {
        apply_role(&mut config.embedding, embedding);
    }
    if let Some(rerank) = &payload.rerank {
        apply_role(&mut config.rerank, rerank);
    }
    if let Some(llm) = &payload.llm {
        apply_role(&mut config.llm, llm);
    }

    gswiki_engine::model::validate_config(&config).map_err(bad_request)?;
    gswiki_engine::model::save_config(&root, &config).map_err(bad_request)?;

    if let Some(embedding) = &payload.embedding {
        persist_key(&root, "embedding", embedding.api_key.as_deref())?;
    }
    if let Some(rerank) = &payload.rerank {
        persist_key(&root, "rerank", rerank.api_key.as_deref())?;
    }
    if let Some(llm) = &payload.llm {
        persist_key(&root, "llm", llm.api_key.as_deref())?;
    }

    // A changed embedding model invalidates every stored vector: mixing two
    // models' embeddings produces meaningless similarity.
    let identity_changed = {
        let current = service.models();
        current.config.embedding.model != config.embedding.model
            || current.config.embedding.dim != config.embedding.dim
            || current.config.embedding.provider != config.embedding.provider
    };

    if payload.apply {
        service.reload_models().map_err(bad_request)?;
        if identity_changed {
            service.mark_vectors_stale().map_err(bad_request)?;
        }
    }

    Ok(Json(json!({
        "saved": true,
        "applied": payload.apply,
        "embedding_identity_changed": identity_changed,
        "note": if identity_changed && payload.apply {
            "embedding identity changed: semantic search is disabled until vectors are rebuilt"
        } else {
            ""
        }
    })))
}

fn apply_role<T: RoleConfig>(config: &mut T, payload: &RolePayload) {
    config.apply(payload);
}

trait RoleConfig {
    fn apply(&mut self, payload: &RolePayload);
}

impl RoleConfig for gswiki_engine::model::EmbeddingConfig {
    fn apply(&mut self, payload: &RolePayload) {
        if let Some(value) = &payload.provider {
            self.provider = value.clone();
        }
        if let Some(value) = &payload.base_url {
            self.base_url = value.clone();
        }
        if let Some(value) = &payload.model {
            self.model = value.clone();
        }
        if let Some(value) = payload.dim {
            self.dim = value;
        }
        if let Some(value) = payload.batch_size {
            self.batch_size = value;
        }
        if let Some(value) = payload.timeout_ms {
            self.timeout_ms = value;
        }
        if let Some(value) = payload.allow_remote {
            self.allow_remote = value;
        }
    }
}

impl RoleConfig for gswiki_engine::model::RerankConfig {
    fn apply(&mut self, payload: &RolePayload) {
        if let Some(value) = &payload.provider {
            self.provider = value.clone();
        }
        if let Some(value) = &payload.base_url {
            self.base_url = value.clone();
        }
        if let Some(value) = &payload.model {
            self.model = value.clone();
        }
        if let Some(value) = payload.top_n {
            self.top_n = value;
        }
        if let Some(value) = payload.timeout_ms {
            self.timeout_ms = value;
        }
        if let Some(value) = payload.allow_remote {
            self.allow_remote = value;
        }
    }
}

impl RoleConfig for gswiki_engine::model::ChatConfig {
    fn apply(&mut self, payload: &RolePayload) {
        if let Some(value) = &payload.provider {
            self.provider = value.clone();
        }
        if let Some(value) = &payload.base_url {
            self.base_url = value.clone();
        }
        if let Some(value) = &payload.model {
            self.model = value.clone();
        }
        if let Some(value) = payload.max_output_tokens {
            self.max_output_tokens = value;
        }
        if let Some(value) = payload.timeout_ms {
            self.timeout_ms = value;
        }
        if let Some(value) = payload.allow_remote {
            self.allow_remote = value;
        }
    }
}

fn persist_key(root: &std::path::Path, role: &str, api_key: Option<&str>) -> ApiResult<()> {
    let Some(key) = api_key else {
        return Ok(());
    };
    gswiki_engine::model::set_secret(root, role, Some(key)).map_err(bad_request)
}

#[derive(Debug, Deserialize)]
pub struct ProbePayload {
    pub role: String,
}

/// Probe one role with a real request.
///
/// A TCP check would pass while the model name is wrong, so this issues the
/// smallest real call the provider supports and reports what came back.
pub async fn probe(
    State(service): State<HttpService>,
    JsonBody(payload): JsonBody<ProbePayload>,
) -> ApiResult<Json<Value>> {
    let role = match payload.role.as_str() {
        "embedding" => gswiki_engine::model::Role::Embedding,
        "rerank" => gswiki_engine::model::Role::Rerank,
        "llm" => gswiki_engine::model::Role::Llm,
        other => return Err(bad_request(format!("unknown role {other}"))),
    };
    let registry = service.models();
    let started = std::time::Instant::now();
    match registry.probe(role) {
        Ok(state) => Ok(Json(json!({
            "role": role.as_str(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "state": state,
            "hint": match &state {
                gswiki_engine::model::ProviderState::Ready { .. } => "连接正常",
                gswiki_engine::model::ProviderState::Disabled => "该角色未配置",
                gswiki_engine::model::ProviderState::Unverified { .. } => "尚未验证",
                gswiki_engine::model::ProviderState::Failed { stage, .. } => stage.hint(),
            },
        }))),
        Err(error) => Ok(Json(json!({
            "role": role.as_str(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "state": {"state": "failed", "stage": "bad_response", "message": error.to_string(), "at": chrono::Utc::now()},
            "hint": "请求失败，检查端点地址、模型名与 API Key",
        }))),
    }
}

/// Rebuild the vector index from the configured provider.
///
/// Runs synchronously here because it is a maintenance operation triggered by an
/// operator; a large index takes minutes and the caller sees a progress-free
/// wait. Job-ified rebuilds are a follow-up.
pub async fn rebuild_vectors(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let registry = service.models();
    let Some(embedder) = registry.embedder.clone() else {
        return Err(bad_request("no embedding provider configured"));
    };
    let started = std::time::Instant::now();
    let inserted = service
        .write(move |store| {
            gswiki_engine::SearchService::new(store)
                .refresh_vectors_with(embedder.as_ref())
                .map_err(bad_request)
        })
        .await?;
    let vectors = crate::engine_state::vector_state(&service, &registry);
    Ok(Json(json!({
        "refreshed": inserted,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "vectors": vectors
    })))
}

#[derive(Debug, Deserialize)]
pub struct AdoptPayload {
    /// Explicit confirmation that the stored vectors were produced by the
    /// currently configured model. Required because provenance cannot be
    /// verified retroactively for vectors written before identity tracking.
    pub confirm: bool,
}

/// Claim ownership of already-stored vectors for the configured provider.
///
/// Indexes built before provider tracking existed have no recorded identity, so
/// they read as `stale`. Re-embedding the whole corpus takes hours on a CPU
/// endpoint; when the model and dimension provably match, the operator can
/// confirm the provenance instead of paying that cost.
pub async fn adopt_vectors(
    State(service): State<HttpService>,
    JsonBody(payload): JsonBody<AdoptPayload>,
) -> ApiResult<Json<Value>> {
    if !payload.confirm {
        return Err(bad_request(
            "adopting vectors requires confirm=true: it records the current provider as their source",
        ));
    }
    let registry = service.models();
    let Some(embedder) = registry.embedder.clone() else {
        return Err(bad_request("no embedding provider configured"));
    };
    service
        .write(move |store| {
            gswiki_engine::vector::record_index_identity(store, embedder.model(), embedder.dim(), 0)
                .map_err(bad_request)
        })
        .await?;
    let registry = service.models();
    Ok(Json(json!({
        "adopted": true,
        "vectors": crate::engine_state::vector_state(&service, &registry),
    })))
}

/// Apply the on-disk configuration to the live registry.
pub async fn apply_settings(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let previous = service.models();
    let identity_changed = {
        let root = service.root();
        let config = gswiki_engine::model::load_config(&root).map_err(bad_request)?;
        previous.config.embedding.model != config.embedding.model
            || previous.config.embedding.dim != config.embedding.dim
            || previous.config.embedding.provider != config.embedding.provider
    };
    service.reload_models().map_err(bad_request)?;
    if identity_changed {
        service.mark_vectors_stale().map_err(bad_request)?;
    }
    let registry = service.models();
    Ok(Json(json!({
        "applied": true,
        "embedding_identity_changed": identity_changed,
        "status": registry.status,
        "warnings": registry.warnings,
        "vectors": crate::engine_state::vector_state(&service, &registry),
    })))
}

/// Force the vector index back to `empty` so the next rebuild starts clean.
pub async fn clear_vectors(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .write(|store| {
            store
                .connection()
                .execute("DELETE FROM canonical_search_vector", [])
                .map_err(bad_request)?;
            gswiki_engine::vector::mark_stale(store).map_err(bad_request)?;
            Ok::<(), (StatusCode, Json<Value>)>(())
        })
        .await?;
    let registry = service.models();
    Ok(Json(json!({
        "cleared": true,
        "vectors": crate::engine_state::vector_state(&service, &registry)
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    struct SettingsServer {
        base_url: String,
        owner_token: String,
        _directory: tempfile::TempDir,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for SettingsServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_settings_models_returns_config_path_without_leaking_api_keys() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let owner_token = service.owner_token().unwrap().to_owned();
        let root = service.root();
        let canary = "sk-settings-canary-9876543210";
        for role in ["embedding", "rerank", "llm"] {
            gswiki_engine::model::set_secret(&root, role, Some(canary)).unwrap();
        }
        let expected_config_path = gswiki_engine::model::config_path(&root)
            .display()
            .to_string();

        // `HttpService::router` 是 `http` 模块私有方法；此处按相同路径与生产 `authorize` 中间件挂载真实 handler。
        let app: axum::Router = axum::Router::new()
            .route("/api/v1/settings/models", axum::routing::get(get_settings))
            .with_state(service.clone())
            .layer(axum::middleware::from_fn_with_state(
                service.clone(),
                crate::security::authorize,
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        let server = SettingsServer {
            base_url: format!("http://{addr}"),
            owner_token,
            _directory: directory,
            handle,
        };

        let resp = reqwest::Client::new()
            .get(format!("{}/api/v1/settings/models", server.base_url))
            .bearer_auth(&server.owner_token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let raw = resp.text().await.unwrap();
        assert!(
            !raw.contains(canary),
            "plaintext api_key must never appear in settings response"
        );
        let body: Value = serde_json::from_str(&raw).unwrap();

        let config_path = body["config_path"]
            .as_str()
            .expect("config_path must be a string");
        assert!(!config_path.is_empty());
        assert!(
            config_path.ends_with("config.toml"),
            "unexpected config_path: {config_path}"
        );
        assert_eq!(config_path, expected_config_path);

        for role in ["embedding", "rerank", "llm"] {
            let api_key = body["config"][role]["api_key"]
                .as_object()
                .unwrap_or_else(|| panic!("{role}.api_key must be an object: {body}"));
            assert_eq!(
                api_key.len(),
                2,
                "{role}.api_key must only have configured and mask: {api_key:?}"
            );
            assert!(api_key.get("configured").and_then(Value::as_bool).is_some());
            assert!(api_key.contains_key("mask"));
        }
    }
}
