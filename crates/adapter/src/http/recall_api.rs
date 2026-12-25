//! 召回面端点：MCP JSON-RPC、recall 与 scene。

use super::*;

/// Execution lane for an MCP JSON-RPC request. Keeps read-only work on WAL readers,
/// side-effecting retrieval off the global writer mutex, and conservative writes on
/// the existing single-writer path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpRoute {
    ReadPool,
    RetrievalConnection,
    WriterMutex,
}

fn classify_mcp_request(request: &Value) -> McpRoute {
    // Notifications carry no id; McpService::handle returns None without store access.
    if request.get("id").is_none_or(Value::is_null) {
        return McpRoute::ReadPool;
    }
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    match method {
        "initialize"
        | "ping"
        | "tools/list"
        | "resources/list"
        | "resources/templates/list"
        | "prompts/list" => McpRoute::ReadPool,
        "resources/read" => McpRoute::ReadPool,
        "prompts/get" => {
            // recall_for_task runs SearchService::search (writes snapshot/audit);
            // other prompts only format text.
            match request["params"].get("name").and_then(Value::as_str) {
                Some("recall_for_task") => McpRoute::RetrievalConnection,
                _ => McpRoute::ReadPool,
            }
        }
        "tools/call" => {
            let empty = json!({});
            let params = request.get("params").unwrap_or(&empty);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params
                .get("arguments")
                .filter(|value| value.is_object())
                .unwrap_or(&empty);
            match name {
                "verify" => {
                    // verify by knowledge_id is pure SELECT; verify by query runs search.
                    let by_id = arguments
                        .get("knowledge_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.trim().is_empty());
                    if by_id {
                        McpRoute::ReadPool
                    } else {
                        McpRoute::RetrievalConnection
                    }
                }
                "trace" | "read" | "list" | "state" | "audit_status" | "document_get"
                | "document_list" | "memory_due" | "fs_read" | "fs_list" => McpRoute::ReadPool,
                "recall" | "search" | "canonical_search" | "memory_retrieve" | "hybrid_search"
                | "canonical_recall" => McpRoute::RetrievalConnection,
                // Pure writes, exec, and unknown tools keep the serialized writer path.
                _ => McpRoute::WriterMutex,
            }
        }
        // Unknown JSON-RPC methods: keep existing conservative path.
        _ => McpRoute::WriterMutex,
    }
}

fn build_mcp_service<'a>(
    store: &'a mut Store,
    harness: Option<String>,
    surface_override: Option<crate::McpSurface>,
    models: &gswiki_engine::model::ModelRegistry,
    principal: Principal,
) -> McpService<'a> {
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
    service
}

