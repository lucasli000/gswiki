//! 系统面端点：健康、统计、能力、搜索、审计、Canonical 读取与可观测性。

use super::*;

pub(super) async fn health(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let mode = service.security_mode();
    let (local_requests, remote_requests) = service.request_counts();
    let remote_ops_per_minute = service.remote_operation_limit();
    service
        .read(move |store| {
            store
                .connection()
                .query_row("SELECT 1", [], |_| Ok(()))
                .map_err(internal)?;
            let live_tokens = gswiki_engine::access::live_token_count(store).unwrap_or(0);
            let outbox = gswiki_engine::OutboxWorker::new(store).health().ok();
            let projections = gswiki_engine::projection_state(store).unwrap_or_default();
            let jobs = gswiki_engine::job::stats(store).ok();
            let last_failed_job = gswiki_engine::job::latest_failure(store).ok().flatten();
            let schema_version: i64 = store
                .connection()
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap_or(0);
            let index_version: String = store
                .connection()
                .query_row(
                    "SELECT value FROM canonical_search_meta WHERE key='index_version'",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or_default();
            // Eval baseline fingerprint: which frozen set is in force and what the
            // latest run measured. Without this, a health probe cannot tell whether
            // the numbers in the docs come from the current corpus.
            let eval = {
                let count = |split: &str| -> i64 {
                    store
                        .connection()
                        .query_row(
                            "SELECT COUNT(*) FROM canonical_eval_query WHERE split=?1",
                            [split],
                            |row| row.get(0),
                        )
                        .unwrap_or(0)
                };
                let latest: Option<(String, String, Option<f64>, Option<String>)> = store
                    .connection()
                    .query_row(
                        "SELECT run_id, created_at, leak_rate, eval_set_hash
                         FROM canonical_eval_run ORDER BY created_at DESC LIMIT 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .ok();
                json!({
                    "frozen_queries": count("frozen"),
                    "floor_queries": count("floor"),
                    "latest_run": latest.map(|(run_id, created_at, leak_rate, eval_set_hash)| json!({
                        "run_id": run_id,
                        "created_at": created_at,
                        "leak_rate": leak_rate,
                        "eval_set_hash": eval_set_hash,
                    })),
                })
            };
            Ok(Json(json!({
                "status": "ok",
                "service": "gswiki",
                "version": env!("CARGO_PKG_VERSION"),
                // Provenance: which commit this process was built from (git short hash,
                // "-dirty" when built from a dirty tree).
                "build_commit": env!("GSWIKI_BUILD_COMMIT"),
                "database": "ready",
                // Coarse on purpose: a probe should learn the posture, not the policy.
                "security_mode": mode,
                "live_tokens": live_tokens,
                // The remote operation budget in force; 0 means disabled.
                "budget": {"remote_ops_per_minute": remote_ops_per_minute},
                // If proxied and remote_requests stays 0 while traffic flows, the proxy
                // is not sending the proof and is being treated as the local owner.
                "requests": {"local": local_requests, "remote": remote_requests},
                // Observable lag: a search result that trails the canonical commit must
                // be visible to an operator, not just to whoever wrote the code.
                "outbox": outbox.map(|health| json!({
                    "pending": health.pending,
                    "dead": health.dead,
                    "retrying": health.retrying,
                    "watermark": health.watermark,
                    "canonical_commit": health.canonical_commit
                })),
                "projections": projections,
                // Retrieval contract in force: these two versions must be part of any
                // comparison between a health snapshot and a recorded run.
                "schema_version": schema_version,
                "index_version": index_version,
                "ranking_version": gswiki_engine::search::ranking_version(),
                "eval": eval,
                // Durable work must be visible: a queued backlog is the difference
                // between "the client asked for it" and "it is happening".
                "jobs": jobs,
                // Distinguish "a job failed" from "a job is failing right now" without
                // deleting the audit row: the timestamp makes the count interpretable.
                "last_failed_job": last_failed_job
            })))
        })
        .await
}

pub(super) async fn stats(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let connection = store.connection();
            let knowledge: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM knowledge_object WHERE state='active'",
                    [],
                    |row| row.get(0),
                )
                .map_err(internal)?;
            let revisions: i64 = connection
                .query_row("SELECT COUNT(*) FROM knowledge_revision", [], |row| {
                    row.get(0)
                })
                .map_err(internal)?;
            let evidence: i64 = connection
                .query_row("SELECT COUNT(*) FROM canonical_evidence", [], |row| {
                    row.get(0)
                })
                .map_err(internal)?;
            let sources: i64 = connection
                .query_row("SELECT COUNT(*) FROM canonical_source", [], |row| {
                    row.get(0)
                })
                .map_err(internal)?;
            Ok(Json(json!({
                "knowledge": knowledge,
                "revisions": revisions,
                "evidence": evidence,
                "sources": sources
            })))
        })
        .await
}

