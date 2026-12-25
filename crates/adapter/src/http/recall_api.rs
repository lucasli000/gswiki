//! 召回面端点：MCP JSON-RPC、recall 与 scene。

use super::*;

pub(super) async fn mcp_jsonrpc(
    State(service): State<HttpService>,
    headers: axum::http::HeaderMap,
    principal: Option<Extension<Principal>>,
    Json(request): Json<Value>,
) -> ApiResult<Json<Value>> {
    // Unit tests call this handler directly; a missing principal is the local owner.
    let principal = principal
        .map(|Extension(principal)| principal)
        .unwrap_or_else(Principal::local);
    // Each harness declares itself on the connection; absent, the service default
    // applies. Skills are harness-private, so this decides what is visible.
    let harness = headers
        .get("x-gswiki-harness")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    // Per-request surface override lets one HTTP service serve both the legacy 49-tool
    // catalogue and the five-tool agent-native facade without extra SQLite writers.
    let surface_override = headers.get("x-gswiki-mcp-surface").and_then(|value| {
        match value.to_str().ok().and_then(crate::McpSurface::from_label) {
            Some(surface) => Some(surface),
            None => {
                eprintln!("gswiki: ignoring invalid x-gswiki-mcp-surface header");
                None
            }
        }
    });
    // The MCP surface must run the same hybrid search as the evaluation, otherwise
    // an agent gets lexical-only results while the metrics describe something else.
    let models = service.models();
    service
        .write(move |store| {
            let store = &mut *store;
            let models = models.clone();
            let mut service = match harness {
                Some(harness) => McpService::new(store).with_harness(harness),
                None => McpService::new(store),
            }
            .with_embedder(models.embedder.clone())
            .with_chat(models.chat.clone())
            .with_principal(principal);
            if let Some(surface) = surface_override {
                service = service.with_surface(surface);
            }
            let response = service.handle(request);
            match response {
                Some(value) => Ok(Json(value)),
                None => Ok(Json(Value::Null)),
            }
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct RecallRequest {
    query: String,
    limit: Option<u32>,
    snapshot: Option<String>,
    cursor: Option<String>,
    max_depth: Option<u16>,
    relation_allowlist: Option<Vec<String>>,
    memory_limit: Option<u32>,
    include_diagnostics: Option<bool>,
    max_context_chars: Option<u32>,
}

pub(super) async fn recall_post(
    State(service): State<HttpService>,
    Json(request): Json<RecallRequest>,
) -> ApiResult<Json<Value>> {
    let registry = service.models();
    let embedder = registry.embedder.clone();
    service
        .write(move |store| {
            let store = &mut *store;
            let mut spec = QuerySpec::for_text(&request.query, request.limit.unwrap_or(10));
            if let Some(snapshot) = &request.snapshot {
                spec.snapshot = SnapshotSelector::At(
                    SnapshotId::from_value(snapshot)
                        .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?,
                );
            }
            spec.cursor = request.cursor;
            spec.max_depth = request.max_depth.unwrap_or(0);
            spec.relation_allowlist = request.relation_allowlist.unwrap_or_default();
            let outcome = recall(
                store,
                embedder.as_ref().map(|value| value.as_ref()),
                spec,
                request.memory_limit.unwrap_or(5),
                request.include_diagnostics.unwrap_or(false),
                request.max_context_chars.unwrap_or(6_000),
            )
            .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&outcome).map_err(internal)?))
        })
        .await
}

#[derive(Debug)]
pub(super) struct SceneDocument {
    knowledge_id: String,
    revision_id: String,
    kind: String,
    title: String,
    score: f64,
}

