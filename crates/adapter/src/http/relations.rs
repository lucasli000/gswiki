//! 关系、域、完整性与维度端点。

use super::*;

pub(super) async fn relation_report(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            Ok(Json(json!({
                "report": gswiki_engine::relation::relation_report(store).map_err(search_error)?,
                "dimensions": gswiki_engine::relation::predicate_catalogue(store)
                    .map_err(search_error)?,
                "domains": gswiki_engine::domain::domain_report(store).map_err(search_error)?,
                "integrity": gswiki_engine::integrity::report(store).map_err(search_error)?,
            })))
        })
        .await
}

pub(super) async fn predicate_catalogue(
    State(service): State<HttpService>,
) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            Ok(Json(
                serde_json::to_value(
                    gswiki_engine::relation::predicate_catalogue(store).map_err(search_error)?,
                )
                .map_err(internal)?,
            ))
        })
        .await
}

pub(super) async fn relation_dimensions(
    State(service): State<HttpService>,
    AxumPath(relation_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let dimension = gswiki_engine::relation::dimensions_for(store, &relation_id)
                .map_err(search_error)?;
            Ok(Json(match dimension {
                Some(dimension) => serde_json::to_value(dimension).map_err(internal)?,
                None => json!({"error": "relation has no derived dimensions"}),
            }))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct ChainQuery {
    from: String,
    depth: Option<u32>,
    /// Comma-separated families.
    families: Option<String>,
    min_confidence: Option<f64>,
    limit: Option<usize>,
}

pub(super) async fn relation_chain(
    State(service): State<HttpService>,
    Query(query): Query<ChainQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let families: Vec<gswiki_engine::relation::RelationFamily> = query
                .families
                .as_deref()
                .unwrap_or("")
                .split(',')
                .filter(|value| !value.trim().is_empty())
                .filter_map(|value| gswiki_engine::relation::RelationFamily::parse(value.trim()))
                .collect();
            let result = gswiki_engine::relation::chain(
                store,
                &query.from,
                query.depth.unwrap_or(3),
                if families.is_empty() {
                    None
                } else {
                    Some(&families)
                },
                query.min_confidence.unwrap_or(0.25),
                query.limit.unwrap_or(20),
            )
            .map_err(search_error)?;
            Ok(Json(serde_json::to_value(result).map_err(internal)?))
        })
        .await
}

pub(super) async fn relation_derive(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let report = service
        .write(|store| {
            let rebuilt =
                gswiki_engine::relation::rebuild_dimensions(store).map_err(search_error)?;
            Ok(json!({
                "rebuilt": rebuilt,
                "report": gswiki_engine::relation::relation_report(store).map_err(search_error)?
            }))
        })
        .await?;
    Ok(Json(report))
}

pub(super) async fn domain_list(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            Ok(Json(
                serde_json::to_value(
                    gswiki_engine::domain::domain_report(store).map_err(search_error)?,
                )
                .map_err(internal)?,
            ))
        })
        .await
}

pub(super) async fn domain_derive(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let report = service
        .write(|store| {
            let report = gswiki_engine::domain::rebuild_domains(store).map_err(search_error)?;
            serde_json::to_value(report).map_err(internal)
        })
        .await?;
    Ok(Json(report))
}

pub(super) async fn integrity_report(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            Ok(Json(
                gswiki_engine::integrity::report(store).map_err(search_error)?,
            ))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct ConflictQuery {
    limit: Option<u32>,
}

pub(super) async fn integrity_conflicts(
    State(service): State<HttpService>,
    Query(query): Query<ConflictQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let items = gswiki_engine::integrity::conflicts(store, query.limit.unwrap_or(50))
                .map_err(search_error)?;
            Ok(Json(json!({"count": items.len(), "items": items})))
        })
        .await
}

pub(super) async fn integrity_get(
    State(service): State<HttpService>,
    AxumPath(knowledge_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let integrity = gswiki_engine::integrity::integrity_for(store, &knowledge_id)
                .map_err(search_error)?;
            let domains =
                gswiki_engine::domain::domain_of(store, &knowledge_id).map_err(search_error)?;
            Ok(Json(json!({
                "integrity": integrity,
                "domains": domains
            })))
        })
        .await
}

pub(super) async fn integrity_rebuild(
    State(service): State<HttpService>,
) -> ApiResult<Json<Value>> {
    let report = service
        .write(|store| {
            let rebuilt = gswiki_engine::integrity::rebuild(store).map_err(search_error)?;
            serde_json::to_value(rebuilt).map_err(internal)
        })
        .await?;
    Ok(Json(report))
}

pub(super) async fn dimensions_get(
    State(service): State<HttpService>,
    AxumPath(knowledge_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let knowledge_id = KnowledgeId::from_value(&knowledge_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let values = DimensionService::new(store)
                .for_knowledge(&knowledge_id)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&values).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct DimensionPostRequest {
    relation_id: String,
    subject_id: String,
    dimension: String,
    target: gswiki_domain::ParticipantTarget,
    distribution: Option<gswiki_domain::SemanticDistribution>,
    valid: Option<gswiki_domain::ValidInterval>,
    reason: String,
    idempotency_key: String,
}

pub(super) async fn dimensions_post(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<DimensionPostRequest>,
) -> ApiResult<Json<Value>> {
    let actor = principal.actor();
    service
        .write(move |store| {
            let store = &mut *store;
            let relation_id = KnowledgeId::from_value(&request.relation_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let subject_id = KnowledgeId::from_value(&request.subject_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let dimension = DimensionKey::new(request.dimension)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let control = CommandControl::new(&actor, &request.reason, &request.idempotency_key);
            let receipt = attach_dimension(
                store,
                DimensionInput {
                    relation_id,
                    subject_id,
                    dimension,
                    target: request.target,
                    distribution: request.distribution,
                    valid: request
                        .valid
                        .unwrap_or_else(gswiki_domain::ValidInterval::unknown),
                    control,
                },
            )
            .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&receipt).map_err(internal)?))
        })
        .await
}

pub(super) async fn organize_diagnostics(
    State(service): State<HttpService>,
    Query(query): Query<LimitQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let limit = query.limit.unwrap_or(20).clamp(1, 100);
            let report = OrganizerService::new(store)
                .diagnose(limit)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&report).map_err(internal)?))
        })
        .await
}
