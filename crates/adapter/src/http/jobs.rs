//! 异步任务端点：创建、查询、取消与事件流。

use super::*;

/// Execute a claimed job. Handlers are idempotent where the underlying engine is
/// (maintenance/projection are rebuilds; eval appends a run row).
pub(super) fn execute_job(
    pool: &std::sync::Arc<StorePool>,
    root: &std::path::Path,
    models: &std::sync::Arc<std::sync::RwLock<std::sync::Arc<gswiki_engine::model::ModelRegistry>>>,
    job: &gswiki_engine::job::Job,
) -> gswiki_engine::Result<Value> {
    let _ = root;
    match job.kind.as_str() {
        "maintain" => {
            let mut store = pool.writer();
            let consolidation = gswiki_engine::consolidate(&mut store, false)?;
            let documents = gswiki_engine::rebuild_document_projection(&mut store)?;
            let derivation = gswiki_engine::derive_document_relations(&mut store)?;
            let signals = gswiki_engine::rebuild_signals(&mut store)?;
            let index_commit = gswiki_engine::SearchService::new(&mut store).ensure_index()?;
            Ok(json!({
                "consolidation": consolidation,
                "reading_projection": documents,
                "derivation": derivation,
                "signals": signals,
                "index_commit": index_commit,
            }))
        }
        "reproject" => {
            let mut store = pool.writer();
            let documents = gswiki_engine::rebuild_document_projection(&mut store)?;
            let derivation = gswiki_engine::derive_document_relations(&mut store)?;
            let signals = gswiki_engine::rebuild_signals(&mut store)?;
            let index_commit = gswiki_engine::SearchService::new(&mut store).ensure_index()?;
            Ok(json!({
                "reading_projection": documents,
                "derivation": derivation,
                "signals": signals,
                "index_commit": index_commit,
            }))
        }
        "vectors.rebuild" => {
            let mut store = pool.writer();
            let embedded = gswiki_engine::SearchService::new(&mut store).refresh_vectors()?;
            Ok(json!({"embedded": embedded}))
        }
        "agent.run" => {
            let registry = models.read().map(|value| value.clone()).map_err(|_| {
                gswiki_engine::EngineError::InvalidState("model registry lock poisoned".into())
            })?;
            let Some(chat) = registry.chat.clone() else {
                return Err(gswiki_engine::EngineError::InvalidState(
                    "no LLM provider configured; set one in the settings panel first".into(),
                ));
            };
            let task_name = job
                .params
                .get("task")
                .and_then(Value::as_str)
                .unwrap_or("relations");
            let task = gswiki_engine::AgentTask::parse(task_name)?;
            let budget = gswiki_engine::TaskBudget {
                max_calls: job
                    .params
                    .get("max_calls")
                    .and_then(Value::as_u64)
                    .unwrap_or(20) as u32,
                max_tokens: job
                    .params
                    .get("max_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(200_000),
                max_seconds: job
                    .params
                    .get("max_seconds")
                    .and_then(Value::as_u64)
                    .unwrap_or(600),
            };
            let limit = job.params.get("limit").and_then(Value::as_u64).unwrap_or(8) as u32;
            let mut store = pool.writer();
            let summary =
                gswiki_engine::run_agent_task(&mut store, chat.as_ref(), task, budget, limit)?;
            serde_json::to_value(summary)
                .map_err(|error| gswiki_engine::EngineError::InvalidData(error.to_string()))
        }
        "organize.publish" => {
            let registry = models.read().map(|value| value.clone()).map_err(|_| {
                gswiki_engine::EngineError::InvalidState("model registry lock poisoned".into())
            })?;
            let Some(chat) = registry.chat.clone() else {
                return Err(gswiki_engine::EngineError::InvalidState(
                    "no LLM provider configured; set one in the settings panel first".into(),
                ));
            };
            let task_names: Vec<String> = job
                .params
                .get("tasks")
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_else(|| vec!["relations".into(), "summaries".into()]);
            let mut tasks = Vec::new();
            for name in &task_names {
                tasks.push(gswiki_engine::AgentTask::parse(name)?);
            }
            let budget = gswiki_engine::TaskBudget {
                max_calls: job
                    .params
                    .get("max_calls")
                    .and_then(Value::as_u64)
                    .unwrap_or(12) as u32,
                max_tokens: job
                    .params
                    .get("max_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(160_000),
                max_seconds: job
                    .params
                    .get("max_seconds")
                    .and_then(Value::as_u64)
                    .unwrap_or(420),
            };
            let policy = gswiki_engine::PublishPolicy {
                publish: job
                    .params
                    .get("publish")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                allow_destructive: job
                    .params
                    .get("allow_destructive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                ..Default::default()
            };
            let limit = job.params.get("limit").and_then(Value::as_u64).unwrap_or(5) as u32;
            let mut store = pool.writer();
            let summary = gswiki_engine::organize_knowledge(
                &mut store,
                chat.as_ref(),
                &tasks,
                budget,
                limit,
                policy,
            )?;
            serde_json::to_value(summary)
                .map_err(|error| gswiki_engine::EngineError::InvalidData(error.to_string()))
        }
        "eval.run" => {
            let registry = models.read().map(|value| value.clone()).map_err(|_| {
                gswiki_engine::EngineError::InvalidState("model registry lock poisoned".into())
            })?;
            let embedder = registry.embedder.clone();
            let split = job
                .params
                .get("split")
                .and_then(Value::as_str)
                .unwrap_or(gswiki_engine::eval::FROZEN_SPLIT)
                .to_owned();
            let limit = job
                .params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(200) as u32;
            let mut store = pool.writer();
            let channel = gswiki_engine::eval::channel_name(&store, embedder.is_some());
            let ranker = gswiki_engine::Ranker::from_env();
            let variant = format!("{channel}-{}", ranker.as_str());
            let metrics = gswiki_engine::eval::run_evaluation(
                &mut store,
                embedder.as_ref().map(|value| value.as_ref()),
                &variant,
                &split,
                limit,
            )?;
            serde_json::to_value(metrics)
                .map_err(|error| gswiki_engine::EngineError::InvalidData(error.to_string()))
        }
        other => Err(gswiki_engine::EngineError::InvalidData(format!(
            "unknown job kind `{other}`"
        ))),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct JobCreateRequest {
    kind: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Deserialize)]
pub(super) struct JobsQuery {
    limit: Option<u32>,
    state: Option<String>,
}

pub(super) async fn job_create(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<JobCreateRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let owner = match &principal {
        Principal::Local { owner, .. } => {
            if *owner {
                "local".to_owned()
            } else {
                "local-readonly".to_owned()
            }
        }
        Principal::Remote { token_id, .. } => format!("token:{token_id}"),
    };
    let job = service
        .write(move |store| {
            gswiki_engine::job::enqueue(store, &request.kind, request.params, &owner)
                .map_err(search_error)
        })
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::to_value(job).unwrap_or(Value::Null)),
    ))
}

pub(super) async fn jobs_list(
    State(service): State<HttpService>,
    Query(query): Query<JobsQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let jobs =
                gswiki_engine::job::list(store, query.limit.unwrap_or(30), query.state.as_deref())
                    .map_err(search_error)?;
            let stats = gswiki_engine::job::stats(store).map_err(search_error)?;
            Ok(Json(
                json!({"count": jobs.len(), "jobs": jobs, "stats": stats}),
            ))
        })
        .await
}