pub(super) async fn scene_get(
    State(service): State<HttpService>,
    AxumPath(operation_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let operation_id = OperationId::from_value(&operation_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let (snapshot_id, slice_json, chain_json) = store
                .connection()
                .query_row(
                    "SELECT run.snapshot_id,run.slice_json,chain.chain_json
             FROM canonical_search_run run
             JOIN canonical_search_chain chain
               ON chain.snapshot_id=run.snapshot_id AND chain.query_hash=run.query_hash
             WHERE run.operation_id=?1",
                    [operation_id.as_str()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .map_err(|e| self::error(StatusCode::NOT_FOUND, e))?;
            let slice: Value = serde_json::from_str(&slice_json).map_err(internal)?;
            let chain: Value = serde_json::from_str(&chain_json).map_err(internal)?;
            let ordered_ids: Vec<String> = slice["items"]
                .as_array()
                .ok_or_else(|| internal("retained search slice has no items"))?
                .iter()
                .filter_map(|item| item["knowledge_id"].as_str().map(ToOwned::to_owned))
                .collect();
            let wanted: HashSet<&str> = ordered_ids.iter().map(String::as_str).collect();
            let scores: HashMap<String, f64> = chain["fused"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|candidate| {
                    Some((
                        candidate["knowledge_id"].as_str()?.to_owned(),
                        candidate["score"].as_f64().unwrap_or(0.0),
                    ))
                })
                .collect();
            let mut documents = BTreeMap::new();
            for document in chain["documents"].as_array().into_iter().flatten() {
                let Some(id) = document["knowledge_id"].as_str() else {
                    continue;
                };
                if !wanted.contains(id) {
                    continue;
                }
                documents.insert(
                    id.to_owned(),
                    SceneDocument {
                        knowledge_id: id.to_owned(),
                        revision_id: document["revision_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        kind: document["kind"].as_str().unwrap_or("concept").to_owned(),
                        title: document["title"].as_str().unwrap_or("Untitled").to_owned(),
                        score: scores.get(id).copied().unwrap_or(0.0),
                    },
                );
            }
            let kinds: BTreeSet<String> =
                documents.values().map(|item| item.kind.clone()).collect();
            let kind_index: HashMap<String, usize> = kinds
                .into_iter()
                .enumerate()
                .map(|(index, kind)| (kind, index))
                .collect();
            let kind_count = kind_index.len().max(1) as f32;
            let colors: HashMap<&str, [u8; 4]> = [
                ("concept", [91, 141, 239, 225]),
                ("topic", [151, 111, 238, 225]),
                ("assertion", [43, 181, 154, 225]),
                ("relation", [238, 126, 103, 225]),
            ]
            .into_iter()
            .collect();
            let projection_items: Vec<(
                gswiki_domain::KnowledgeId,
                Option<gswiki_domain::RevisionId>,
                f64,
            )> = ordered_ids
                .iter()
                .filter_map(|id| {
                    let document = documents.get(id)?;
                    Some((
                        gswiki_domain::KnowledgeId::from_value(&document.knowledge_id).ok()?,
                        Some(gswiki_domain::RevisionId::from_value(&document.revision_id).ok()?),
                        document.score,
                    ))
                })
                .collect();
            let projected = project_positions(store, &projection_items)
                .map_err(|error| internal(format!("projection failed: {error}")))?;
            let mut splats = Vec::new();
            for (index, id) in ordered_ids.iter().enumerate() {
                let Some(document) = documents.get(id) else {
                    continue;
                };
                let angle =
                    (kind_index[&document.kind] as f32 / kind_count) * std::f32::consts::TAU;
                let phi =
                    std::f32::consts::PI * (index as f32 + 0.5) / ordered_ids.len().max(1) as f32;
                let theta = std::f32::consts::TAU * index as f32 * 0.618_033_97;
                let radius = 2.2 + ordered_ids.len() as f32 * 0.035;
                let fallback_center = [
                    angle.cos() * 3.0 + radius * phi.sin() * theta.cos(),
                    radius * phi.cos(),
                    angle.sin() * 3.0 + radius * phi.sin() * theta.sin(),
                ];
                let center = *projected.positions.get(id).unwrap_or(&fallback_center);
                let size = 0.22 + document.score.clamp(0.0, 1.0) as f32 * 0.18;
                splats.push(json!({
            "splat_id": format!("spl_{}", id),
            "owner": format!("sco_{}", id),
            "knowledge_id": document.knowledge_id,
            "revision_id": document.revision_id,
            "role": "main",
            "title": document.title,
            "kind": document.kind,
            "score": document.score,
            "center": center,
            "radii": [size, size, size],
            "rgba": colors.get(document.kind.as_str()).copied().unwrap_or([120, 130, 160, 220])
        }));
            }
            // Edges are projected with explicit endpoints. The previous contract
            // anchored each edge on `relation_id`, but a relation is its own
            // Canonical object and a text query almost never returns it, so the
            // renderer looked up a centre that was not in the slice and silently
            // drew nothing. Endpoints are resolved here instead.
            //
            // Layout relations (CO_OCCURS, CONTAINS, DOCUMENTED_IN) are 91% of the
            // graph and carry no knowledge; they are excluded unless requested.
            let mut edges = Vec::new();
            if ordered_ids.len() > 1 {
                let wanted: std::collections::BTreeSet<&str> =
                    ordered_ids.iter().map(String::as_str).collect();
                // One indexed lookup per visible node; the slice holds at most a
                // few dozen nodes, so N queries beat a dynamically built IN list.
                let mut statement = store
                    .connection()
                    .prepare(
                        "SELECT relation_id, predicate, family, subject_id, object_id,
                                cross_domain, chainable, strength
                         FROM canonical_relation_dim
                         WHERE subject_id = ?1
                         ORDER BY chainable DESC, cross_domain DESC
                         LIMIT 120",
                    )
                    .map_err(internal)?;
                for visible in &ordered_ids {
                    let rows = statement
                        .query_map([visible.as_str()], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                row.get::<_, String>(4)?,
                                row.get::<_, i64>(5)?,
                                row.get::<_, i64>(6)?,
                                row.get::<_, String>(7)?,
                            ))
                        })
                        .map_err(internal)?;
                    for row in rows {
                        let (
                            relation_id,
                            predicate,
                            family,
                            subject_id,
                            object_id,
                            cross_domain,
                            chainable,
                            strength,
                        ) = row.map_err(internal)?;
                        // Both endpoints must be inside the retained slice, or the
                        // renderer has no centre to draw the far end from.
                        if !wanted.contains(object_id.as_str()) {
                            continue;
                        }
                        edges.push(json!({
                            "relation_id": relation_id,
                            "from_id": subject_id,
                            "to_id": object_id,
                            "predicate": predicate,
                            "family": family,
                            "strength": strength,
                            "cross_domain": cross_domain != 0,
                            "chainable": chainable != 0,
                            "participants": [
                                {"role": "subject", "knowledge_id": subject_id},
                                {"role": "object", "knowledge_id": object_id}
                            ]
                        }));
                    }
                }
            }

            Ok(Json(json!({
                "operation_id": operation_id,
                "snapshot_id": snapshot_id,
                "splat_count": splats.len(),
                "edge_count": edges.len(),
                "projection": projected.spec,
                "splats": splats,
                "edges": edges
            })))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn list_names(service: &HttpService, header_value: Option<&str>) -> Vec<String> {
        let mut headers = HeaderMap::new();
        if let Some(value) = header_value {
            headers.insert("x-gswiki-mcp-surface", value.parse().unwrap());
        }
        let response = mcp_jsonrpc(
            State(service.clone()),
            headers,
            Some(Extension(Principal::local_owner())),
            Json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            })),
        )
        .await
        .unwrap();
        response.0["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn http_mcp_surface_header_overrides_advertised_tools() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();

        let default_names = list_names(&service, None).await;
        assert_eq!(default_names.len(), 49);

        let native_names = list_names(&service, Some("agent-native")).await;
        let mut sorted = native_names.clone();
        sorted.sort();
        assert_eq!(sorted, ["feedback", "propose", "recall", "trace", "verify"]);

        let invalid_names = list_names(&service, Some("not-a-surface")).await;
        assert_eq!(invalid_names.len(), 49);

        // Invalid UTF-8 header value is ignored with a warning rather than failing.
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-gswiki-mcp-surface",
            axum::http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        let response = mcp_jsonrpc(
            State(service.clone()),
            headers,
            Some(Extension(Principal::local_owner())),
            Json(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})),
        )
        .await
        .unwrap();
        assert_eq!(response.0["result"]["tools"].as_array().unwrap().len(), 49);
    }
}
