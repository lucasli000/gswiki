//! 记忆端点：注入、上下文、MSP、暂存、到期与复习。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct MemoryReviewRequest {
    quality: u8,
    harness_id: String,
    importance: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LimitQuery {
    pub(crate) limit: Option<u32>,
}

/// MSP 协议事件入口。
///
/// 任何 Agent Harness 的接入点都是这一个端点：连接器把原生事件翻译成
/// 统一信封发过来，这里统一分派。取上下文是读，其余事件是写。
pub(super) async fn msp_event(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(envelope): Json<gswiki_engine::msp::Envelope>,
) -> ApiResult<Json<Value>> {
    // 写入类事件必须由有写权限的主体发起。取上下文事件是只读的。
    let kind = envelope.validate().map_err(|failure| {
        error(
            StatusCode::BAD_REQUEST,
            format!("{}: {}", failure.code, failure.message),
        )
    })?;
    if kind.requires_write() && !principal.allows(crate::security::Capability::WriteProposal) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "EPERM: this principal may read memory but not record it",
        ));
    }
    // R68：inject 已拆 compute+persist（与 R49 search 同构），context.request
    // 的检索计算走 reader（多会话并发注入不再被 writer 串行阻塞），
    // 审计写回 writer 短锁。R50 的「嵌套审计写」问题由拆分根治。
    let read_only = matches!(kind, gswiki_engine::msp::EventKind::ContextRequest);
    let result = if read_only {
        // Prelude（writer 短锁）：先重放 outbox，新沉淀/新 publish 对检索可见——
        // 与 R49 search 三段式一致，漏了它 reader 会读到陈旧投影。
        service
            .write(|store| {
                let _ = gswiki_engine::outbox::OutboxWorker::new(store).process_pending();
                Ok(())
            })
            .await?;
        let envelope_for_read = envelope.clone();
        let prepared = service
            .read(move |store| {
                Ok(gswiki_engine::msp::handle_context_compute(
                    store,
                    &envelope_for_read,
                ))
            })
            .await?;
        match prepared {
            Ok((event_result, audit)) => {
                if let Some(audit) = audit {
                    service
                        .write(move |store| {
                            gswiki_engine::SearchService::persist_audit(store, audit)
                                .map_err(internal)
                        })
                        .await?;
                }
                event_result
            }
            Err(gswiki_engine::EngineError::InvalidState(message))
                if message == gswiki_engine::SearchService::NEEDS_INDEX_REBUILD =>
            {
                // 索引未建/积压：writer 一体路径（含 rebuild）。
                service
                    .write(move |store| {
                        gswiki_engine::msp::handle(store, &envelope).map_err(search_error)
                    })
                    .await?
            }
            Err(error) => return Err(search_error(error)),
        }
    } else {
        service
            .write(move |store| gswiki_engine::msp::handle(store, &envelope).map_err(search_error))
            .await?
    };
    Ok(Json(serde_json::json!({
        "ok": true,
        "protocol": gswiki_engine::msp::PROTOCOL_VERSION,
        "result": result,
    })))
}

/// MSP 协议描述：版本、事件、权限要求。
///
/// 连接器在启动时读它，确认服务端语义与自己一致。
pub(super) async fn msp_protocol() -> Json<Value> {
    let events: Vec<Value> = gswiki_engine::msp::ALL_EVENTS
        .iter()
        .map(|event| {
            serde_json::json!({
                "event": event.as_str(),
                "requires_write": event.requires_write(),
            })
        })
        .collect();
    Json(serde_json::json!({
        "protocol": gswiki_engine::msp::PROTOCOL_VERSION,
        "transport": "http-json",
        "endpoint": "/api/v1/msp",
        "events": events,
    }))
}

pub(super) async fn memory_graph_stats(
    State(service): State<HttpService>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let stats =
                gswiki_engine::memory_context::compute_graph_stats(store).map_err(search_error)?;
            Ok(Json(serde_json::to_value(&stats).map_err(internal)?))
        })
        .await
}

/// 记忆关联（1 跳）
pub(super) async fn memory_relations(
    State(service): State<HttpService>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let limit = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    service
        .write(move |store| {
            let relations = gswiki_engine::memory_context::get_memory_relations(store, &id, limit)
                .map_err(search_error)?;
            Ok(Json(serde_json::json!({ "relations": relations })))
        })
        .await
}

pub(super) async fn memory_context_post(
    State(service): State<HttpService>,
    Json(request): Json<gswiki_engine::memory_context::MemoryContextRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let result = gswiki_engine::memory_context::build_context(store, request)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&result).map_err(internal)?))
        })
        .await
}

pub(super) async fn memory_inject_post(
    State(service): State<HttpService>,
    Json(request): Json<gswiki_engine::memory_inject::InjectRequest>,
) -> ApiResult<Json<Value>> {
    let registry = service.models();
    let embedder = registry.embedder.clone();
    service
        .write(move |store| {
            let result = gswiki_engine::memory_inject::inject_with_embedder(
                store,
                request,
                embedder.as_ref().map(|e| e.as_ref()),
            )
            .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&result).map_err(internal)?))
        })
        .await
}

/// 暂存状态查询
pub(super) async fn memory_staging_status(
    State(service): State<HttpService>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let status = gswiki_engine::memory_staging::status(store).map_err(search_error)?;
            Ok(Json(serde_json::to_value(&status).map_err(internal)?))
        })
        .await
}

/// 提交暂存条目
pub(super) async fn memory_staging_stage(
    State(service): State<HttpService>,
    Json(entry): Json<gswiki_engine::memory_staging::StagedEntry>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let id = gswiki_engine::memory_staging::stage(store, entry).map_err(search_error)?;
            Ok(Json(serde_json::json!({ "staged": id })))
        })
        .await
}

/// 结算暂存区
pub(super) async fn memory_staging_flush(
    State(service): State<HttpService>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let report =
                gswiki_engine::memory_staging::flush(store, "http").map_err(search_error)?;
            Ok(Json(serde_json::to_value(&report).map_err(internal)?))
        })
        .await
}

pub(super) async fn memory_due(
    State(service): State<HttpService>,
    Query(query): Query<LimitQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let limit = query.limit.unwrap_or(20).clamp(1, 50);
            let due = MemoryService::new(store).due(limit).map_err(search_error)?;
            Ok(Json(serde_json::to_value(&due).map_err(internal)?))
        })
        .await
}

pub(super) async fn memory_review(
    State(service): State<HttpService>,
    AxumPath(knowledge_id): AxumPath<String>,
    Json(request): Json<MemoryReviewRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let store = &mut *store;
            let knowledge_id = KnowledgeId::from_value(&knowledge_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let state = review_memory(
                store,
                &knowledge_id,
                request.quality,
                &request.harness_id,
                request.importance,
            )
            .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&state).map_err(internal)?))
        })
        .await
}
