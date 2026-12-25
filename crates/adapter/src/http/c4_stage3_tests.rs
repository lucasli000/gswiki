//! C4 / 阶段 3 HTTP 薄层契约测试（真实 loopback router + 临时库）。

use super::*;

struct RunningServer {
    addr: SocketAddr,
    service: HttpService,
    _directory: tempfile::TempDir,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_server(with_fixture: bool) -> RunningServer {
    let directory = tempfile::tempdir().unwrap();
    let service = HttpService::new(directory.path()).unwrap();
    if with_fixture {
        let mut store = service.pool.writer();
        publish_concept(&mut store, "C4 Needle Concept", "c4-publish-1");
        publish_concept(&mut store, "C4 Second Concept", "c4-publish-2");
    }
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
    RunningServer {
        addr,
        service,
        _directory: directory,
        handle,
    }
}

fn publish_concept(store: &mut Store, name: &str, operation: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    gswiki_engine::CanonicalEngine::new(store)
        .publish(
            id.clone(),
            gswiki_domain::CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: format!("{name} summary for retrieval"),
            },
            None,
            CommandControl::new("c4-test", "publish fixture", operation),
        )
        .unwrap();
    id
}

impl RunningServer {
    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn owner_token(&self) -> String {
        self.service.owner_token().unwrap()
    }
}