pub(super) async fn job_detail(
    State(service): State<HttpService>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let job = gswiki_engine::job::get(store, &job_id).map_err(search_error)?;
            match job {
                Some(job) => Ok(Json(serde_json::to_value(job).unwrap_or(Value::Null))),
                None => Err(self::error(
                    StatusCode::NOT_FOUND,
                    gswiki_engine::EngineError::NotFound(format!("job {job_id}")),
                )),
            }
        })
        .await
}

pub(super) async fn job_cancel(
    State(service): State<HttpService>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    let job = service
        .write(move |store| {
            gswiki_engine::job::request_cancel(store, &job_id).map_err(search_error)
        })
        .await?;
    Ok(Json(serde_json::to_value(job).unwrap_or(Value::Null)))
}

/// Server-sent events for one job. Polling remains the portable contract (SSE cannot
/// carry the bearer token on a remote deployment); this is for the local UI and operators.
pub(super) async fn job_events(
    State(service): State<HttpService>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Sse<impl Stream<Item = std::result::Result<Event, std::convert::Infallible>>>> {
    let id = job_id.clone();
    let existing = service
        .read(move |store| gswiki_engine::job::get(store, &id).map_err(search_error))
        .await?;
    if existing.is_none() {
        return Err(self::error(
            StatusCode::NOT_FOUND,
            gswiki_engine::EngineError::NotFound(format!("job {job_id}")),
        ));
    }
    let pool = service.pool.clone();
    let stream = futures_util::stream::unfold(
        (0_u32, None::<String>, false),
        move |(attempt, last_snapshot, done)| {
            let pool = pool.clone();
            let job_id = job_id.clone();
            async move {
                if done || attempt > 3_600 {
                    return None;
                }
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_millis(1_000)).await;
                }
                let job = {
                    let store = pool.reader();
                    gswiki_engine::job::get(&store, &job_id).ok().flatten()
                };
                let job = job?;
                let terminal = matches!(job.state.as_str(), "succeeded" | "failed" | "cancelled");
                let snapshot = format!(
                    "{}|{}|{}",
                    job.state,
                    job.progress.clone().unwrap_or_default(),
                    job.error.clone().unwrap_or_default()
                );
                if last_snapshot.as_deref() == Some(snapshot.as_str()) {
                    return Some((
                        Ok(Event::default().comment("keepalive")),
                        (attempt + 1, last_snapshot, terminal),
                    ));
                }
                let data = serde_json::to_string(&job).unwrap_or_default();
                Some((
                    Ok(Event::default().event("job").data(data)),
                    (attempt + 1, Some(snapshot), terminal),
                ))
            }
        },
    );
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}
