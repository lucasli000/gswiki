//! 记忆端点：注入、上下文、MSP、暂存、到期与复习。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct MemoryReviewRequest {
    quality: u8,
    harness_id: String,
    importance: Option<f64>,
    event_id: Option<String>,
    occurred_at: Option<String>,
    memory_scope: Option<gswiki_engine::memory_event::MemoryScope>,
}

#[derive(Debug, Deserialize)]
pub(super) struct MemoryDueQuery {
    limit: Option<u32>,
    scope_type: Option<gswiki_engine::memory_event::MemoryScopeType>,
    scope_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct MemoryRecallRequest {
    action: String,
    scope: gswiki_engine::memory_event::MemoryScope,
    event_id: String,
    occurred_at: Option<String>,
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
    // 纯只读护栏/代际查询：`guard.check` 与 `brain.changes` 只 SELECT + 纯内存计算，
    // 直接走 `service.read`（query_only=ON 读连接池），不重放 outbox、不写审计、不拿全局 writer 锁。
    if matches!(
        kind,
        gswiki_engine::msp::EventKind::GuardCheck | gswiki_engine::msp::EventKind::BrainChanges
    ) {
        let result = service
            .read(move |store| {
                gswiki_engine::msp::handle_with_embedder(store, &envelope, None)
                    .map_err(search_error)
            })
            .await?;
        return Ok(Json(serde_json::json!({
            "ok": true,
            "protocol": gswiki_engine::msp::PROTOCOL_VERSION,
            "result": result,
        })));
    }
    // R68：inject 已拆 compute+persist（与 R49 search 同构），context.request / context.pull
    // 的检索计算走 reader（多会话并发注入不再被 writer 串行阻塞），
    // 审计写回 writer 短锁。R50 的「嵌套审计写」问题由拆分根治。
    let read_only = matches!(
        kind,
        gswiki_engine::msp::EventKind::ContextRequest | gswiki_engine::msp::EventKind::ContextPull
    );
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
        let registry = service.models();
        let embedder_for_read = registry.embedder.clone();
        let prepared = service
            .read(move |store| {
                Ok(gswiki_engine::msp::handle_context_compute_with_embedder(
                    store,
                    &envelope_for_read,
                    embedder_for_read.as_ref().map(|e| e.as_ref()),
                ))
            })
            .await?;
        match prepared {
            Ok((event_result, audit)) => {
                service
                    .write(move |store| {
                        if let Some(audit) = audit {
                            gswiki_engine::SearchService::persist_audit(store, audit)
                                .map_err(search_error)?;
                        }
                        gswiki_engine::msp::persist_event_render_manifest(store, &event_result)
                            .map_err(search_error)?;
                        Ok(event_result)
                    })
                    .await?
            }
            Err(gswiki_engine::EngineError::InvalidState(message))
                if message == gswiki_engine::SearchService::NEEDS_INDEX_REBUILD =>
            {
                // 索引未建/积压：writer 一体路径（含 rebuild、embedder 与 manifest 持久化）。
                let registry = service.models();
                let embedder = registry.embedder.clone();
                service
                    .write(move |store| {
                        gswiki_engine::msp::handle_context_with_embedder(
                            store,
                            &envelope,
                            embedder.as_ref().map(|e| e.as_ref()),
                        )
                        .map_err(search_error)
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
    let registry = service.models();
    let embedder = registry.embedder.clone();
    service
        .write(move |store| {
            let result = gswiki_engine::memory_context::build_context_with_embedder(
                store,
                request,
                embedder.as_ref().map(|e| e.as_ref()),
            )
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
    Query(query): Query<MemoryDueQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let limit = query.limit.unwrap_or(20).clamp(1, 50);
            let service = MemoryService::new(store);
            let due = match (query.scope_type, query.scope_id) {
                (Some(scope_type), Some(scope_id)) => {
                    let scope =
                        gswiki_engine::memory_event::MemoryScope::new(scope_type, &scope_id)
                            .map_err(search_error)?;
                    service.due_scoped(&scope, limit).map_err(search_error)?
                }
                _ => service.due(limit).map_err(search_error)?,
            };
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
            if let Some(event_id) = request
                .event_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let scope = match request.memory_scope.clone() {
                    Some(scope) => gswiki_engine::memory_event::MemoryScope::new(
                        scope.scope_type,
                        &scope.scope_id,
                    )
                    .map_err(search_error)?,
                    None => gswiki_engine::memory_event::MemoryScope::harness(&request.harness_id)
                        .map_err(search_error)?,
                };
                let meta = gswiki_engine::ReviewMemoryMeta {
                    event_id: Some(event_id.to_owned()),
                    occurred_at: Some(match request.occurred_at.clone() {
                        Some(value) => value,
                        None => {
                            use rusqlite::OptionalExtension;
                            store
                                .connection()
                                .query_row(
                                    "SELECT occurred_at FROM canonical_memory_event_log WHERE event_id=?1",
                                    [event_id],
                                    |row| row.get::<_, Option<String>>(0),
                                )
                                .optional()
                                .map_err(|error| search_error(EngineError::Sqlite(error)))?
                                .flatten()
                                .unwrap_or_else(|| chrono::Utc::now().to_rfc3339())
                        }
                    }),
                    scope: Some(scope.clone()),
                    decision_id: None,
                };
                let state = gswiki_engine::review_memory_with_meta(
                    store,
                    &knowledge_id,
                    request.quality,
                    &request.harness_id,
                    request.importance,
                    &meta,
                )
                .map_err(search_error)?;
                let review_status = MemoryService::new(store)
                    .scoped_state(&knowledge_id, &scope)
                    .ok()
                    .flatten()
                    .map(|scoped| scoped.review_status.as_str())
                    .unwrap_or("scheduled");
                let mut body = serde_json::to_value(&state).map_err(internal)?;
                body["due_at"] = json!(state.due_at);
                body["review_status"] = json!(review_status);
                return Ok(Json(body));
            }
            let state = review_memory(
                store,
                &knowledge_id,
                request.quality,
                &request.harness_id,
                request.importance,
            )
            .map_err(search_error)?;
            let mut body = serde_json::to_value(&state).map_err(internal)?;
            body["review_status"] = json!("scheduled");
            Ok(Json(body))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct MemoryDecayRequest {
    scope: gswiki_engine::memory_event::MemoryScope,
    cooling_after_days: Option<i64>,
    dormant_after_days: Option<i64>,
    max_batch: Option<i64>,
    dry_run: Option<bool>,
}

pub(super) async fn memory_decay_post(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<MemoryDecayRequest>,
) -> ApiResult<Json<Value>> {
    if !principal.allows(crate::security::Capability::WriteProposal) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "EPERM: this principal may read memory but not apply recall decay",
        ));
    }
    service
        .write(move |store| {
            let scope = gswiki_engine::memory_event::MemoryScope::new(
                request.scope.scope_type,
                &request.scope.scope_id,
            )
            .map_err(search_error)?;
            let defaults = gswiki_engine::RecallDecayPolicy::default();
            let policy = gswiki_engine::RecallDecayPolicy {
                cooling_after_days: request
                    .cooling_after_days
                    .unwrap_or(defaults.cooling_after_days),
                dormant_after_days: request
                    .dormant_after_days
                    .unwrap_or(defaults.dormant_after_days),
                max_batch: request.max_batch.unwrap_or(defaults.max_batch),
                // 安全默认：缺省只预演，只有显式 false 才写入。
                dry_run: request.dry_run.unwrap_or(true),
            };
            let report =
                gswiki_engine::apply_recall_decay(&*store, &scope, policy, chrono::Utc::now())
                    .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&report).map_err(internal)?))
        })
        .await
}

pub(super) async fn memory_recall_post(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    AxumPath(knowledge_id): AxumPath<String>,
    Json(request): Json<MemoryRecallRequest>,
) -> ApiResult<Json<Value>> {
    if !principal.allows(crate::security::Capability::WriteProposal) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "EPERM: this principal may read memory but not change recall status",
        ));
    }
    service
        .write(move |store| {
            let store = &*store;
            let knowledge_id = KnowledgeId::from_value(&knowledge_id)
                .map_err(|e| self::error(StatusCode::BAD_REQUEST, e))?;
            let scope = gswiki_engine::memory_event::MemoryScope::new(
                request.scope.scope_type,
                &request.scope.scope_id,
            )
            .map_err(search_error)?;
            let event_id = request.event_id.trim();
            if event_id.is_empty() {
                return Err(self::error(
                    StatusCode::BAD_REQUEST,
                    "event_id must be non-empty",
                ));
            }
            let state = match request.action.as_str() {
                "retire" => gswiki_engine::retire_recall(
                    store,
                    &knowledge_id,
                    &scope,
                    event_id,
                    request.occurred_at.as_deref(),
                ),
                "restore" => gswiki_engine::restore_recall(
                    store,
                    &knowledge_id,
                    &scope,
                    event_id,
                    request.occurred_at.as_deref(),
                ),
                "dormant" => gswiki_engine::memory::set_recall_dormant(
                    store,
                    &knowledge_id,
                    &scope,
                    event_id,
                    request.occurred_at.as_deref(),
                    true,
                ),
                "resume" => gswiki_engine::memory::set_recall_dormant(
                    store,
                    &knowledge_id,
                    &scope,
                    event_id,
                    request.occurred_at.as_deref(),
                    false,
                ),
                _ => {
                    return Err(self::error(
                        StatusCode::BAD_REQUEST,
                        "action must be retire, restore, dormant or resume",
                    ));
                }
            }
            .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&state).map_err(internal)?))
        })
        .await
}