async fn msp_context(
    client: &reqwest::Client,
    server: &RunningServer,
    payload: Value,
    session_id: Option<&str>,
) -> (StatusCode, Value) {
    let mut envelope = json!({
        "protocol": "msp/1",
        "harness": "dsh",
        "event": "context.request",
        "payload": payload,
    });
    if let Some(session_id) = session_id {
        envelope["session_id"] = json!(session_id);
    }
    let response = client
        .post(server.url("/api/v1/msp"))
        .json(&envelope)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn msp_context_echoes_scope_persists_manifest_and_rejects_bad_session() {
    let server = start_server(true).await;
    let client = reqwest::Client::new();

    // 旧 msp 请求（无 memory_scope / operation_id 预期）仍兼容。
    let (status, legacy) = msp_context(
        &client,
        &server,
        json!({"prompt": "C4 Needle Concept"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "legacy msp failed: {legacy}");
    assert_eq!(legacy["protocol"], "msp/1");
    assert_eq!(legacy["result"]["event"], "context.request");

    let scope = json!({"scope_type": "harness", "scope_id": "dsh"});
    let (status, first) = msp_context(
        &client,
        &server,
        json!({"prompt": "C4 Needle Concept", "memory_scope": scope}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "scoped msp failed: {first}");
    let first = &first["result"];
    assert_eq!(first["memory_scope"]["scope_type"], "harness");
    assert_eq!(first["memory_scope"]["scope_id"], "dsh");
    assert!(first["operation_id"].as_str().is_some());

    let (_, second) = msp_context(
        &client,
        &server,
        json!({"prompt": "C4 Needle Concept", "memory_scope": scope}),
        None,
    )
    .await;
    let second = &second["result"];
    assert_eq!(first["decision_id"], second["decision_id"]);
    assert_ne!(first["operation_id"], second["operation_id"]);

    // reader compute 路径必须把最终 render manifest 写到库里（含 rendered_ids 对应的 item）。
    let op_id = second["operation_id"].as_str().unwrap();
    let rendered_ids: Vec<&str> = second["rendered_ids"]
        .as_array()
        .map(|items| items.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    {
        let store = server.service.pool.reader();
        let op_row: Option<(Option<String>, Option<String>)> = store
            .connection()
            .query_row(
                "SELECT scope_type, scope_id FROM canonical_memory_render_operation WHERE operation_id=?1",
                [op_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();
        assert_eq!(
            op_row,
            Some((Some("harness".into()), Some("dsh".into()))),
            "render operation manifest missing for {op_id}"
        );
        let mut statement = store
            .connection()
            .prepare("SELECT knowledge_id FROM canonical_memory_render_item WHERE operation_id=?1")
            .unwrap();
        let item_ids: Vec<String> = statement
            .query_map([op_id], |row| row.get(0))
            .unwrap()
            .filter_map(|row| row.ok())
            .collect();
        drop(statement);
        let mut expected_ids: Vec<String> = rendered_ids.iter().map(|s| s.to_string()).collect();
        expected_ids.sort();
        let mut actual_ids = item_ids;
        actual_ids.sort();
        assert_eq!(actual_ids, expected_ids);
    }

    // session scope 缺 session_id 或 session_id 不匹配都必须 400，不能 500。
    let session_scope = json!({"scope_type": "session", "scope_id": "sess-a"});
    let (status, body) = msp_context(
        &client,
        &server,
        json!({"prompt": "C4 Needle", "memory_scope": session_scope}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing session: {body}");
    let (status, body) = msp_context(
        &client,
        &server,
        json!({"prompt": "C4 Needle", "memory_scope": session_scope}),
        Some("sess-b"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "wrong session: {body}");

    // 原生 /memory/context 与 /memory/inject 传 registry embedder 且持久 manifest；session 校验同样 400。
    let ctx_resp = client
        .post(server.url("/api/v1/memory/context"))
        .bearer_auth(server.owner_token())
        .json(&json!({
            "prompt": "C4 Needle Concept",
            "memory_scope": {"scope_type": "session", "scope_id": "sess-a"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ctx_resp.status(), StatusCode::BAD_REQUEST);

    let ctx_ok = client
        .post(server.url("/api/v1/memory/context"))
        .bearer_auth(server.owner_token())
        .json(&json!({"prompt": "C4 Needle Concept"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ctx_ok.status(), StatusCode::OK);
    let ctx_body: Value = ctx_ok.json().await.unwrap();
    let ctx_op = ctx_body["operation_id"].as_str().unwrap();
    let count: i64 = server
        .service
        .pool
        .reader()
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_render_operation WHERE operation_id=?1",
            [ctx_op],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "native context render manifest must persist");
}

#[tokio::test]
async fn msp_memory_access_idempotent_exposed_applied_and_write_permission() {
    let server = start_server(true).await;
    let client = reqwest::Client::new();

    let (status, ctx) = msp_context(
        &client,
        &server,
        json!({"prompt": "C4 Needle Concept"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = &ctx["result"];
    let operation_id = result["operation_id"].as_str().unwrap();
    let decision_id = result["decision_id"].as_str().unwrap();
    let rendered_ids = result["rendered_ids"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(!rendered_ids.is_empty(), "expected rendered hits: {result}");

    let mut payload = json!({
        "action": "exposed",
        "operation_id": operation_id,
        "decision_id": decision_id,
        "knowledge_ids": rendered_ids,
    });
    if let Some(epoch) = result["rank_state_epoch"].as_u64() {
        payload["rank_state_epoch"] = json!(epoch);
    }

    // 无写权限主体（匿名 loopback 只有 Read/Search）提交 memory.access 必须 403。
    let denied = client
        .post(server.url("/api/v1/msp"))
        .json(&json!({
            "harness": "dsh",
            "event": "memory.access",
            "payload": payload,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let send_access = |extra: Value| {
        let mut body = json!({
            "harness": "dsh",
            "event": "memory.access",
            "payload": payload,
        });
        if let (Some(base), Some(patch)) = (body["payload"].as_object_mut(), extra.as_object()) {
            for (k, v) in patch {
                base.insert(k.clone(), v.clone());
            }
        }
        client
            .post(server.url("/api/v1/msp"))
            .bearer_auth(server.owner_token())
            .json(&body)
    };

    let first = send_access(json!({"action": "exposed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let first_body: Value = first.json().await.unwrap();
    assert!(first_body["result"]["inserted"].as_u64().unwrap_or(0) >= 1);

    // 同 operation 曝光重投幂等：duplicate 增加，inserted 为 0。
    let replay = send_access(json!({"action": "exposed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay_body: Value = replay.json().await.unwrap();
    assert_eq!(replay_body["result"]["inserted"], 0);
    assert!(replay_body["result"]["duplicate"].as_u64().unwrap_or(0) >= 1);

    // applied 显式提交成功。
    let applied = send_access(json!({
        "action": "applied",
        "event_id": "c4-applied-evt-1",
        "occurred_at": "2026-12-24T08:00:00Z"
    }))
    .send()
    .await
    .unwrap();
    let applied_status = applied.status();
    let applied_body: Value = applied.json().await.unwrap();
    assert_eq!(
        applied_status,
        StatusCode::OK,
        "applied failed: {applied_body}"
    );
    assert!(applied_body["result"]["inserted"].as_u64().unwrap_or(0) >= 1);
}

#[tokio::test]
async fn review_with_event_id_is_idempotent_and_legacy_review_still_works() {
    let server = start_server(false).await;
    let kid = {
        let mut store = server.service.pool.writer();
        publish_concept(&mut store, "Reviewable Concept", "review-pub-1")
    };
    let client = reqwest::Client::new();

    let scoped_review = json!({
        "quality": 4,
        "harness_id": "dsh",
        "event_id": "review-fixed-evt-1",
        "occurred_at": "2026-12-24T09:00:00Z",
        "memory_scope": {"scope_type": "harness", "scope_id": "dsh"}
    });
    let first = client
        .post(server.url(&format!("/api/v1/memory/{kid}/review")))
        .bearer_auth(server.owner_token())
        .json(&scoped_review)
        .send()
        .await
        .unwrap();
    let first_status = first.status();
    let first_body: Value = first.json().await.unwrap();
    assert_eq!(first_status, StatusCode::OK, "scoped review: {first_body}");
    assert!(first_body["due_at"].as_str().is_some(), "{first_body}");
    assert!(first_body["review_status"].is_string(), "{first_body}");

    let replay = client
        .post(server.url(&format!("/api/v1/memory/{kid}/review")))
        .bearer_auth(server.owner_token())
        .json(&scoped_review)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay_body: Value = replay.json().await.unwrap();
    assert_eq!(first_body["due_at"], replay_body["due_at"]);
    assert_eq!(first_body["review_count"], replay_body["review_count"]);

    // 无 event_id 旧请求仍 200。
    let legacy = client
        .post(server.url(&format!("/api/v1/memory/{kid}/review")))
        .bearer_auth(server.owner_token())
        .json(&json!({"quality": 3, "harness_id": "dsh"}))
        .send()
        .await
        .unwrap();
    let legacy_status = legacy.status();
    let legacy_text = legacy.text().await.unwrap();
    assert_eq!(
        legacy_status,
        StatusCode::OK,
        "legacy review failed: {legacy_text}"
    );

    // due 兼容 scope_type/scope_id 查询，响应仍是原数组形状。
    let due_scoped = client
        .get(server.url("/api/v1/memory/due?scope_type=harness&scope_id=dsh&limit=5"))
        .send()
        .await
        .unwrap();
    assert_eq!(due_scoped.status(), StatusCode::OK);
    assert!(due_scoped.json::<Value>().await.unwrap().is_array());
    let due_legacy = client
        .get(server.url("/api/v1/memory/due?limit=5"))
        .send()
        .await
        .unwrap();
    assert_eq!(due_legacy.status(), StatusCode::OK);
    assert!(due_legacy.json::<Value>().await.unwrap().is_array());
}

#[tokio::test]
async fn review_without_occurred_at_reuses_persisted_time_on_replay() {
    let server = start_server(false).await;
    let kid = {
        let mut store = server.service.pool.writer();
        publish_concept(&mut store, "Auto Timestamp Review", "review-auto-pub")
    };
    let client = reqwest::Client::new();
    let body = json!({
        "quality": 4,
        "harness_id": "dsh",
        "event_id": "review-auto-occurred-at-1"
    });
    let url = server.url(&format!("/api/v1/memory/{kid}/review"));
    let first = client
        .post(&url)
        .bearer_auth(server.owner_token())
        .json(&body)
        .send()
        .await
        .unwrap();
    let first_status = first.status();
    let first_body: Value = first.json().await.unwrap();
    assert_eq!(first_status, StatusCode::OK, "first review: {first_body}");

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;

    let second = client
        .post(&url)
        .bearer_auth(server.owner_token())
        .json(&body)
        .send()
        .await
        .unwrap();
    let second_status = second.status();
    let second_body: Value = second.json().await.unwrap();
    assert_eq!(
        second_status,
        StatusCode::OK,
        "replay review: {second_body}"
    );
    assert_eq!(first_body["repetitions"], second_body["repetitions"]);
    assert_eq!(first_body["review_count"], second_body["review_count"]);
    assert_eq!(first_body["due_at"], second_body["due_at"]);

    let store = server.service.pool.writer();
    let reviewed_rows: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_kind='reviewed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reviewed_rows, 1, "replay must not append reviewed events");
}

#[tokio::test]
async fn review_with_far_future_occurred_at_returns_400_without_state_change() {
    let server = start_server(false).await;
    let kid = {
        let mut store = server.service.pool.writer();
        publish_concept(&mut store, "Future Review", "review-future-pub")
    };
    let client = reqwest::Client::new();
    let future = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let response = client
        .post(server.url(&format!("/api/v1/memory/{kid}/review")))
        .bearer_auth(server.owner_token())
        .json(&json!({
            "quality": 5,
            "harness_id": "dsh",
            "event_id": "review-future-evt-1",
            "occurred_at": future
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let store = server.service.pool.writer();
    let reviewed_rows: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_id='review-future-evt-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reviewed_rows, 0, "future review must not write an event");
}

#[tokio::test]
async fn recall_retire_restore_is_scope_isolated_and_search_scope_filters_retired() {
    let server = start_server(false).await;
    let kid = {
        let mut store = server.service.pool.writer();
        publish_concept(&mut store, "Recall Isolation Needle", "recall-pub-1")
    };
    let client = reqwest::Client::new();
    let scope_a = json!({"scope_type": "harness", "scope_id": "scope-a"});
    let scope_b = json!({"scope_type": "harness", "scope_id": "scope-b"});

    // 退休需写权限：匿名请求不得成功。
    let unauth = client
        .post(server.url(&format!("/api/v1/memory/{kid}/recall")))
        .json(&json!({"action": "retire", "scope": scope_a, "event_id": "ret-unauth"}))
        .send()
        .await
        .unwrap();
    assert!(
        unauth.status() == StatusCode::FORBIDDEN || unauth.status() == StatusCode::UNAUTHORIZED,
        "unexpected unauth status: {}",
        unauth.status()
    );

    let retire = client
        .post(server.url(&format!("/api/v1/memory/{kid}/recall")))
        .bearer_auth(server.owner_token())
        .json(&json!({
            "action": "retire", "scope": scope_a, "event_id": "ret-evt-a1",
            "occurred_at": "2026-12-24T08:00:00Z"
        }))
        .send()
        .await
        .unwrap();
    let retire_status = retire.status();
    let retire_text = retire.text().await.unwrap();
    let retire_body: Value =
        serde_json::from_str(&retire_text).unwrap_or(Value::String(retire_text));
    assert_eq!(retire_status, StatusCode::OK, "retire: {retire_body}");
    assert_eq!(retire_body["recall_status"], "retired");

    // 参数校验：空 event_id、非法 scope、未知 action 都返回 400。
    for bad in [
        json!({"action": "retire", "scope": scope_a, "event_id": "  "}),
        json!({"action": "retire", "scope": {"scope_type": "session", "scope_id": ""}, "event_id": "e2"}),
        json!({"action": "bogus", "scope": scope_a, "event_id": "e3"}),
    ] {
        let response = client
            .post(server.url(&format!("/api/v1/memory/{kid}/recall")))
            .bearer_auth(server.owner_token())
            .json(&bad)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "bad body {bad}");
    }

    // scope-a 退休不影响 scope-b 的搜索；scope-a 搜索排除退休对象；legacy 不带 scope 不过滤该退休。
    let search_ids = |body: Value| {
        let client = client.clone();
        let url = server.url("/api/v1/search");
        async move {
            let response = client.post(url).json(&body).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let value: Value = response.json().await.unwrap();
            value["slice"]["items"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|item| {
                    item["knowledge_id"]
                        .as_str()
                        .map(|s| s.to_string())
                        .or_else(|| {
                            item["knowledge_id"]["value"]
                                .as_str()
                                .map(|s| s.to_string())
                        })
                })
                .collect::<Vec<_>>()
        }
    };
    let _ = scope_b;
    let query = "Recall Isolation Needle";
    let ids_a = search_ids(json!({"query": query, "limit": 10, "memory_scope": scope_a})).await;
    assert!(
        !ids_a.contains(&kid.to_string()),
        "scope-a search must exclude retired {kid}: {ids_a:?}"
    );
    let ids_b = search_ids(json!({"query": query, "limit": 10, "memory_scope": scope_b})).await;
    assert!(
        ids_b.contains(&kid.to_string()),
        "scope-b search must still see {kid}: {ids_b:?}"
    );
    let ids_legacy = search_ids(json!({"query": query, "limit": 10})).await;
    assert!(
        ids_legacy.contains(&kid.to_string()),
        "legacy search must remain unfiltered: {ids_legacy:?}"
    );

    // restore 恢复 scope-a。
    let restore = client
        .post(server.url(&format!("/api/v1/memory/{kid}/recall")))
        .bearer_auth(server.owner_token())
        .json(&json!({"action": "restore", "scope": scope_a, "event_id": "res-evt-a1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(restore.status(), StatusCode::OK);
    let restore_body: Value = restore.json().await.unwrap();
    assert_eq!(restore_body["recall_status"], "active");
    let ids_a_restored =
        search_ids(json!({"query": query, "limit": 10, "memory_scope": scope_a})).await;
    assert!(ids_a_restored.contains(&kid.to_string()));
}

#[tokio::test]
async fn canonical_get_includes_validity_and_unknown_for_no_window() {
    let server = start_server(false).await;
    let kid = {
        let mut store = server.service.pool.writer();
        publish_concept(&mut store, "Validity Probe Concept", "validity-pub-1")
    };
    let response = reqwest::get(format!("http://{}/api/v1/canonical/{}", server.addr, kid))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["validity"], "unknown",
        "expected unknown validity: {body}"
    );
    assert_eq!(body["identity"]["resolved"], kid.to_string());
    assert!(
        body["payload"]["value"]["name"].is_string() || body["name"].is_string(),
        "object payload missing: {body}"
    );
}

#[tokio::test]
async fn dimensions_post_ignores_self_reported_actor() {
    let server = start_server(false).await;
    let (relation_id, subject_id, token_id, plaintext) = {
        let mut store = server.service.pool.writer();
        let relation_id = KnowledgeId::new();
        let subject_id = publish_concept(&mut store, "Dim Subject", "dim-sub-1");
        let (token, plaintext) =
            gswiki_engine::access::create_token(&store, "dim-writer", &["admin".to_owned()], None)
                .unwrap();
        (relation_id, subject_id, token.token_id, plaintext)
    };
    let client = reqwest::Client::new();
    let response = client
        .post(server.url("/api/v1/dimensions"))
        .bearer_auth(&plaintext)
        .json(&json!({
            "relation_id": relation_id.to_string(),
            "subject_id": subject_id.to_string(),
            "dimension": "core:background",
            "target": {"target": "literal", "value": "background-value"},
            "actor": "forged-self-reported",
            "reason": "c4 test dimension",
            "idempotency_key": "c4-dim-actor-test-1"
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::OK, "dimensions post failed: {body}");

    let changeset_id = body["changeset_id"].as_str().unwrap().to_owned();
    let store = server.service.pool.reader();
    let actor: String = store
        .connection()
        .query_row(
            "SELECT actor FROM cleaning_changeset WHERE changeset_id=?1",
            [changeset_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        actor,
        format!("remote:{token_id}"),
        "actor must come from Principal"
    );
}

#[tokio::test]
async fn search_slice_exposed_endpoint_records_without_envelope_and_gates_write() {
    let server = start_server(true).await;
    let client = reqwest::Client::new();
    let search: Value = client
        .post(server.url("/api/v1/search"))
        .json(&json!({"query": "C4 Needle Concept", "limit": 5}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let operation_id = search["operation_id"].as_str().unwrap().to_owned();
    let knowledge_ids: Vec<Value> = search["slice"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["knowledge_id"].as_str().map(|s| json!(s)))
        .take(2)
        .collect();
    assert!(!knowledge_ids.is_empty());
    let body = json!({"knowledge_ids": knowledge_ids, "memory_scope": null});

    let denied = client
        .post(server.url(&format!("/api/v1/search/{operation_id}/exposed")))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(
        denied.status() == StatusCode::FORBIDDEN || denied.status() == StatusCode::UNAUTHORIZED,
        "anonymous exposure write should be denied, got {}",
        denied.status()
    );

    let first = client
        .post(server.url(&format!("/api/v1/search/{operation_id}/exposed")))
        .bearer_auth(server.owner_token())
        .json(&body)
        .send()
        .await
        .unwrap();
    let first_status = first.status();
    let first_text = first.text().await.unwrap();
    let first_body: Value = serde_json::from_str(&first_text).unwrap_or(Value::Null);
    assert_eq!(first_status, StatusCode::OK, "exposed failed: {first_text}");
    assert!(
        first_body.get("result").is_none(),
        "no envelope: {first_body}"
    );
    assert_eq!(first_body["inserted"], json!(knowledge_ids.len() as u64));
    assert_eq!(first_body["duplicate"], 0);

    let replay = client
        .post(server.url(&format!("/api/v1/search/{operation_id}/exposed")))
        .bearer_auth(server.owner_token())
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay_body: Value = replay.json().await.unwrap();
    assert_eq!(replay_body["inserted"], 0);
    assert_eq!(replay_body["duplicate"], json!(knowledge_ids.len() as u64));

    // 页外 ID 不计曝光，只计 ignored_unrendered。
    let outside = client
        .post(server.url(&format!("/api/v1/search/{operation_id}/exposed")))
        .bearer_auth(server.owner_token())
        .json(&json!({"knowledge_ids": ["kid_outside_slice"], "memory_scope": null}))
        .send()
        .await
        .unwrap();
    assert_eq!(outside.status(), StatusCode::OK);
    let outside_body: Value = outside.json().await.unwrap();
    assert_eq!(outside_body["inserted"], 0);
    assert_eq!(outside_body["ignored_unrendered"], 1);
}

#[tokio::test]
async fn recall_dormant_and_resume_actions_and_permissions() {
    let server = start_server(false).await;
    let kid = {
        let mut store = server.service.pool.writer();
        publish_concept(&mut store, "Dormant Target Concept", "dormant-pub-1")
    };
    let client = reqwest::Client::new();
    let scope = json!({"scope_type": "harness", "scope_id": "scope-dorm"});

    let unauth = client
        .post(server.url(&format!("/api/v1/memory/{kid}/recall")))
        .json(&json!({"action": "dormant", "scope": scope, "event_id": "dorm-unauth"}))
        .send()
        .await
        .unwrap();
    assert!(
        unauth.status() == StatusCode::FORBIDDEN || unauth.status() == StatusCode::UNAUTHORIZED,
        "anonymous dormant must not succeed: {}",
        unauth.status()
    );

    let dormant = client
        .post(server.url(&format!("/api/v1/memory/{kid}/recall")))
        .bearer_auth(server.owner_token())
        .json(&json!({"action": "dormant", "scope": scope, "event_id": "dorm-evt-1"}))
        .send()
        .await
        .unwrap();
    let dormant_status = dormant.status();
    let dormant_text = dormant.text().await.unwrap();
    let dormant_body: Value = serde_json::from_str(&dormant_text).unwrap_or(Value::Null);
    assert_eq!(
        dormant_status,
        StatusCode::OK,
        "dormant failed: {dormant_text}"
    );
    assert_eq!(dormant_body["recall_status"], "dormant");

    let resume = client
        .post(server.url(&format!("/api/v1/memory/{kid}/recall")))
        .bearer_auth(server.owner_token())
        .json(&json!({"action": "resume", "scope": scope, "event_id": "resm-evt-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resume.status(), StatusCode::OK);
    let resume_body: Value = resume.json().await.unwrap();
    assert_eq!(resume_body["recall_status"], "active");
}

#[tokio::test]
async fn canonical_get_reports_scoped_recall_status_and_null_without_query() {
    let server = start_server(false).await;
    let (retired_id, dormant_id) = {
        let mut store = server.service.pool.writer();
        (
            publish_concept(&mut store, "Global Retired Probe", "can-ret-pub-1"),
            publish_concept(&mut store, "Global Dormant Probe", "can-dorm-pub-1"),
        )
    };
    let client = reqwest::Client::new();

    for (kid, action, event_id) in [
        (&retired_id, "retire", "can-global-ret-1"),
        (&dormant_id, "dormant", "can-global-dorm-1"),
    ] {
        let response = client
            .post(server.url(&format!("/api/v1/memory/{kid}/recall")))
            .bearer_auth(server.owner_token())
            .json(&json!({
                "action": action,
                "scope": {"scope_type": "global", "scope_id": ""},
                "event_id": event_id,
                "occurred_at": "2026-12-24T10:00:00Z"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{action} global failed");
    }

    for (kid, expected) in [(&retired_id, "retired"), (&dormant_id, "dormant")] {
        let response = client
            .get(server.url(&format!(
                "/api/v1/canonical/{kid}?scope_type=global&scope_id="
            )))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, StatusCode::OK, "scoped canonical get: {body}");
        assert_eq!(body["recall_status"], expected, "{body}");
        assert_eq!(body["identity"]["resolved"], kid.to_string());
        assert!(body.get("validity").is_some(), "{body}");
        assert!(body.get("payload").is_some(), "{body}");
    }

    // 不同 scope 无 access 行，默认 active。
    let other_scope = client
        .get(server.url(&format!(
            "/api/v1/canonical/{retired_id}?scope_type=harness&scope_id=other-harness"
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(other_scope.status(), StatusCode::OK);
    let other_body: Value = other_scope.json().await.unwrap();
    assert_eq!(other_body["recall_status"], "active", "{other_body}");

    // 不带 query 参数：兼容旧响应，顶层 recall_status 为 null。
    let legacy = client
        .get(server.url(&format!("/api/v1/canonical/{retired_id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy.status(), StatusCode::OK);
    let legacy_body: Value = legacy.json().await.unwrap();
    assert!(
        legacy_body.get("recall_status").is_some_and(Value::is_null),
        "expected top-level null recall_status: {legacy_body}"
    );
    assert_eq!(legacy_body["identity"]["resolved"], retired_id.to_string());

    // 非法 scope_type 返回 400。
    let invalid = client
        .get(server.url(&format!(
            "/api/v1/canonical/{retired_id}?scope_type=bogus&scope_id=x"
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn search_exposed_then_msp_applied_replay_is_idempotent_over_http() {
    let server = start_server(true).await;
    let client = reqwest::Client::new();
    let token = server.owner_token();

    let search_resp = client
        .post(server.url("/api/v1/search"))
        .json(&json!({"query": "C4 Needle Concept", "limit": 5}))
        .send()
        .await
        .unwrap();
    assert_eq!(search_resp.status(), StatusCode::OK);
    let search: Value = search_resp.json().await.unwrap();
    let operation_id = search["operation_id"].as_str().unwrap().to_owned();
    let decision_id = search["decision_id"].as_str().unwrap().to_owned();
    let rank_state_epoch = search["rank_state_epoch"].as_u64().unwrap();
    let items = search["slice"]["items"].as_array().unwrap();
    assert!(!items.is_empty(), "expected non-empty slice: {search}");
    let first_id = items[0]["knowledge_id"].as_str().unwrap().to_owned();

    let exposed = client
        .post(server.url(&format!("/api/v1/search/{operation_id}/exposed")))
        .bearer_auth(&token)
        .json(&json!({
            "knowledge_ids": [first_id.clone(), "kno_not_in_slice"],
            "memory_scope": null
        }))
        .send()
        .await
        .unwrap();
    let exposed_status = exposed.status();
    let exposed_body: Value = exposed.json().await.unwrap();
    assert_eq!(exposed_status, StatusCode::OK, "exposed: {exposed_body}");
    assert!(
        exposed_body["inserted"].as_u64().unwrap_or(0) >= 1,
        "{exposed_body}"
    );
    assert_eq!(exposed_body["ignored_unrendered"], 1, "{exposed_body}");

    let envelope = json!({
        "protocol": "msp/1",
        "harness": "workbench",
        "event": "memory.access",
        "payload": {
            "action": "applied",
            "operation_id": operation_id,
            "decision_id": decision_id,
            "rank_state_epoch": rank_state_epoch,
            "memory_scope": null,
            "knowledge_ids": [first_id.clone()],
            "event_id": format!("http-search-applied-{operation_id}"),
            "occurred_at": "2026-12-24T10:05:00Z"
        }
    });

    let applied = client
        .post(server.url("/api/v1/msp"))
        .bearer_auth(&token)
        .json(&envelope)
        .send()
        .await
        .unwrap();
    let applied_status = applied.status();
    let applied_body: Value = applied.json().await.unwrap_or(Value::Null);
    assert_eq!(
        applied_status,
        StatusCode::OK,
        "msp applied failed: {applied_body}"
    );
    assert!(
        applied_body["result"]["inserted"].as_u64().unwrap_or(0) >= 1,
        "expected inserted >= 1: {applied_body}"
    );
    assert_eq!(applied_body["result"]["duplicate"], 0, "{applied_body}");
    assert_eq!(applied_body["result"]["ignored_unrendered"], 0);

    let (applied_events_before, epoch_before, generation_before) = {
        let store = server.service.pool.reader();
        let count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_kind='applied' AND knowledge_id=?1",
                [&first_id],
                |row| row.get(0),
            )
            .unwrap();
        let epoch = gswiki_engine::memory_event::rank_state_epoch(&store).unwrap();
        let generation =
            gswiki_engine::retrieval::retrieval_generation(store.connection()).unwrap();
        (count, epoch, generation)
    };
    assert_eq!(applied_events_before, 1);

    // 同 payload 重投：返回 duplicate，事件数与 epoch/G 均不增长。
    let replay = client
        .post(server.url("/api/v1/msp"))
        .bearer_auth(&token)
        .json(&envelope)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay_body: Value = replay.json().await.unwrap();
    assert_eq!(replay_body["result"]["inserted"], 0, "{replay_body}");
    assert!(
        replay_body["result"]["duplicate"].as_u64().unwrap_or(0) >= 1,
        "{replay_body}"
    );

    let store = server.service.pool.reader();
    let applied_events_after: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_kind='applied' AND knowledge_id=?1",
            [&first_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(applied_events_after, 1);
    assert_eq!(
        gswiki_engine::memory_event::rank_state_epoch(&store).unwrap(),
        epoch_before
    );
    assert_eq!(
        gswiki_engine::retrieval::retrieval_generation(store.connection()).unwrap(),
        generation_before
    );
}
