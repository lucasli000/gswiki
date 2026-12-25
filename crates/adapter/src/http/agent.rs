//! Agent 端点：任务、运行、上下文、学习、设备与反馈。

use super::*;

pub(super) async fn agent_tasks() -> Json<Value> {
    Json(json!({
        "tasks": [
            {"task": "relations", "hint": "在挖掘包给出的对象间提出语义关系"},
            {"task": "summaries", "hint": "为缺少摘要的文档补写摘要"},
            {"task": "duplicates", "hint": "判断同名对象是否指同一事物"},
        ]
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct AgentRunRequest {
    task: String,
    max_calls: Option<u32>,
    max_tokens: Option<u64>,
    max_seconds: Option<u64>,
    limit: Option<u32>,
}

pub(super) async fn agent_run(
    State(service): State<HttpService>,
    Json(request): Json<AgentRunRequest>,
) -> ApiResult<Json<Value>> {
    let task = gswiki_engine::AgentTask::parse(&request.task)
        .map_err(|error| self::error(StatusCode::BAD_REQUEST, error))?;
    let registry = service.models();
    let Some(chat) = registry.chat.clone() else {
        return Err(self::error(
            StatusCode::BAD_REQUEST,
            gswiki_engine::EngineError::InvalidState(
                "no LLM provider configured; set one in the settings panel first".into(),
            ),
        ));
    };
    let budget = gswiki_engine::TaskBudget {
        max_calls: request.max_calls.unwrap_or(20),
        max_tokens: request.max_tokens.unwrap_or(200_000),
        max_seconds: request.max_seconds.unwrap_or(600),
    };
    let limit = request.limit.unwrap_or(8);
    let summary = service
        .write(move |store| {
            gswiki_engine::run_agent_task(store, chat.as_ref(), task, budget, limit)
                .map_err(search_error)
        })
        .await?;
    Ok(Json(serde_json::to_value(summary).map_err(internal)?))
}

#[derive(Debug, Deserialize)]
pub(super) struct OrganizeRequest {
    /// Task names; defaults to relations plus summaries.
    tasks: Option<Vec<String>>,
    limit: Option<u32>,
    max_calls: Option<u32>,
    max_tokens: Option<u64>,
    max_seconds: Option<u64>,
    /// Publish accepted proposals only when explicitly true; omitted and false
    /// both leave them for review. The quality gate still decides per item.
    publish: Option<bool>,
    /// Merge and prune are excluded unless this is explicitly set.
    allow_destructive: Option<bool>,
}

fn organize_policy(
    publish: Option<bool>,
    allow_destructive: Option<bool>,
    principal: &Principal,
) -> gswiki_engine::PublishPolicy {
    gswiki_engine::PublishPolicy::from_options(publish, allow_destructive)
        .with_reviewer(principal.actor())
}

pub(super) async fn agent_organize(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<OrganizeRequest>,
) -> ApiResult<Json<Value>> {
    let registry = service.models();
    let Some(chat) = registry.chat.clone() else {
        return Err(self::error(
            StatusCode::BAD_REQUEST,
            gswiki_engine::EngineError::InvalidState(
                "no LLM provider configured; set one in the settings panel first".into(),
            ),
        ));
    };
    let task_names = request
        .tasks
        .unwrap_or_else(|| vec!["relations".into(), "summaries".into()]);
    let mut tasks = Vec::new();
    for name in &task_names {
        tasks.push(
            gswiki_engine::AgentTask::parse(name)
                .map_err(|error| self::error(StatusCode::BAD_REQUEST, error))?,
        );
    }
    if tasks.is_empty() {
        return Err(self::error(
            StatusCode::BAD_REQUEST,
            gswiki_engine::EngineError::InvalidData("no tasks selected".into()),
        ));
    }
    let budget = gswiki_engine::TaskBudget {
        max_calls: request.max_calls.unwrap_or(12),
        max_tokens: request.max_tokens.unwrap_or(160_000),
        max_seconds: request.max_seconds.unwrap_or(420),
    };
    let policy = organize_policy(request.publish, request.allow_destructive, &principal);
    let limit = request.limit.unwrap_or(5);
    // [修改内容→影响范围→验证方式] 整理改用独立非独占 Store 连接在 spawn_blocking 执行，
    // 远端 LLM 等待期间不再持有 pool.writer() 全局写锁；仅限 HTTP organize 路径，由并发写测试覆盖。
    let data_root = service.root();
    let summary = tokio::task::spawn_blocking(move || {
        let mut store = Store::open(data_root).map_err(search_error)?;
        let summary = gswiki_engine::organize_knowledge(
            &mut store,
            chat.as_ref(),
            &tasks,
            budget,
            limit,
            policy,
        )
        .map_err(search_error)?;
        serde_json::to_value(&summary).map_err(internal)
    })
    .await
    .map_err(|error| internal(format!("blocking worker failed: {error}")))??;
    Ok(Json(summary))
}

#[derive(Debug, Deserialize)]
pub(super) struct AgentRunsQuery {
    limit: Option<u32>,
}

pub(super) async fn agent_runs(
    State(service): State<HttpService>,
    Query(query): Query<AgentRunsQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let runs = gswiki_engine::agent::runs(store, query.limit.unwrap_or(30))
                .map_err(search_error)?;
            Ok(Json(json!({"count": runs.len(), "runs": runs})))
        })
        .await
}

pub(super) async fn agent_run_detail(
    State(service): State<HttpService>,
    AxumPath(run_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            gswiki_engine::agent::run_detail(store, &run_id)
                .map_err(|error| self::error(StatusCode::NOT_FOUND, error))
                .map(Json)
        })
        .await
}

/// 记忆注入：给定提示词，返回有界注入块。GS Wiki 原生记忆生命周期能力。
/// 多 Agent 记忆上下文：Agent 感知 + 信任透明 + 会话连续性
/// Agent 上下文：给 LLM Bot 提供执行任务所需的记忆
pub(super) async fn agent_context_post(
    State(service): State<HttpService>,
    Json(request): Json<gswiki_engine::agent_brain::AgentContextRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let result =
                gswiki_engine::agent_brain::get_context(store, request).map_err(search_error)?;
            Ok(Json(serde_json::to_value(&result).map_err(internal)?))
        })
        .await
}

