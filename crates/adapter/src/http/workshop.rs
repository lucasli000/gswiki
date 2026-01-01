//! Workshop 提案端点：挖掘、提交、应用、拒绝与评测。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct WorkshopMineRequest {
    query: String,
    limit: Option<u32>,
    evaluation_mode: Option<bool>,
}

pub(super) async fn workshop_mine(
    State(service): State<HttpService>,
    Json(request): Json<WorkshopMineRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let context = WorkshopService::new(store)
                .mine(
                    &request.query,
                    request.limit.unwrap_or(12),
                    request.evaluation_mode.unwrap_or(false),
                )
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&context).map_err(internal)?))
        })
        .await
}

pub(super) async fn workshop_propose(
    State(service): State<HttpService>,
    Json(request): Json<ProposalBatchInput>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let outcome = WorkshopService::new(store)
                .propose(request)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&outcome).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkshopListQuery {
    status: Option<ProposalStatus>,
    kind: Option<WorkshopKind>,
    limit: Option<u32>,
    include_test: Option<bool>,
}

pub(super) async fn workshop_list(
    State(service): State<HttpService>,
    Query(query): Query<WorkshopListQuery>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let service = WorkshopService::new(store);
            let items = service
                .list(query.status, query.kind, query.limit.unwrap_or(50))
                .map_err(search_error)?;
            let evaluations = service
                .evaluations(query.include_test.unwrap_or(false))
                .map_err(search_error)?;
            Ok(Json(json!({"items": items, "evaluations": evaluations})))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkshopApplyRequest {
    confirmed: bool,
}

pub(super) async fn workshop_apply(
    State(service): State<HttpService>,
    AxumPath(proposal_id): AxumPath<String>,
    Json(request): Json<WorkshopApplyRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let record = WorkshopService::new(store)
                .apply(&proposal_id, request.confirmed)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&record).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkshopRejectRequest {
    reason: String,
}

pub(super) async fn workshop_reject(
    State(service): State<HttpService>,
    AxumPath(proposal_id): AxumPath<String>,
    Json(request): Json<WorkshopRejectRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let record = WorkshopService::new(store)
                .reject(&proposal_id, &request.reason)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&record).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct EvaluationQuery {
    include_test: Option<bool>,
}

pub(super) async fn workshop_evaluations(
    State(service): State<HttpService>,
    Query(query): Query<EvaluationQuery>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let evaluations = WorkshopService::new(store)
                .evaluations(query.include_test.unwrap_or(false))
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&evaluations).map_err(internal)?))
        })
        .await
}

pub(super) async fn summary_draft(
    State(service): State<HttpService>,
    AxumPath(knowledge_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let knowledge_id = KnowledgeId::from_value(&knowledge_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let draft = WorkshopService::new(store)
                .summary_draft(&knowledge_id)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&draft).map_err(internal)?))
        })
        .await
}