pub(super) async fn capabilities() -> Json<Value> {
    // Generated from the same tables the middleware enforces, plus the surfaces the
    // server actually speaks. Tool names come from the MCP registry, not a copy.
    let mut document = crate::capability::capabilities_document();
    let extra = json!({
        "schema": "gswiki.v1",
        "transports": ["http", "mcp_stdio", "mcp_http", "cli", "browser"],
        "retrieval": [
            "fts5_trigram",
            "cjk_trigram",
            "short_term_like",
            "weighted_rrf",
            "bounded_graph_expansion"
        ],
        "knowledge_governance": [
            "candidate_only_llm_writes",
            "evidence_quality_gate",
            "deterministic_dataset_splits",
            "confirmed_canonical_apply"
        ],
        "mcp_tool_names": crate::mcp_tool_names(),
    });
    if let (Value::Object(base), Value::Object(extra)) = (&mut document, extra) {
        base.extend(extra);
    }
    Json(document)
}

#[derive(Debug, Deserialize)]
pub(super) struct SearchRequest {
    query: String,
    limit: Option<u32>,
    snapshot: Option<String>,
    cursor: Option<String>,
    max_depth: Option<u16>,
    relation_allowlist: Option<Vec<String>>,
    memory_scope: Option<gswiki_engine::memory_event::MemoryScope>,
}

pub(super) async fn search(
    State(service): State<HttpService>,
    Json(request): Json<SearchRequest>,
) -> ApiResult<Json<Value>> {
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

    let registry = service.models();
    let embedder = registry.embedder.clone();
    // Prelude: keep the freshness contract (incremental outbox replay) under a
    // short writer lock, never for the whole query.
    // [修改内容→影响范围→验证方式] 先在 WAL 只读连接上查 outbox 积压，仅在确有未处理事件时
    // 才拿 writer 锁重放追平；空积压跳过 writer 前奏。新鲜度契约不变，由并发搜索测试覆盖。
    let has_pending_outbox = service
        .read(|store| {
            gswiki_engine::outbox::OutboxWorker::new(store)
                .health()
                .map(|health| health.pending > 0)
                .map_err(search_error)
        })
        .await?;
    if has_pending_outbox {
        service
            .write(|store| {
                let _ = gswiki_engine::outbox::OutboxWorker::new(store).process_pending();
                Ok(())
            })
            .await?;
    }
    // Compute on a WAL reader: cold queries (embedding, vector scan, fusion)
    // run concurrently instead of blocking every other request behind the writer.
    let spec_for_read = spec.clone();
    let embedder_for_read = embedder.clone();
    let scope_for_read = request.memory_scope.clone();
    let prepared = service
        .read(move |store| {
            let mut service = SearchService::new(store);
            if let Some(embedder) = embedder_for_read.as_ref() {
                service = service.with_embedder(embedder.as_ref());
            }
            if let Some(scope) = scope_for_read {
                service = service.with_memory_scope(scope).map_err(search_error)?;
            }
            Ok(service.search_compute(spec_for_read))
        })
        .await?;
    match prepared {
        Ok((outcome, payload)) => {
            service
                .write(move |store| SearchService::persist_audit(store, payload).map_err(internal))
                .await?;
            Ok(Json(serde_json::to_value(&outcome).map_err(internal)?))
        }
        Err(EngineError::InvalidState(message))
            if message == SearchService::NEEDS_INDEX_REBUILD =>
        {
            // Index rebuild or a large backlog: fall back to the one-shot writer path.
            service
                .write(move |store| {
                    let mut service = SearchService::new(store);
                    if let Some(embedder) = embedder.as_ref() {
                        service = service.with_embedder(embedder.as_ref());
                    }
                    if let Some(scope) = request.memory_scope {
                        service = service.with_memory_scope(scope).map_err(search_error)?;
                    }
                    let outcome = service.search(spec).map_err(search_error)?;
                    Ok(Json(serde_json::to_value(&outcome).map_err(internal)?))
                })
                .await
        }
        Err(error) => Err(search_error(error)),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct SearchSliceExposedRequest {
    knowledge_ids: Vec<String>,
    #[serde(default)]
    memory_scope: Option<gswiki_engine::memory_event::MemoryScope>,
    #[serde(default)]
    occurred_at: Option<String>,
}

pub(super) async fn search_slice_exposed_post(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    AxumPath(operation_id): AxumPath<String>,
    Json(request): Json<SearchSliceExposedRequest>,
) -> ApiResult<Json<Value>> {
    if !principal.allows(crate::security::Capability::WriteProposal) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "EPERM: this principal may search but not record exposure",
        ));
    }
    service
        .write(move |store| {
            let outcome = gswiki_engine::render_feedback::record_search_slice_exposed(
                store,
                &operation_id,
                request.memory_scope.as_ref(),
                &request.knowledge_ids,
                request.occurred_at.as_deref(),
            )
            .map_err(search_error)?;
            Ok(Json(json!({
                "inserted": outcome.inserted,
                "duplicate": outcome.duplicate,
                "ignored_unrendered": outcome.ignored_unrendered,
            })))
        })
        .await
}

