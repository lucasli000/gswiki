//! 检索评测端点。

use super::*;

/// Seed the frozen evaluation set. The HTTP surface never forces a reseed: replacing the
/// frozen set is a deliberate CLI decision, not a routine endpoint call.
pub(super) async fn eval_seed(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let report = service
        .write(|store| gswiki_engine::eval::seed(store, 200, false).map_err(search_error))
        .await?;
    Ok(Json(json!({
        "seeded": report.frozen,
        "report": report,
        "split": gswiki_engine::eval::FROZEN_SPLIT
    })))
}

#[derive(Debug, Deserialize)]
pub(super) struct EvalRunRequest {
    split: Option<String>,
    limit: Option<u32>,
}

pub(super) async fn eval_run(
    State(service): State<HttpService>,
    Json(request): Json<EvalRunRequest>,
) -> ApiResult<Json<Value>> {
    let registry = service.models();
    let embedder = registry.embedder.clone();
    let split = request
        .split
        .unwrap_or_else(|| gswiki_engine::eval::FROZEN_SPLIT.into());
    let limit = request.limit.unwrap_or(200);
    let metrics = service
        .write(move |store| {
            let channel = gswiki_engine::eval::channel_name(store, embedder.is_some());
            let ranker = gswiki_engine::Ranker::from_env();
            let variant = format!("{channel}-{}", ranker.as_str());
            gswiki_engine::eval::run_evaluation(
                store,
                embedder.as_ref().map(|value| value.as_ref()),
                &variant,
                &split,
                limit,
            )
            .map_err(search_error)
        })
        .await?;
    Ok(Json(serde_json::to_value(metrics).map_err(internal)?))
}

pub(super) async fn eval_queries(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            let queries = gswiki_engine::eval::queries(store, None).map_err(search_error)?;
            Ok(Json(json!({"count": queries.len(), "queries": queries})))
        })
        .await
}

pub(super) async fn eval_runs(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            let runs = gswiki_engine::eval::eval_runs(store, 30).map_err(search_error)?;
            Ok(Json(json!({"count": runs.len(), "runs": runs})))
        })
        .await
}