/// Only retry responses that are explicitly errors AND mention SQLite lock contention,
/// so a successful non-idempotent side effect is never replayed.
fn is_lock_error_response(value: &Value) -> bool {
    let is_error = value.get("error").is_some()
        || value
            .get("result")
            .and_then(|result| result.get("isError"))
            .and_then(Value::as_bool)
            == Some(true);
    if !is_error {
        return false;
    }
    let text = value.to_string().to_ascii_lowercase();
    text.contains("database is locked")
        || text.contains("database table is locked")
        || text.contains("sqlite_busy")
}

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
    // [修改内容→影响范围→验证方式] MCP 按只读/检索带审计/纯写分流：只读走 service.read，
    // 检索走独立非独占 Store::open（spawn_blocking），纯写保守保留 service.write；
    // principal、surface、harness 在各分支原样注入。由并发 writer 占位测试与混合压测覆盖。
    let models = service.models();
    match classify_mcp_request(&request) {
        McpRoute::ReadPool => {
            service
                .read(move |store| {
                    let mut mcp =
                        build_mcp_service(store, harness, surface_override, &models, principal);
                    Ok(Json(mcp.handle(request).unwrap_or(Value::Null)))
                })
                .await
        }
        McpRoute::RetrievalConnection => {
            let root = service.root();
            tokio::task::spawn_blocking(move || -> ApiResult<Json<Value>> {
                let mut value = Value::Null;
                for attempt in 0_u64..3 {
                    let mut store = Store::open(&root).map_err(search_error)?;
                    let mut mcp = build_mcp_service(
                        &mut store,
                        harness.clone(),
                        surface_override,
                        &models,
                        principal.clone(),
                    );
                    value = mcp.handle(request.clone()).unwrap_or(Value::Null);
                    if attempt >= 2 || !is_lock_error_response(&value) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25 * (attempt + 1)));
                }
                Ok(Json(value))
            })
            .await
            .map_err(|error| internal(format!("blocking worker failed: {error}")))?
        }
        McpRoute::WriterMutex => {
            service
                .write(move |store| {
                    let mut mcp =
                        build_mcp_service(store, harness, surface_override, &models, principal);
                    Ok(Json(mcp.handle(request).unwrap_or(Value::Null)))
                })
                .await
        }
    }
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

    struct HeldWriter {
        release: Option<std::sync::mpsc::Sender<()>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl HeldWriter {
        async fn acquire(service: &HttpService) -> Self {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let pool = service.pool.clone();
            let handle = tokio::task::spawn_blocking(move || {
                let _guard = pool.writer();
                let _ = ready_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(20));
            });
            ready_rx.await.unwrap();
            Self {
                release: Some(release_tx),
                handle,
            }
        }

        async fn release(mut self) {
            if let Some(sender) = self.release.take() {
                let _ = sender.send(());
            }
            let _ = self.handle.await;
        }
    }

    async fn seed_concepts(service: &HttpService, count: usize, tag: &str) -> Vec<String> {
        let pool = service.pool.clone();
        let tag = tag.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut store = pool.writer();
            let mut ids = Vec::new();
            for index in 0..count {
                let knowledge_id = KnowledgeId::new();
                let name = format!("{tag} topic {index} durable concurrency concept");
                gswiki_engine::CanonicalEngine::new(&mut store)
                    .publish(
                        knowledge_id.clone(),
                        gswiki_domain::CanonicalPayload::Concept {
                            name: name.clone(),
                            aliases: Vec::new(),
                            summary: format!("{name} summary about concurrent retrieval"),
                        },
                        None,
                        CommandControl::new(
                            "http-concurrency-test",
                            "publish fixture",
                            &format!("{tag}-publish-{index}"),
                        ),
                    )
                    .unwrap();
                ids.push(knowledge_id.to_string());
            }
            ids
        })
        .await
        .unwrap()
    }

    async fn spawn_test_server(service: &HttpService) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let app = service.clone().router();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        (addr, handle)
    }

    async fn call_mcp(
        client: &reqwest::Client,
        addr: SocketAddr,
        token: &str,
        body: Value,
    ) -> (reqwest::StatusCode, Value) {
        let response = client
            .post(format!("http://{addr}/api/v1/mcp"))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let value: Value = response.json().await.unwrap_or(Value::Null);
        (status, value)
    }

    fn assert_clean_mcp(label: &str, status: reqwest::StatusCode, body: &Value) {
        assert_eq!(
            status,
            reqwest::StatusCode::OK,
            "{label} unexpected HTTP status: {body}"
        );
        assert!(
            body.get("result").is_some() && body["result"]["isError"].as_bool() != Some(true),
            "{label} returned MCP error: {body}"
        );
        let text = body.to_string().to_ascii_lowercase();
        assert!(
            !text.contains("database is locked")
                && !text.contains("database table is locked")
                && !text.contains("sqlite_busy")
                && !text.contains("readonly database"),
            "{label} returned SQLite lock/readonly error: {body}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn mcp_read_tools_are_not_blocked_by_global_writer_mutex() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let ids = seed_concepts(&service, 3, "read-bypass").await;
        let token = service.owner_token().unwrap().to_owned();
        let (addr, server) = spawn_test_server(&service).await;
        let client = reqwest::Client::new();

        // Warm the index/outbox before holding the writer lock.
        let (status, warm) = call_mcp(
            &client,
            addr,
            &token,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "recall", "arguments": {"query": "read-bypass topic"}}
            }),
        )
        .await;
        assert_clean_mcp("warmup recall", status, &warm);

        let held = HeldWriter::acquire(&service).await;
        let probes = vec![
            json!({"jsonrpc": "2.0", "id": 11, "method": "tools/list", "params": {}}),
            json!({
                "jsonrpc": "2.0", "id": 12, "method": "tools/call",
                "params": {"name": "verify", "arguments": {"knowledge_id": ids[0]}}
            }),
            json!({
                "jsonrpc": "2.0", "id": 13, "method": "tools/call",
                "params": {"name": "trace", "arguments": {"knowledge_id": ids[0]}}
            }),
            json!({
                "jsonrpc": "2.0", "id": 14, "method": "tools/call",
                "params": {"name": "read", "arguments": {"path": format!("/k/{}.md", ids[0])}}
            }),
            json!({
                "jsonrpc": "2.0", "id": 15, "method": "tools/call",
                "params": {"name": "state", "arguments": {"kind": "stats"}}
            }),
        ];

        let started = std::time::Instant::now();
        let results = tokio::time::timeout(Duration::from_millis(1500), async {
            let mut handles = Vec::new();
            for body in probes {
                let client = client.clone();
                let token = token.clone();
                handles.push(tokio::spawn(async move {
                    call_mcp(&client, addr, &token, body).await
                }));
            }
            let mut out = Vec::new();
            for handle in handles {
                out.push(handle.await.unwrap());
            }
            out
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "read-only MCP calls were blocked >1500ms by a held pool.writer() guard; \
                 read path still depends on the global writer mutex"
            )
        });
        let elapsed = started.elapsed();
        held.release().await;

        for (index, (status, body)) in results.iter().enumerate() {
            assert_clean_mcp(&format!("read probe {index}"), *status, body);
        }
        assert!(results[1].1.to_string().contains("current"));
        println!("5 read-only MCP calls with writer mutex held completed in {elapsed:?}");

        server.abort();
        tokio::task::spawn_blocking(move || drop(service))
            .await
            .unwrap();
    }

    #[derive(Clone)]
    struct MockEmbedState {
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
        max_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn mock_embed(
        State(state): State<MockEmbedState>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let current = state
            .in_flight
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        state
            .max_in_flight
            .fetch_max(current, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(40)).await;
        state
            .in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        let count = body
            .get("input")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(1);
        let data: Vec<Value> = (0..count)
            .map(|index| json!({"index": index, "embedding": [0.25, 0.25, 0.25, 0.25]}))
            .collect();
        Json(json!({"data": data}))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn mcp_retrievals_overlap_and_coexist_with_writes_without_lock_errors() {
        let embed_state = MockEmbedState {
            in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_app = axum::Router::new()
            .route("/v1/embeddings", post(mock_embed))
            .with_state(embed_state.clone());
        let mock_server = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app).await.unwrap();
        });

        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        seed_concepts(&service, 24, "parallel-recall").await;

        let mut model_config = gswiki_engine::model::ModelConfig::default();
        model_config.embedding.provider = "openai".into();
        model_config.embedding.base_url = format!("http://{mock_addr}/v1");
        model_config.embedding.model = "mock-slow-embed".into();
        model_config.embedding.dim = 4;
        model_config.embedding.timeout_ms = 10_000;
        let model_root = service.root();
        let registry = tokio::task::spawn_blocking(move || {
            gswiki_engine::model::ModelRegistry::build(model_config, &model_root)
        })
        .await
        .unwrap();
        let embedder = registry.embedder.clone().unwrap();
        *service.models.write().unwrap() = Arc::new(registry);

        // Populate vector index so semantic channel is ready and calls embedder on cache misses.
        let pool = service.pool.clone();
        tokio::task::spawn_blocking(move || {
            let store = pool.writer();
            gswiki_engine::vector::VectorIndex::new(&store)
                .refresh_with(embedder.as_ref())
                .unwrap();
        })
        .await
        .unwrap();

        let token = service.owner_token().unwrap().to_owned();
        let (addr, server) = spawn_test_server(&service).await;
        let client = reqwest::Client::new();

        let recall_body = |id: u64| {
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "recall", "arguments": {"query": "parallel-recall durable concurrency", "limit": 3}}
            })
        };
        let (status, warm) = call_mcp(&client, addr, &token, recall_body(1)).await;
        assert_clean_mcp("warmup recall", status, &warm);

        // 16 distinct uncached queries run sequentially as baseline.
        let serial_started = std::time::Instant::now();
        for index in 0..16 {
            let body = json!({
                "jsonrpc": "2.0", "id": 100 + index, "method": "tools/call",
                "params": {"name": "recall", "arguments": {
                    "query": format!("parallel-recall serial uncached query {index}"), "limit": 3
                }}
            });
            let (status, response) = call_mcp(&client, addr, &token, body).await;
            assert_clean_mcp("serial uncached recall", status, &response);
        }
        let serial_16 = serial_started.elapsed();
        embed_state
            .max_in_flight
            .store(0, std::sync::atomic::Ordering::SeqCst);

        // 16 new distinct queries concurrently, while pool.writer() is held by someone else.
        let held = HeldWriter::acquire(&service).await;
        let parallel_started = std::time::Instant::now();
        let concurrent = tokio::time::timeout(Duration::from_secs(5), async {
            let mut handles = Vec::new();
            for index in 0..16 {
                let client = client.clone();
                let token = token.clone();
                handles.push(tokio::spawn(async move {
                    let body = json!({
                        "jsonrpc": "2.0", "id": 1000 + index, "method": "tools/call",
                        "params": {"name": "recall", "arguments": {
                            "query": format!("parallel-recall parallel uncached query {index}"), "limit": 3
                        }}
                    });
                    call_mcp(&client, addr, &token, body).await
                }));
            }
            let mut out = Vec::new();
            for handle in handles {
                out.push(handle.await.unwrap());
            }
            out
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "16 concurrent MCP retrievals did not finish within 5s while pool.writer() \
                 mutex was held; retrieval compute is still serialized on the writer mutex"
            )
        });
        let parallel_elapsed = parallel_started.elapsed();
        held.release().await;

        for (index, (status, body)) in concurrent.iter().enumerate() {
            assert_clean_mcp(&format!("parallel retrieval {index}"), *status, body);
        }
        let max_in_flight = embed_state
            .max_in_flight
            .load(std::sync::atomic::Ordering::SeqCst);
        let speedup = if parallel_elapsed.is_zero() {
            f64::INFINITY
        } else {
            serial_16.as_secs_f64() / parallel_elapsed.as_secs_f64()
        };
        println!(
            "retrieval timing: serial_16={serial_16:?}, parallel_16={parallel_elapsed:?}, \
             speedup={speedup:.2}x, max_concurrent_embed_http={max_in_flight}"
        );
        assert!(
            max_in_flight >= 8,
            "expected overlapping embedder HTTP calls (max_in_flight >= 8), got {max_in_flight}"
        );
        assert!(
            serial_16.as_secs_f64() > parallel_elapsed.as_secs_f64() * 2.0,
            "expected parallel retrieval speedup >2x over serial batch, got {speedup:.2}x \
             (serial={serial_16:?}, parallel={parallel_elapsed:?})"
        );

        // Mixed load: 16 retrievals + 8 real writes concurrently.
        let mut mixed_handles = Vec::new();
        for index in 0..16 {
            let client = client.clone();
            let token = token.clone();
            mixed_handles.push(tokio::spawn(async move {
                call_mcp(&client, addr, &token, recall_body(2000 + index as u64)).await
            }));
        }
        for index in 0..8 {
            let client = client.clone();
            let token = token.clone();
            mixed_handles.push(tokio::spawn(async move {
                let body = json!({
                    "jsonrpc": "2.0", "id": 3000 + index, "method": "tools/call",
                    "params": {
                        "name": "memory_capture",
                        "arguments": {
                            "content": format!("concurrent mixed capture marker {index} unique-marker-{index}"),
                            "kind": "fact",
                            "subject": format!("mixed-load-{index}")
                        }
                    }
                });
                call_mcp(&client, addr, &token, body).await
            }));
        }
        let mixed = tokio::time::timeout(Duration::from_secs(15), async {
            let mut out = Vec::new();
            for handle in mixed_handles {
                out.push(handle.await.unwrap());
            }
            out
        })
        .await
        .expect("mixed retrieval + write batch timed out");
        for (index, (status, body)) in mixed.iter().enumerate() {
            assert_clean_mcp(&format!("mixed request {index}"), *status, body);
        }

        let captured: i64 = service
            .read(|store| {
                store
                    .connection()
                    .query_row("SELECT COUNT(*) FROM canonical_capture", [], |row| {
                        row.get(0)
                    })
                    .map_err(internal)
            })
            .await
            .unwrap();
        assert_eq!(captured, 8, "all 8 concurrent captures must persist");

        server.abort();
        mock_server.abort();
        tokio::task::spawn_blocking(move || drop(service))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn http_search_with_empty_outbox_computes_before_writer_lock_release() {
        fn count_files(dir: &Path) -> usize {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return 0;
            };
            let mut total = 0;
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    total += count_files(&path);
                } else {
                    total += 1;
                }
            }
            total
        }

        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        seed_concepts(&service, 8, "search-prelude-probe").await;
        let (addr, server) = spawn_test_server(&service).await;
        let client = reqwest::Client::new();

        // Warm-up drains outbox and mints the current snapshot; later searches compute on readers.
        let warm = client
            .post(format!("http://{addr}/api/v1/search"))
            .json(&json!({"query": "search-prelude-probe topic", "limit": 5}))
            .send()
            .await
            .unwrap();
        assert_eq!(warm.status(), reqwest::StatusCode::OK);
        let pending: u64 = service
            .read(|store| {
                gswiki_engine::outbox::OutboxWorker::new(store)
                    .health()
                    .map(|health| health.pending)
                    .map_err(internal)
            })
            .await
            .unwrap();
        assert_eq!(pending, 0, "precondition: outbox must be drained");

        let artifacts_dir = directory.path().join("artifacts");
        let before_files = count_files(&artifacts_dir);
        let held = HeldWriter::acquire(&service).await;

        let search_handle = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .post(format!("http://{addr}/api/v1/search"))
                    .json(&json!({
                        "query": "search-prelude-probe topic uncached-zebra-variant-987654",
                        "limit": 5
                    }))
                    .send()
                    .await
                    .unwrap()
            })
        };

        // search_compute writes fresh execution/trace artifacts before persist_audit needs
        // the writer lock. If compute starts while pool.writer() is still held, the outbox
        // prelude did not block on the writer mutex.
        let compute_started = tokio::time::timeout(Duration::from_millis(1500), async {
            while count_files(&artifacts_dir) <= before_files {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        held.release().await;

        let response = search_handle.await.unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert!(status.is_success(), "search failed: {body}");
        assert!(
            compute_started,
            "search_compute never produced artifacts while pool.writer() was held; \
             /api/v1/search outbox prelude still queues on the writer mutex when outbox is empty"
        );

        server.abort();
        tokio::task::spawn_blocking(move || drop(service))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn mcp_principal_and_surface_enforced_across_split_routes() {
        use crate::security::Capability;

        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let ids = seed_concepts(&service, 2, "principal-guard").await;

        // Read-only principal: can read, cannot search or write proposals.
        let read_only = Principal::Local {
            capabilities: BTreeSet::from([Capability::Read]),
            owner: false,
        };
        let recall_as_read_only = mcp_jsonrpc(
            State(service.clone()),
            HeaderMap::new(),
            Some(Extension(read_only)),
            Json(json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "recall", "arguments": {"query": "principal-guard"}}
            })),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(recall_as_read_only["result"]["isError"], json!(true));
        assert!(recall_as_read_only.to_string().contains("EPERM"));

        // Read+Search principal (no WriteProposal): recall and query-based verify
        // run on the independent RW Store and must succeed; propose stays forbidden.
        let read_search = Principal::local();
        for request in [
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "recall", "arguments": {"query": "principal-guard"}}
            }),
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "verify", "arguments": {"query": "principal-guard"}}
            }),
        ] {
            let response = mcp_jsonrpc(
                State(service.clone()),
                HeaderMap::new(),
                Some(Extension(read_search.clone())),
                Json(request),
            )
            .await
            .unwrap()
            .0;
            assert_ne!(
                response["result"]["isError"],
                json!(true),
                "read+search tool failed on retrieval route: {response}"
            );
        }

        let propose_as_reader = mcp_jsonrpc(
            State(service.clone()),
            HeaderMap::new(),
            Some(Extension(read_search)),
            Json(json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {"name": "propose", "arguments": {"content": "must not be staged"}}
            })),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(propose_as_reader["result"]["isError"], json!(true));
        assert!(propose_as_reader.to_string().contains("EPERM"));

        // Surface override header also applies on the retrieval route.
        let mut native_headers = HeaderMap::new();
        native_headers.insert(
            "x-gswiki-mcp-surface",
            HeaderValue::from_static("agent-native"),
        );
        let native_recall = mcp_jsonrpc(
            State(service.clone()),
            native_headers,
            Some(Extension(Principal::local_owner())),
            Json(json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {"name": "recall", "arguments": {"query": "principal-guard", "max_chars": 6000}}
            })),
        )
        .await
        .unwrap()
        .0;
        let text = native_recall["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            text.contains(&ids[0]) || text.contains("cards"),
            "native recall failed: {native_recall}"
        );

        tokio::task::spawn_blocking(move || drop(service))
            .await
            .unwrap();
    }
}