pub(super) async fn audit_status(
    State(service): State<HttpService>,
    AxumPath(operation_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let operation_id = OperationId::from_value(&operation_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let manifest = store
                .load_manifest(&operation_id)
                .map_err(|e| self::error(StatusCode::NOT_FOUND, e))?;
            Ok(Json(serde_json::to_value(&manifest).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct CanonicalGetQuery {
    scope_type: Option<gswiki_engine::memory_event::MemoryScopeType>,
    scope_id: Option<String>,
}

pub(super) async fn canonical_get(
    State(service): State<HttpService>,
    AxumPath(knowledge_id): AxumPath<String>,
    Query(query): Query<CanonicalGetQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            // Merged objects stay resolvable: follow redirects before loading.
            let (resolved, redirected) =
                gswiki_engine::resolve_identity(store, &knowledge_id).map_err(search_error)?;
            let resolved = KnowledgeId::from_value(resolved)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let object = gswiki_engine::load_object_view(store, &resolved)
                .map_err(|e| self::error(StatusCode::NOT_FOUND, e))?;
            let signal =
                gswiki_engine::load_signal(store, resolved.as_str()).map_err(search_error)?;
            let mut body = serde_json::to_value(&object).map_err(internal)?;
            if let Some(signal) = signal {
                body["signal"] = serde_json::to_value(signal).map_err(internal)?;
            }
            body["identity"] = json!({
                "requested": knowledge_id,
                "resolved": resolved.as_str(),
                "redirected": redirected
            });
            let validity =
                gswiki_engine::signal::validity_at(store, resolved.as_str(), chrono::Utc::now())
                    .map_err(search_error)?;
            body["validity"] = json!(match validity {
                gswiki_engine::signal::Validity::Valid => "valid",
                gswiki_engine::signal::Validity::Invalid => "invalid",
                gswiki_engine::signal::Validity::Unknown => "unknown",
            });
            body["recall_status"] = match (query.scope_type, query.scope_id) {
                (Some(scope_type), Some(scope_id)) => {
                    let scope =
                        gswiki_engine::memory_event::MemoryScope::new(scope_type, &scope_id)
                            .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
                    let status = MemoryService::new(store)
                        .access_state(&resolved, &scope)
                        .map_err(search_error)?
                        .map(|state| state.recall_status.as_str())
                        .unwrap_or("active");
                    json!(status)
                }
                _ => Value::Null,
            };
            Ok(Json(body))
        })
        .await
}

/// Self-management: surface projection quality instead of hiding it.
pub(super) async fn quality_report(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            Ok(Json(
                gswiki_engine::quality_report(store).map_err(search_error)?,
            ))
        })
        .await
}

pub(super) async fn legacy_status(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let (nodes, relations, quarantined) = store.legacy_counts().map_err(internal)?;
            Ok(Json(json!({
                "nodes": nodes,
                "relations": relations,
                "quarantined": quarantined
            })))
        })
        .await
}

pub(super) async fn evidence_get(
    State(service): State<HttpService>,
    AxumPath(knowledge_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let knowledge_id = KnowledgeId::from_value(&knowledge_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let chains = EvidenceService::new(store)
                .resolve_current(&knowledge_id)
                .map_err(|e| self::error(StatusCode::NOT_FOUND, e))?;
            Ok(Json(serde_json::to_value(&chains).map_err(internal)?))
        })
        .await
}

/// 进程启动时刻。uptime 必须是进程存活时长，
/// 而不是 Unix 时间戳——后者会让监控看到"57 年"。
pub(super) static PROCESS_START: std::sync::OnceLock<std::time::Instant> =
    std::sync::OnceLock::new();

pub(super) async fn health_metrics() -> Json<Value> {
    let started = PROCESS_START.get_or_init(std::time::Instant::now);
    let observed = super::metrics::snapshot();
    Json(serde_json::json!({
        "uptime_seconds": started.elapsed().as_secs(),
        "started_at": chrono::Utc::now()
            .to_rfc3339(),
        "version": env!("CARGO_PKG_VERSION"),
        "endpoints": {
            "agent_context": "/api/v1/agent/context",
            "agent_learn": "/api/v1/agent/learn",
            "memory_inject": "/api/v1/memory/inject",
            "memory_graph": "/api/v1/memory/graph",
            "devices": "/api/v1/devices"
        },
        "routes": observed["routes"],
        "alerts": observed["alerts"],
    }))
}
