//! 捕获与结算端点：memory capture、consolidate、指标与时间线。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct CaptureRequest {
    content: String,
    kind: Option<String>,
    subject: Option<String>,
    session_id: Option<String>,
    harness_id: Option<String>,
    tags: Option<Vec<String>>,
    source_ref: Option<String>,
    confidence: Option<f64>,
}

/// Fast write-back: record an observation without going through the proposal flow.
pub(super) async fn capture_post(
    State(service): State<HttpService>,
    Json(request): Json<CaptureRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let kind = gswiki_engine::CaptureKind::parse(request.kind.as_deref().unwrap_or("fact"))
                .map_err(search_error)?;
            let input = gswiki_engine::CaptureInput {
                harness_id: request.harness_id.unwrap_or_else(|| "http".to_owned()),
                session_id: request.session_id,
                kind,
                content: request.content,
                subject: request.subject,
                tags: request.tags.unwrap_or_default(),
                source_ref: request.source_ref,
                confidence: request.confidence,
            };
            let result = gswiki_engine::capture(store, input).map_err(search_error)?;
            Ok(Json(serde_json::to_value(result).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct CapturesQuery {
    harness_id: Option<String>,
    status: Option<String>,
    limit: Option<u32>,
}

pub(super) async fn captures_get(
    State(service): State<HttpService>,
    Query(query): Query<CapturesQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let captures = gswiki_engine::list_captures(
                store,
                query.harness_id.as_deref(),
                query.status.as_deref(),
                query.limit.unwrap_or(50),
            )
            .map_err(search_error)?;
            Ok(Json(serde_json::to_value(captures).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct ConsolidateRequest {
    dry_run: Option<bool>,
}

pub(super) async fn consolidate_post(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<ConsolidateRequest>,
) -> ApiResult<Json<Value>> {
    let dry_run = request.dry_run.unwrap_or(false);
    let write_allowed = principal.allows(crate::security::Capability::WriteProposal);
    let publish_allowed = principal.allows(crate::security::Capability::Publish);
    if !write_allowed || (!dry_run && !publish_allowed) {
        let message = if !write_allowed {
            "EPERM: consolidation requires write-proposal capability"
        } else {
            "EPERM: formal consolidation requires publish capability"
        };
        return Err((StatusCode::FORBIDDEN, Json(json!({"error": message}))));
    }
    service
        .write(move |store| {
            let report = gswiki_engine::consolidate(store, dry_run).map_err(search_error)?;
            Ok(Json(serde_json::to_value(report).map_err(internal)?))
        })
        .await
}

/// Self-observability: backlog, quality and pool shape in one call.
pub(super) async fn metrics_get(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let pool_readers = service.pool.readers.len();
    service
        .read(move |store| {
            let captures = gswiki_engine::capture_report(store).map_err(search_error)?;
            let quality = gswiki_engine::quality_report(store).map_err(search_error)?;
            let knowledge: i64 = store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM knowledge_object WHERE state='active'",
                    [],
                    |row| row.get(0),
                )
                .map_err(internal)?;
            let vectors: i64 = store
                .connection()
                .query_row("SELECT COUNT(*) FROM canonical_search_vector", [], |row| {
                    row.get(0)
                })
                .map_err(internal)?;
            let index_commit: Option<String> = store
                .connection()
                .query_row(
                    "SELECT value FROM canonical_search_meta WHERE key='index_commit'",
                    [],
                    |row| row.get(0),
                )
                .ok();
            let semantic_relations: i64 = store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM canonical_signal WHERE relation_class='semantic'",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            let structural_relations: i64 = store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM canonical_signal WHERE relation_class='structural'",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            let verified: i64 = store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM canonical_signal WHERE authority IN ('verified','confirmed')",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            let timed: i64 = store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM canonical_signal WHERE recorded_from IS NOT NULL",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            Ok(Json(json!({
                "knowledge_objects": knowledge,
                "vectors": vectors,
                "index_commit": index_commit,
                "captures": captures,
                "reading_projection": quality,
                "dimensions": {
                    "semantic_relations": semantic_relations,
                    "structural_relations": structural_relations,
                    "verified_objects": verified,
                    "time_anchored": timed
                },
                "assets": gswiki_engine::asset_report(store).unwrap_or(serde_json::json!({})),
                "pool": {"readers": pool_readers, "writers": 1}
            })))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct TimelineQuery {
    /// RFC 3339 instant. Defaults to now.
    at: Option<String>,
    limit: Option<u32>,
}

/// Point-in-time view: what the graph knew at a given moment.
pub(super) async fn timeline_get(
    State(service): State<HttpService>,
    Query(query): Query<TimelineQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let at = match query.at.as_deref() {
                Some(value) => chrono::DateTime::parse_from_rfc3339(value)
                    .map(|timestamp| timestamp.with_timezone(&chrono::Utc))
                    .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?,
                None => chrono::Utc::now(),
            };
            let signals = gswiki_engine::timeline(store, at, query.limit.unwrap_or(100))
                .map_err(search_error)?;
            Ok(Json(json!({
                "at": at.to_rfc3339(),
                "count": signals.len(),
                "signals": signals
            })))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped_principal(scopes: &[&str]) -> Principal {
        Principal::from_token(&gswiki_engine::access::AccessToken {
            token_id: "tok-consolidate".into(),
            label: "consolidate-test".into(),
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            created_at: "2026-01-01T00:00:00Z".into(),
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        })
    }

    #[tokio::test]
    async fn consolidate_dry_run_allows_write_proposal_but_commit_requires_publish() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let writer = scoped_principal(&["search", "write-proposal"]);

        let preview = consolidate_post(
            State(service.clone()),
            Extension(writer.clone()),
            Json(ConsolidateRequest {
                dry_run: Some(true),
            }),
        )
        .await;
        assert!(
            preview.is_ok(),
            "dry run only needs WriteProposal: {preview:?}"
        );

        let formal = consolidate_post(
            State(service.clone()),
            Extension(writer),
            Json(ConsolidateRequest {
                dry_run: Some(false),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(formal.0, StatusCode::FORBIDDEN);
        assert!(formal.1 .0["error"]
            .as_str()
            .unwrap_or("")
            .contains("EPERM"));

        let committed = consolidate_post(
            State(service),
            Extension(Principal::local_owner()),
            Json(ConsolidateRequest {
                dry_run: Some(false),
            }),
        )
        .await;
        assert!(committed.is_ok(), "local owner may commit: {committed:?}");
    }
}
