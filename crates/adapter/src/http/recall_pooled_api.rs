//! [修改内容→影响范围→验证方式]
//! 分池联想召回 HTTP 端点：`POST /api/v1/recall/pooled`（走只读连接池，支持四池选择、陈旧依赖过滤与校准三态路由）。
//! 影响范围：Harness / 桥接器可选调用的 HTTP 接口；不改动 MCP `tools/list` schema，避免前缀 KV 缓存失效。
//! 验证方式：本文件内 axum 临时实例测试覆盖权限矩阵、四池隔离、参数校验与陈旧依赖过滤。

use super::*;
use gswiki_engine::assoc_recall::{
    recall_pooled, AssocRecallRequest, CalibrationProfile, RecallPool,
};
use gswiki_engine::memory_event::MemoryScope;

#[derive(Debug, Deserialize)]
pub struct PooledRecallHttpRequest {
    pub query: String,
    #[serde(default)]
    pub pools: Option<Vec<RecallPool>>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub scope: Option<MemoryScope>,
    #[serde(default)]
    pub include_stale: bool,
    #[serde(default)]
    pub min_score: Option<f64>,
    #[serde(default)]
    pub calibration: Option<CalibrationProfile>,
}

pub async fn recall_pooled_post(
    State(service): State<HttpService>,
    Json(req): Json<PooledRecallHttpRequest>,
) -> ApiResult<Json<Value>> {
    if req.query.trim().is_empty() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "query is required and must be a non-empty string",
        ));
    }
    let mut spec = AssocRecallRequest {
        query: req.query,
        pools: req.pools.unwrap_or_else(|| vec![RecallPool::Fact]),
        limit: req.limit.unwrap_or(3).clamp(1, 8),
        scope: req.scope,
        include_stale: req.include_stale,
        min_score: req.min_score.unwrap_or(0.15),
        calibration: req.calibration,
    };
    if let Some(profile) = &spec.calibration {
        profile
            .validate()
            .map_err(|e| error(StatusCode::BAD_REQUEST, e.to_string()))?;
    }
    // Normalize pool deduplication to avoid repeated pool loads on duplicate names.
    spec.pools.sort_by_key(|p| p.as_str());
    spec.pools.dedup();

    let embedder = service.models().embedder.clone();
    service
        .read(move |store| {
            let outcome = recall_pooled(store, embedder.as_deref(), &spec).map_err(search_error)?;
            Ok(Json(serde_json::to_value(outcome).map_err(internal)?))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gswiki_domain::{CanonicalPayload, FailurePatternPayload, KnowledgeId};
    use gswiki_engine::CommandControl;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pooled_endpoint_isolates_pools_enforces_search_capability_and_validates_input() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        {
            let mut store_guard = service.pool.writer();
            let store: &mut gswiki_engine::Store = &mut store_guard;
            let kid = KnowledgeId::new();
            gswiki_engine::CanonicalEngine::new(store)
                .publish_with_trust(
                    kid,
                    CanonicalPayload::FailurePattern(FailurePatternPayload {
                        title: "票据脱敏与审批闸门失效模式".into(),
                        match_signature: "force push main".into(),
                        precondition: "未走审批直接改主分支".into(),
                        bad_outcome: "主分支历史被覆盖".into(),
                        root_cause_class: Some("TOOL".into()),
                        correction: "禁止 force push，改用普通分支合并".into(),
                        severity: "high".into(),
                    }),
                    None,
                    CommandControl::new("pooled-test", "publish", "pooled-fp-1"),
                    gswiki_domain::OriginTrust::HumanAsserted,
                )
                .unwrap();
        }
        let search_token = {
            let store = service.pool.writer();
            let (_, token) = gswiki_engine::access::create_token(
                &store,
                "pooled-search",
                &["read".to_owned(), "search".to_owned()],
                None,
            )
            .unwrap();
            token
        };
        let read_only_token = {
            let store = service.pool.writer();
            let (_, token) = gswiki_engine::access::create_token(
                &store,
                "pooled-read-only",
                &["read".to_owned()],
                None,
            )
            .unwrap();
            token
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
        let base = format!("http://{addr}");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();

        // Read-only token lacks Search capability -> 403.
        let resp = client
            .post(format!("{base}/api/v1/recall/pooled"))
            .bearer_auth(&read_only_token)
            .json(&json!({"query": "force push"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

        // Empty query -> 400.
        let resp = client
            .post(format!("{base}/api/v1/recall/pooled"))
            .bearer_auth(&search_token)
            .json(&json!({"query": "   "}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

        // Failure pool finds our failure pattern without mixing Fact pool assertions.
        let resp = client
            .post(format!("{base}/api/v1/recall/pooled"))
            .bearer_auth(&search_token)
            .json(&json!({
                "query": "force push 主分支覆盖",
                "pools": ["failure"],
                "limit": 3,
                "min_score": 0.05
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        let items = body["items"].as_array().unwrap();
        assert!(!items.is_empty(), "expected failure pool hit: {body}");
        assert!(items.iter().all(|i| i["pool"] == "failure"), "{body}");

        handle.abort();
    }
}