/// Agent 学习：记录执行结果，持续改进
pub(super) async fn agent_learn_post(
    State(service): State<HttpService>,
    Json(request): Json<gswiki_engine::agent_brain::AgentLearnRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let result = gswiki_engine::agent_brain::learn(store, request).map_err(search_error)?;
            Ok(Json(serde_json::to_value(&result).map_err(internal)?))
        })
        .await
}

/// 自主性统计：人类干预率
/// 设备列表
pub(super) async fn list_devices(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let devices =
                gswiki_engine::memory_context::list_devices(store).map_err(search_error)?;
            Ok(Json(serde_json::json!({ "devices": devices })))
        })
        .await
}

/// 注册设备
pub(super) async fn register_device(
    State(service): State<HttpService>,
    Json(info): Json<gswiki_engine::memory_context::DeviceInfo>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            gswiki_engine::memory_context::register_device(store, &info).map_err(search_error)?;
            Ok(Json(serde_json::json!({ "registered": true })))
        })
        .await
}

/// 会话迁移
pub(super) async fn migrate_session(
    State(service): State<HttpService>,
    Json(request): Json<serde_json::Value>,
) -> ApiResult<Json<Value>> {
    let from = request["from_device"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let to = request["to_device"].as_str().unwrap_or_default().to_owned();
    let session = request["session_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    service
        .write(move |store| {
            gswiki_engine::memory_context::migrate_session(store, &from, &to, &session)
                .map_err(search_error)?;
            Ok(Json(serde_json::json!({ "migrated": true })))
        })
        .await
}

/// Agent 学习进度
pub(super) async fn agent_learning_progress(
    State(service): State<HttpService>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let agent_id = params
        .get("agent_id")
        .cloned()
        .unwrap_or_else(|| "main".into());
    service
        .write(move |store| {
            let progress = gswiki_engine::agent_brain::compute_progress(store, &agent_id)
                .map_err(search_error)?;
            Ok(Json(serde_json::to_value(&progress).map_err(internal)?))
        })
        .await
}

/// 记忆图谱统计
/// 性能指标（监控用）
/// 用户反馈（产品改进闭环）
///
/// 反馈必须落库：只 eprintln 的话，"收到反馈"只是一句回执，
/// 用户报告的问题无法被系统性纠正。
pub(super) async fn submit_feedback(
    State(service): State<HttpService>,
    Json(feedback): Json<serde_json::Value>,
) -> ApiResult<Json<Value>> {
    let feedback_type = feedback
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("general");
    let content = feedback
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let rating = feedback.get("rating").and_then(|v| v.as_i64()).unwrap_or(0);
    let harness_id = feedback
        .get("harness_id")
        .and_then(|v| v.as_str())
        .unwrap_or("web")
        .to_owned();
    let source_ref = feedback
        .get("source_ref")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned());
    let feedback_type = feedback_type.to_owned();
    let content = content.to_owned();

    let record = service
        .write(move |store| {
            gswiki_engine::feedback::record(
                store,
                gswiki_engine::feedback::FeedbackInput {
                    harness_id,
                    feedback_type: feedback_type.clone(),
                    rating,
                    content: content.clone(),
                    source_ref,
                },
            )
            .map_err(internal)
        })
        .await?;

    Ok(Json(serde_json::json!({
        "received": true,
        "type": record.feedback_type,
        "feedback_id": record.feedback_id,
        "message": "感谢反馈！我们会持续改进。"
    })))
}

pub(super) async fn agent_autonomy_stats() -> Json<Value> {
    Json(serde_json::json!({
        "note": "自主性统计需要 agent_brain 实例持久化，当前为占位",
        "gradients": ["auto_execute", "execute_with_notification", "batch_request", "immediate_request", "reject"]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn organize_policy_binds_the_http_principal() {
        let principal = Principal::from_token(&gswiki_engine::access::AccessToken {
            token_id: "organizer".into(),
            label: "test".into(),
            scopes: vec!["admin".into()],
            created_at: "2026-01-01T00:00:00Z".into(),
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        });

        let policy = organize_policy(Some(true), None, &principal);

        assert!(policy.publish);
        assert_eq!(policy.reviewer.as_deref(), Some("remote:organizer"));
    }

    #[allow(clippy::unwrap_used, clippy::expect_used)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn agent_organize_does_not_hold_global_writer_mutex_during_llm_calls() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        {
            let mut store = service.pool.writer();
            for (index, name) in [
                "Quantum Ledger Shared",
                "Quantum Ledger Shared",
                "Quantum Ledger Shared",
            ]
            .into_iter()
            .enumerate()
            {
                gswiki_engine::CanonicalEngine::new(&mut store)
                    .publish(
                        KnowledgeId::new(),
                        gswiki_domain::CanonicalPayload::Concept {
                            name: name.into(),
                            aliases: vec![],
                            summary: "quantum ledger settlement shared retrieval token".into(),
                        },
                        None,
                        CommandControl::new(
                            "organize-lock-test",
                            "seed relation fixture",
                            &format!("organize-lock-seed-{index}"),
                        ),
                    )
                    .unwrap();
            }
            gswiki_engine::SearchService::new(&mut store)
                .ensure_index()
                .unwrap();
        }

        use futures_util::FutureExt;

        let outcome = std::panic::AssertUnwindSafe(async {
            let notify = Arc::new(tokio::sync::Notify::new());
            let mock_notify = notify.clone();
            let mock_app = axum::Router::new().route(
                "/v1/chat/completions",
                post(move || {
                    let notify = mock_notify.clone();
                    async move {
                        notify.notify_one();
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        Json(json!({
                            "choices": [{"message": {"content": "{\"relations\":[]}"}}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                        }))
                    }
                }),
            );
            let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mock_addr = mock_listener.local_addr().unwrap();
            let mock_handle = tokio::spawn(async move {
                axum::serve(mock_listener, mock_app).await.unwrap();
            });

            let mut config = gswiki_engine::model::ModelConfig::default();
            config.llm.provider = "openai".into();
            config.llm.base_url = format!("http://{mock_addr}");
            config.llm.model = "mock-chat".into();
            config.llm.timeout_ms = 15_000;
            let model_root = service.root();
            let registry = tokio::task::spawn_blocking(move || {
                gswiki_engine::model::ModelRegistry::build(config, &model_root)
            })
            .await
            .unwrap();
            *service.models.write().unwrap() = Arc::new(registry);

            let app = service.clone().router();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api_addr = listener.local_addr().unwrap();
            let api_handle = tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap();
            });

            let client = reqwest::Client::new();
            let owner_token = service.owner_token().unwrap();
            let organize_client = client.clone();
            let organize_token = owner_token.clone();
            let organize_handle = tokio::spawn(async move {
                organize_client
                    .post(format!("http://{api_addr}/api/v1/agent/organize"))
                    .bearer_auth(organize_token)
                    .json(&json!({
                        "tasks": ["relations"],
                        "limit": 1,
                        "max_calls": 1,
                        "max_seconds": 30
                    }))
                    .send()
                    .await
            });

            tokio::time::timeout(Duration::from_secs(20), notify.notified())
                .await
                .expect("mock LLM never received a chat completion request from organize");

            let started = Instant::now();
            let capture_result = tokio::time::timeout(
                Duration::from_millis(1500),
                client
                    .post(format!("http://{api_addr}/api/v1/memory/capture"))
                    .bearer_auth(&owner_token)
                    .json(&json!({
                        "content": "concurrent write while organize is waiting on remote LLM",
                        "kind": "fact",
                        "subject": "organize-lock-probe"
                    }))
                    .send(),
            )
            .await;
            let elapsed = started.elapsed();
            let capture_response = capture_result.unwrap_or_else(|_| {
                panic!(
                    "memory capture blocked for {elapsed:?} (>1500ms) while organize waited on LLM: global writer mutex was held"
                )
            });
            assert_eq!(capture_response.unwrap().status(), StatusCode::OK);
            let organize_response = organize_handle.await.unwrap().unwrap();
            assert_eq!(organize_response.status(), StatusCode::OK);
            println!("concurrent memory capture completed in {elapsed:?}");

            api_handle.abort();
            mock_handle.abort();
        })
        .catch_unwind()
        .await;

        tokio::task::spawn_blocking(move || drop(service))
            .await
            .unwrap();
        if let Err(payload) = outcome {
            std::panic::resume_unwind(payload);
        }
    }
}