#[cfg(test)]
mod decay_tests {
    use super::*;
    use gswiki_domain::CanonicalPayload;
    use gswiki_engine::{CanonicalEngine, CommandControl};
    use std::net::SocketAddr;

    struct DecayServer {
        addr: SocketAddr,
        service: HttpService,
        _directory: tempfile::TempDir,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for DecayServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl DecayServer {
        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        fn owner_token(&self) -> String {
            self.service.owner_token().unwrap()
        }
    }

    async fn start_decay_server() -> (DecayServer, String, (String, String)) {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let (kid, ro_token, write_token) = {
            let mut store = service.pool.writer();
            let kid = KnowledgeId::new();
            CanonicalEngine::new(&mut store)
                .publish(
                    kid.clone(),
                    CanonicalPayload::Concept {
                        name: "HttpDecayNeedle concept".into(),
                        aliases: vec![],
                        summary: "HttpDecayNeedle summary for decay".into(),
                    },
                    None,
                    CommandControl::new("http-decay-test", "publish fixture", "http-decay-1"),
                )
                .unwrap();
            // 40 天前进入跟踪，默认 cooling=14 / dormant=30 下应进入 dormant。
            let old = (chrono::Utc::now() - chrono::Duration::days(40)).to_rfc3339();
            store
                .connection()
                .execute(
                    "INSERT INTO canonical_memory_access_state(
                        knowledge_id,scope_type,scope_id,recall_status,created_at,updated_at
                     ) VALUES (?1,'harness','dsh','active',?2,?2)",
                    rusqlite::params![kid.as_str(), old],
                )
                .unwrap();
            let (_, ro) = gswiki_engine::access::create_token(
                &store,
                "decay-reader",
                &["read".to_owned()],
                None,
            )
            .unwrap();
            let (_, write) = gswiki_engine::access::create_token(
                &store,
                "decay-writer",
                &["write-proposal".to_owned()],
                None,
            )
            .unwrap();
            (kid, ro, write)
        };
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
        let server = DecayServer {
            addr,
            service,
            _directory: directory,
            handle,
        };
        (server, kid.as_str().to_owned(), (ro_token, write_token))
    }

    fn status_and_epoch(server: &DecayServer, kid: &str) -> (String, i64, u64, u64) {
        let store = server.service.pool.reader();
        let status: String = store
            .connection()
            .query_row(
                "SELECT recall_status FROM canonical_memory_access_state
                 WHERE knowledge_id=?1 AND scope_type='harness' AND scope_id='dsh'",
                [kid],
                |row| row.get(0),
            )
            .unwrap();
        let events: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_memory_event_log WHERE json_extract(payload_json,'$.action')='decay'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let epoch = gswiki_engine::rank_state_epoch(&store).unwrap();
        let g = gswiki_engine::retrieval_generation(store.connection()).unwrap();
        (status, events, epoch, g)
    }

    #[tokio::test]
    async fn http_decay_default_dry_run_explicit_write_and_permissions() {
        let (server, kid, (ro_token, write_token)) = start_decay_server().await;
        let client = reqwest::Client::new();
        let endpoint = server.url("/api/v1/memory/decay");

        // 权限与 /memory/*/recall 一致：匿名 401/403；read token 403；capability 表 WriteProposal。
        assert_eq!(
            crate::capability::mutation_rule("/api/v1/memory/decay").map(|rule| rule.capability),
            Some(crate::security::Capability::WriteProposal)
        );
        let anon = client
            .post(&endpoint)
            .json(&json!({"scope": {"scope_type":"harness","scope_id":"dsh"}}))
            .send()
            .await
            .unwrap();
        assert!(
            anon.status() == StatusCode::UNAUTHORIZED || anon.status() == StatusCode::FORBIDDEN
        );
        let denied = client
            .post(&endpoint)
            .bearer_auth(&ro_token)
            .json(&json!({"scope": {"scope_type":"harness","scope_id":"dsh"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert_eq!(status_and_epoch(&server, &kid).1, 0);

        // owner token 同样具备 WriteProposal，但默认也是 dry_run 零写入。
        let owner_preview = client
            .post(&endpoint)
            .bearer_auth(server.owner_token())
            .json(&json!({"scope": {"scope_type":"harness","scope_id":"dsh"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(owner_preview.status(), StatusCode::OK);

        // 缺省 dry_run：预演返回计划变更但零落库、零 epoch/G。
        let before = status_and_epoch(&server, &kid);
        let preview = client
            .post(&endpoint)
            .bearer_auth(&write_token)
            .json(&json!({"scope": {"scope_type":"harness","scope_id":"dsh"}}))
            .send()
            .await
            .unwrap();
        let preview_status = preview.status();
        let preview_body: Value = preview.json().await.unwrap();
        assert_eq!(
            preview_status,
            StatusCode::OK,
            "preview failed: {preview_body}"
        );
        assert_eq!(preview_body["dry_run"], true);
        assert_eq!(preview_body["changes"].as_array().unwrap().len(), 1);
        assert_eq!(
            status_and_epoch(&server, &kid),
            before,
            "dry_run default must write nothing"
        );

        // 显式 dry_run:false：冷却到 cooling（传显式阈值 10/60，40 天活动年龄落在 cooling）。
        let body = json!({
            "scope": {"scope_type":"harness","scope_id":"dsh"},
            "cooling_after_days": 10,
            "dormant_after_days": 60,
            "dry_run": false
        });
        let first = client
            .post(&endpoint)
            .bearer_auth(&write_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let first_status = first.status();
        let first_body: Value = first.json().await.unwrap();
        assert_eq!(first_status, StatusCode::OK, "write failed: {first_body}");
        assert_eq!(first_body["dry_run"], false);
        assert_eq!(first_body["cooled"], 1);
        assert_eq!(status_and_epoch(&server, &kid).0, "cooling");
        assert_eq!(status_and_epoch(&server, &kid).1, 1);

        // 重投同一请求：已是 cooling 且未达 dormant，零新变更、零新事件、epoch/G 不再推进。
        let after_first = status_and_epoch(&server, &kid);
        let replay = client
            .post(&endpoint)
            .bearer_auth(&write_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let replay_body: Value = replay.json().await.unwrap();
        assert_eq!(replay_body["changes"].as_array().unwrap().len(), 0);
        assert_eq!(status_and_epoch(&server, &kid), after_first);

        // 非法参数返回 400（InvalidData -> BadRequest）。
        let invalid = client
            .post(&endpoint)
            .bearer_auth(&write_token)
            .json(&json!({"scope": {"scope_type":"harness","scope_id":"dsh"}, "cooling_after_days": 0}))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    }
}
