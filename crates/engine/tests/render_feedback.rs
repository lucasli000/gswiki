//! [修改内容→影响范围→验证方式]
//! C4 渲染清单与引用反馈集成测试（严格 TDD：先写本测试确认 RED，再实现引擎）。
//! 覆盖 schema 36 升级保留、最终 rendered_ids 清单、Context 二次截断、
//! memory.access 幂等/归属/未渲染忽略/None 与 global 隔离。

#![allow(clippy::unwrap_used)]

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, QuerySpec, ValidInterval,
};
use gswiki_engine::{
    memory_context::{self, MemoryContextRequest},
    memory_event::{rank_state_epoch, MemoryScope, MemoryScopeType},
    memory_inject::{self, inject_with_embedder, InjectRequest},
    msp::{self, Envelope, EventKind},
    render_feedback::{
        record_render_feedback, record_search_slice_exposed, RenderFeedbackAction,
        RenderFeedbackRequest,
    },
    retrieval::retrieval_generation,
    CanonicalEngine, CommandControl, EngineError, MemoryService, SearchService, Store,
};

const T1: &str = "2026-12-24T08:00:00Z";

fn publish_claim(store: &mut Store, text: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some(text.into()),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("render-feedback-test", "publish claim", id.as_str()),
        )
        .unwrap();
    id
}

fn seed_three_hits(store: &mut Store, anchor: &str) -> Vec<KnowledgeId> {
    (0..3)
        .map(|index| {
            publish_claim(
                store,
                &format!("{anchor} 第{index}项 独立记忆证据说明 编号{index}"),
            )
        })
        .collect()
}

fn inject_req(prompt: &str, max_chars: usize, scope: Option<&MemoryScope>) -> InjectRequest {
    serde_json::from_value(serde_json::json!({
        "prompt": prompt,
        "max_chars": max_chars,
        "memory_limit": 3,
        "due_limit": 0,
        "memory_scope": scope,
    }))
    .unwrap()
}

fn manifest_items(store: &Store, operation_id: &str) -> Vec<(String, String)> {
    let mut statement = store
        .connection()
        .prepare(
            "SELECT knowledge_id, revision_id FROM canonical_memory_render_item
             WHERE operation_id=?1 ORDER BY knowledge_id",
        )
        .unwrap();
    statement
        .query_map([operation_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

fn manifest_count(store: &Store) -> i64 {
    store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_render_operation",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn exposed_event_count(store: &Store, knowledge_id: &str, scope: &MemoryScope) -> i64 {
    store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log
             WHERE event_kind='exposed' AND knowledge_id=?1
               AND scope_type=?2 AND scope_id=?3",
            rusqlite::params![knowledge_id, scope.scope_type.as_str(), scope.scope_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn exposed_count(store: &Store, knowledge_id: &str, scope: &MemoryScope) -> u64 {
    MemoryService::new(store)
        .access_state(&KnowledgeId::from_value(knowledge_id).unwrap(), scope)
        .unwrap()
        .map(|state| state.exposed_count)
        .unwrap_or(0)
}

fn opened_count(store: &Store, knowledge_id: &str, scope: &MemoryScope) -> u64 {
    MemoryService::new(store)
        .access_state(&KnowledgeId::from_value(knowledge_id).unwrap(), scope)
        .unwrap()
        .map(|state| state.opened_count)
        .unwrap_or(0)
}

fn applied_count(store: &Store, knowledge_id: &str, scope: &MemoryScope) -> u64 {
    MemoryService::new(store)
        .access_state(&KnowledgeId::from_value(knowledge_id).unwrap(), scope)
        .unwrap()
        .map(|state| state.applied_count)
        .unwrap_or(0)
}

fn epoch_and_g(store: &Store) -> (u64, u64) {
    (
        rank_state_epoch(store).unwrap(),
        retrieval_generation(store.connection()).unwrap(),
    )
}

fn feedback(
    action: RenderFeedbackAction,
    operation_id: &str,
    decision_id: Option<String>,
    epoch: Option<u64>,
    scope: Option<MemoryScope>,
    ids: Vec<String>,
    event_id: Option<&str>,
) -> RenderFeedbackRequest {
    RenderFeedbackRequest {
        action,
        operation_id: operation_id.to_owned(),
        decision_id,
        rank_state_epoch: epoch,
        memory_scope: scope,
        knowledge_ids: ids,
        event_id: event_id.map(str::to_owned),
        occurred_at: Some(T1.to_owned()),
    }
}

/// 构造 3 个候选 hit、最终只渲染 2 个的 Inject，返回 (result, 第3个未渲染ID)。
fn inject_three_hits_two_rendered(
    store: &mut Store,
    anchor: &str,
    scope: Option<MemoryScope>,
) -> (memory_inject::InjectResult, String) {
    let _ = seed_three_hits(store, anchor);
    let full =
        inject_with_embedder(store, inject_req(anchor, 20_000, scope.as_ref()), None).unwrap();
    assert_eq!(
        full.hits.len(),
        3,
        "premise: three direct hits: {:?}",
        full.hits
    );
    assert_eq!(full.rendered_ids.len(), 3);
    let third_id = full.hits[2].knowledge_id.clone();
    let marker = format!("({third_id})");
    let pos = full.injection.find(&marker).unwrap();
    let line_start = full.injection[..pos].rfind('\n').unwrap();
    let budget = full.injection[..line_start].chars().count();
    let result =
        inject_with_embedder(store, inject_req(anchor, budget, scope.as_ref()), None).unwrap();
    assert_eq!(result.hits.len(), 3);
    assert_eq!(result.rendered_ids.len(), 2);
    assert!(!result.rendered_ids.contains(&third_id));
    (result, third_id)
}

#[test]
fn schema_36_upgrade_preserves_existing_access_rows_and_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let scope = MemoryScope::harness("Schema36Keeper").unwrap();
    {
        let mut store = Store::open(dir.path()).unwrap();
        let (inj, _) =
            inject_three_hits_two_rendered(&mut store, "架构迁移保留锚点", Some(scope.clone()));
        record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Exposed,
                inj.operation_id.as_deref().unwrap(),
                inj.decision_id.as_ref().map(|id| id.as_str().to_owned()),
                inj.rank_state_epoch,
                Some(scope.clone()),
                inj.rendered_ids.clone(),
                None,
            ),
        )
        .unwrap();
        store
            .connection()
            .execute_batch(
                "DROP TABLE canonical_memory_render_item;
                 DROP TABLE canonical_memory_render_operation;
                 PRAGMA user_version = 35;",
            )
            .unwrap();
    }
    let store = Store::open(dir.path()).unwrap();
    let version: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 38);
    assert_eq!(manifest_count(&store), 0);
    assert!(exposed_count(&store, &store.connection().query_row(
        "SELECT knowledge_id FROM canonical_memory_event_log WHERE event_kind='exposed' LIMIT 1",
        [], |r| r.get::<_, String>(0)).unwrap(), &scope) >= 1);
    assert!(rank_state_epoch(&store).is_ok());
}

#[test]
fn inject_manifest_stores_only_final_rendered_ids_and_compute_is_pure() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::harness("renderinject").unwrap();

    // compute-only 不写 audit/run，也不写 manifest。
    gswiki_engine::SearchService::new(&mut store)
        .rebuild_index()
        .unwrap();
    let (computed, audit) = memory_inject::inject_compute_with_embedder(
        &mut store,
        inject_req("纯计算清单不写库锚点", 20_000, Some(&scope)),
        None,
    )
    .unwrap();
    assert!(computed.operation_id.is_some());
    assert!(audit.is_some());
    assert_eq!(manifest_count(&store), 0);
    let runs: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM canonical_search_run", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(runs, 0, "compute-only must not persist search runs");

    let (inj, third_id) =
        inject_three_hits_two_rendered(&mut store, "最终渲染清单注入锚点", Some(scope.clone()));
    let operation_id = inj.operation_id.clone().unwrap();
    let mut items = manifest_items(&store, &operation_id);
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected: Vec<(String, String)> = inj
        .rendered_ids
        .iter()
        .map(|id| {
            let rev: String = store
                .connection()
                .query_row(
                    "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap();
            (id.clone(), rev)
        })
        .collect();
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(items, expected);
    assert!(!items.iter().any(|(id, _)| id == &third_id));

    // 短 prompt 没有 operation，不写 manifest。
    let short = inject_with_embedder(&mut store, inject_req("hi", 1200, None), None).unwrap();
    assert!(short.operation_id.is_none());
    assert_eq!(short.rendered_ids, Vec::<String>::new());
}

#[test]
fn context_manifest_uses_context_formatter_rendered_ids_not_primary() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::harness("rendercontext").unwrap();
    seed_three_hits(&mut store, "上下文二次截断锚点");

    let req = |budget: usize| -> MemoryContextRequest {
        serde_json::from_value(serde_json::json!({
            "prompt": "上下文二次截断锚点",
            "budget": budget,
            "memory_limit": 3,
            "memory_scope": &scope,
        }))
        .unwrap()
    };
    let full = memory_context::build_context_with_embedder(&mut store, req(20_000), None).unwrap();
    assert_eq!(full.items.len(), 3);
    assert_eq!(full.rendered_ids.len(), 3);
    let second_id = full.rendered_ids[1].clone();
    let pos = full.injection.find(&format!("({second_id})")).unwrap();
    let line_start = full.injection[..pos].rfind('\n').unwrap();
    let budget = full.injection[..line_start].chars().count();

    let truncated =
        memory_context::build_context_with_embedder(&mut store, req(budget), None).unwrap();
    assert_eq!(truncated.items.len(), 3, "primary candidates remain three");
    assert_eq!(
        truncated.rendered_ids.len(),
        1,
        "context formatter renders one"
    );
    let operation_id = truncated.operation_id.clone().unwrap();
    let items = manifest_items(&store, &operation_id);
    let mut ids: Vec<String> = items.into_iter().map(|(id, _)| id).collect();
    ids.sort();
    let mut expected = truncated.rendered_ids.clone();
    expected.sort();
    assert_eq!(ids, expected);
    assert_eq!(ids.len(), 1);

    // 旧 build_context 走 None embedder，同样持久化自身最终清单。
    let legacy = memory_context::build_context(&mut store, req(budget)).unwrap();
    assert_eq!(legacy.rendered_ids.len(), 1);
    let legacy_items = manifest_items(&store, legacy.operation_id.as_deref().unwrap());
    assert_eq!(legacy_items.len(), 1);
    assert_eq!(legacy_items[0].0, legacy.rendered_ids[0]);
}

#[test]
fn session_scope_must_match_session_id_and_msp_scope_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    seed_three_hits(&mut store, "会话范围校验锚点");
    let session_scope = MemoryScope::session("sess-1").unwrap();

    let mut missing_session = inject_req("会话范围校验锚点", 2000, Some(&session_scope));
    missing_session.session_id = None;
    assert!(matches!(
        inject_with_embedder(&mut store, missing_session, None),
        Err(EngineError::InvalidData(_))
    ));

    let mut wrong_session = inject_req("会话范围校验锚点", 2000, Some(&session_scope));
    wrong_session.session_id = Some("sess-2".into());
    assert!(matches!(
        inject_with_embedder(&mut store, wrong_session, None),
        Err(EngineError::InvalidData(_))
    ));

    let mut matching = inject_req("会话范围校验锚点", 2000, Some(&session_scope));
    matching.session_id = Some("sess-1".into());
    let ok = inject_with_embedder(&mut store, matching, None).unwrap();
    assert_eq!(ok.memory_scope.as_ref(), Some(&session_scope));

    // MSP context.request: session scope 透传 envelope.session_id。
    let env_bad = Envelope::new("dsh", EventKind::ContextRequest)
        .with_session("sess-2")
        .with_payload(serde_json::json!({
            "prompt": "会话范围校验锚点",
            "memory_scope": &session_scope,
        }));
    assert!(msp::handle(&mut store, &env_bad).is_err());

    let env_ok = Envelope::new("dsh", EventKind::ContextRequest)
        .with_session("sess-1")
        .with_payload(serde_json::json!({
            "prompt": "会话范围校验锚点",
            "memory_scope": &session_scope,
        }));
    let result = msp::handle(&mut store, &env_ok).unwrap();
    assert_eq!(result.memory_scope.as_ref(), Some(&session_scope));
    assert!(result.operation_id.is_some());
    assert_eq!(
        result.rendered_ids.len(),
        manifest_items(&store, result.operation_id.as_deref().unwrap()).len()
    );

    // None/null 均为 legacy-unscoped，非法 JSON 报错。
    let null_env = Envelope::new("dsh", EventKind::ContextRequest)
        .with_session("sess-1")
        .with_payload(serde_json::json!({"prompt": "会话范围校验锚点", "memory_scope": null}));
    assert!(msp::handle(&mut store, &null_env)
        .unwrap()
        .memory_scope
        .is_none());
    let omitted_env = Envelope::new("dsh", EventKind::ContextRequest)
        .with_payload(serde_json::json!({"prompt": "会话范围校验锚点"}));
    assert!(msp::handle(&mut store, &omitted_env)
        .unwrap()
        .memory_scope
        .is_none());
    let bad_env = Envelope::new("dsh", EventKind::ContextRequest).with_payload(
        serde_json::json!({"prompt": "会话范围校验锚点", "memory_scope": {"scope_type": "bogus"}}),
    );
    assert!(matches!(
        msp::handle(&mut store, &bad_env),
        Err(EngineError::InvalidData(_))
    ));
}

#[test]
fn exposed_feedback_is_idempotent_and_new_operation_counts_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::agent("c4-exposed-agent").unwrap();
    let (inj, _) =
        inject_three_hits_two_rendered(&mut store, "曝光幂等反馈锚点", Some(scope.clone()));
    let op = inj.operation_id.clone().unwrap();
    let decision = inj.decision_id.as_ref().map(|id| id.as_str().to_owned());
    let req = feedback(
        RenderFeedbackAction::Exposed,
        &op,
        decision.clone(),
        inj.rank_state_epoch,
        Some(scope.clone()),
        inj.rendered_ids.clone(),
        None,
    );

    let before = epoch_and_g(&store);
    let first = record_render_feedback(&store, &req).unwrap();
    assert_eq!(
        (first.inserted, first.duplicate, first.ignored_unrendered),
        (2, 0, 0)
    );
    assert_eq!(epoch_and_g(&store), before, "普通 exposed 不推 epoch/G");
    for id in &inj.rendered_ids {
        assert_eq!(exposed_count(&store, id, &scope), 1);
        assert_eq!(exposed_event_count(&store, id, &scope), 1);
        let evidence: String = store
            .connection()
            .query_row(
                "SELECT json_extract(payload_json,'$.evidence') FROM canonical_memory_event_log
                 WHERE knowledge_id=?1 AND event_kind='exposed'",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(evidence, "render_manifest_v1");
    }

    let replay = record_render_feedback(&store, &req).unwrap();
    assert_eq!(
        (replay.inserted, replay.duplicate, replay.ignored_unrendered),
        (0, 2, 0)
    );
    assert_eq!(epoch_and_g(&store), before);
    for id in &inj.rendered_ids {
        assert_eq!(exposed_count(&store, id, &scope), 1);
        assert_eq!(exposed_event_count(&store, id, &scope), 1);
    }

    // 相同查询新请求：新 operation、同 decision，可再记一次曝光。
    let second_inj = inject_with_embedder(
        &mut store,
        inject_req("曝光幂等反馈锚点", 20_000, Some(&scope)),
        None,
    )
    .unwrap();
    let op2 = second_inj.operation_id.clone().unwrap();
    assert_ne!(op2, op);
    assert_eq!(second_inj.decision_id, inj.decision_id);
    let second = record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            &op2,
            decision,
            second_inj.rank_state_epoch,
            Some(scope.clone()),
            second_inj.rendered_ids.clone(),
            None,
        ),
    )
    .unwrap();
    assert_eq!(second.inserted as usize, second_inj.rendered_ids.len());
    for id in &inj.rendered_ids {
        assert_eq!(exposed_count(&store, id, &scope), 2);
        assert_eq!(exposed_event_count(&store, id, &scope), 2);
    }
}

#[test]
fn unrendered_third_id_is_ignored_without_exposure_or_batch_failure() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::harness("unrendered").unwrap();
    let (inj, third_id) =
        inject_three_hits_two_rendered(&mut store, "未渲染忽略反馈锚点", Some(scope.clone()));
    let op = inj.operation_id.clone().unwrap();
    let decision = inj.decision_id.as_ref().map(|id| id.as_str().to_owned());

    let mut ids = inj.rendered_ids.clone();
    ids.push(third_id.clone());
    let out = record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            &op,
            decision,
            None,
            Some(scope.clone()),
            ids,
            None,
        ),
    )
    .unwrap();
    assert_eq!(
        (out.inserted, out.duplicate, out.ignored_unrendered),
        (2, 0, 1)
    );
    assert_eq!(exposed_count(&store, &third_id, &scope), 0);
    assert_eq!(exposed_event_count(&store, &third_id, &scope), 0);
}

#[test]
fn opened_and_applied_require_prior_exposure_and_are_atomic_and_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::harness("feedback-open").unwrap();
    let (inj, _) =
        inject_three_hits_two_rendered(&mut store, "打开应用归属反馈锚点", Some(scope.clone()));
    let op = inj.operation_id.clone().unwrap();
    let decision = inj.decision_id.as_ref().map(|id| id.as_str().to_owned());
    let id_a = inj.rendered_ids[0].clone();
    let id_b = inj.rendered_ids[1].clone();

    // 未 exposed 直接 opened 拒绝。
    assert!(record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Opened,
            &op,
            decision.clone(),
            None,
            Some(scope.clone()),
            vec![id_a.clone()],
            Some("open-no-expose")
        ),
    )
    .is_err());

    record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            &op,
            decision.clone(),
            None,
            Some(scope.clone()),
            vec![id_a.clone()],
            None,
        ),
    )
    .unwrap();

    // event_id 必填非空。
    assert!(record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Opened,
            &op,
            decision.clone(),
            None,
            Some(scope.clone()),
            vec![id_a.clone()],
            Some("   ")
        ),
    )
    .is_err());
    assert!(record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Opened,
            &op,
            decision.clone(),
            None,
            Some(scope.clone()),
            vec![id_a.clone()],
            None
        ),
    )
    .is_err());

    let before_open = epoch_and_g(&store);
    let open_req = feedback(
        RenderFeedbackAction::Opened,
        &op,
        decision.clone(),
        None,
        Some(scope.clone()),
        vec![id_a.clone()],
        Some("caller-open-1"),
    );
    let first = record_render_feedback(&store, &open_req).unwrap();
    assert_eq!((first.inserted, first.duplicate), (1, 0));
    let after_open = epoch_and_g(&store);
    assert_eq!(after_open.0, before_open.0 + 1, "opened 推进 rank epoch");
    assert!(after_open.1 > before_open.1, "opened 推进 retrieval G");

    let replay = record_render_feedback(&store, &open_req).unwrap();
    assert_eq!((replay.inserted, replay.duplicate), (0, 1));
    assert_eq!(epoch_and_g(&store), after_open, "opened 重投不推进 epoch/G");
    assert_eq!(opened_count(&store, &id_a, &scope), 1);

    // B 在 manifest 但未 exposed：整批 [A, B] 必须回滚，A 计数不变。
    assert!(record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Opened,
            &op,
            decision.clone(),
            None,
            Some(scope.clone()),
            vec![id_a.clone(), id_b.clone()],
            Some("caller-open-batch")
        ),
    )
    .is_err());
    assert_eq!(opened_count(&store, &id_a, &scope), 1);
    assert_eq!(opened_count(&store, &id_b, &scope), 0);

    // Applied 同理：未 exposed 的 B 拒绝，已 exposed 的 A 成功。
    assert!(record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Applied,
            &op,
            decision.clone(),
            None,
            Some(scope.clone()),
            vec![id_b.clone()],
            Some("caller-apply-b")
        ),
    )
    .is_err());
    let applied = record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Applied,
            &op,
            decision,
            None,
            Some(scope.clone()),
            vec![id_a.clone()],
            Some("caller-apply-a"),
        ),
    )
    .unwrap();
    assert_eq!(applied.inserted, 1);
}

#[test]
fn wrong_decision_scope_epoch_rejected_and_none_isolated_from_global() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    seed_three_hits(&mut store, "范围决策纪元校验锚点");

    // legacy None manifest
    let legacy = inject_with_embedder(
        &mut store,
        inject_req("范围决策纪元校验锚点", 20_000, None),
        None,
    )
    .unwrap();
    let op = legacy.operation_id.clone().unwrap();
    let decision = legacy.decision_id.as_ref().map(|id| id.as_str().to_owned());

    assert!(
        record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Exposed,
                &op,
                None,
                None,
                None,
                vec![legacy.rendered_ids[0].clone()],
                None
            ),
        )
        .is_err(),
        "decision_id 必须 Some"
    );
    assert!(record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            &op,
            Some("dec_wrong".into()),
            None,
            None,
            vec![legacy.rendered_ids[0].clone()],
            None
        ),
    )
    .is_err());
    assert!(record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            &op,
            decision.clone(),
            Some(legacy.rank_state_epoch.unwrap_or(0) + 999),
            None,
            vec![legacy.rendered_ids[0].clone()],
            None
        ),
    )
    .is_err());
    assert!(
        record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Exposed,
                &op,
                decision.clone(),
                None,
                Some(MemoryScope::global()),
                vec![legacy.rendered_ids[0].clone()],
                None
            ),
        )
        .is_err(),
        "None manifest 不接受 global scope 请求"
    );
    assert!(
        record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Exposed,
                "op_nonexistent",
                decision.clone(),
                None,
                None,
                vec![legacy.rendered_ids[0].clone()],
                None
            ),
        )
        .is_err(),
        "不存在的 manifest 拒绝"
    );

    // None manifest 正常写入 legacy，不污染 harness scope。
    let legacy_ok = record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            &op,
            decision.clone(),
            None,
            None,
            vec![legacy.rendered_ids[0].clone()],
            None,
        ),
    )
    .unwrap();
    assert_eq!(legacy_ok.inserted, 1);
    assert_eq!(
        exposed_count(&store, &legacy.rendered_ids[0], &MemoryScope::global()),
        1
    );
    assert_eq!(
        exposed_count(
            &store,
            &legacy.rendered_ids[0],
            &MemoryScope::harness("none-scope").unwrap()
        ),
        0
    );

    // 显式 global manifest 拒绝 None scope 请求。
    let global_scope = MemoryScope::global();
    let global_inj = inject_with_embedder(
        &mut store,
        inject_req("范围决策纪元校验锚点", 20_000, Some(&global_scope)),
        None,
    )
    .unwrap();
    assert!(
        record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Exposed,
                global_inj.operation_id.as_deref().unwrap(),
                global_inj
                    .decision_id
                    .as_ref()
                    .map(|id| id.as_str().to_owned()),
                None,
                None,
                vec![global_inj.rendered_ids[0].clone()],
                None,
            ),
        )
        .is_err(),
        "global manifest 不接受 None scope 请求"
    );

    // epoch None 允许（仅 Some 校验）。
    let ok = record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            global_inj.operation_id.as_deref().unwrap(),
            global_inj
                .decision_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            None,
            Some(global_scope.clone()),
            vec![global_inj.rendered_ids[0].clone()],
            None,
        ),
    )
    .unwrap();
    assert_eq!(ok.inserted, 1);

    // 其他 harness scope 与 session scope 同样精确隔离。
    let harness_scope = MemoryScope::harness("scope-h").unwrap();
    let scoped_inj = inject_with_embedder(
        &mut store,
        inject_req("范围决策纪元校验锚点", 20_000, Some(&harness_scope)),
        None,
    )
    .unwrap();
    assert!(record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            scoped_inj.operation_id.as_deref().unwrap(),
            scoped_inj
                .decision_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            None,
            Some(MemoryScope::new(MemoryScopeType::Harness, "scope-other").unwrap()),
            vec![scoped_inj.rendered_ids[0].clone()],
            None,
        ),
    )
    .is_err());
}

#[test]
fn msp_memory_access_event_contract_and_handle() {
    assert_eq!(EventKind::MemoryAccess.as_str(), "memory.access");
    assert_eq!(
        EventKind::parse("memory.access"),
        Some(EventKind::MemoryAccess)
    );
    assert!(EventKind::MemoryAccess.requires_write());
    assert_eq!(msp::ALL_EVENTS.len(), 11);

    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::harness("msp-access").unwrap();
    let (inj, third_id) =
        inject_three_hits_two_rendered(&mut store, "MSP访问事件反馈锚点", Some(scope.clone()));
    let op = inj.operation_id.clone().unwrap();
    let decision = inj
        .decision_id
        .as_ref()
        .map(|id| id.as_str().to_owned())
        .unwrap();
    let mut ids = inj.rendered_ids.clone();
    ids.push(third_id);

    let env = Envelope::new("dsh", EventKind::MemoryAccess).with_payload(serde_json::json!({
        "action": "exposed",
        "operation_id": op,
        "decision_id": decision,
        "rank_state_epoch": inj.rank_state_epoch,
        "memory_scope": scope,
        "knowledge_ids": ids,
    }));
    let result = msp::handle(&mut store, &env).unwrap();
    assert_eq!(result.event, "memory.access");
    assert_eq!(
        (result.inserted, result.duplicate, result.ignored_unrendered),
        (2, 0, 1)
    );

    let again = msp::handle(&mut store, &env).unwrap();
    assert_eq!(
        (again.inserted, again.duplicate, again.ignored_unrendered),
        (0, 2, 1)
    );
}

#[test]
fn msp_memory_access_rejects_non_u64_rank_state_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let (inj, _) = inject_three_hits_two_rendered(&mut store, "纪元类型校验锚点", None);
    let op = inj.operation_id.clone().unwrap();
    let decision = inj
        .decision_id
        .as_ref()
        .map(|id| id.as_str().to_owned())
        .unwrap();
    let id0 = inj.rendered_ids[0].clone();

    for bad_epoch in [
        serde_json::json!("3"),
        serde_json::json!(-1),
        serde_json::json!(true),
    ] {
        let env = Envelope::new("dsh", EventKind::MemoryAccess).with_payload(serde_json::json!({
            "action": "exposed",
            "operation_id": op,
            "decision_id": decision,
            "rank_state_epoch": bad_epoch,
            "knowledge_ids": [id0],
        }));
        assert!(matches!(
            msp::handle(&mut store, &env),
            Err(EngineError::InvalidData(_))
        ));
    }

    // null 与缺省仍按 None 处理，可正常记录。
    for extra in [
        serde_json::json!({"rank_state_epoch": null}),
        serde_json::json!({}),
    ] {
        let mut payload = serde_json::json!({
            "action": "exposed",
            "operation_id": op,
            "decision_id": decision,
            "knowledge_ids": [id0],
        });
        if let Some(v) = extra.get("rank_state_epoch") {
            payload["rank_state_epoch"] = v.clone();
        }
        let env = Envelope::new("dsh", EventKind::MemoryAccess).with_payload(payload);
        let out = msp::handle(&mut store, &env).unwrap();
        assert_eq!(out.inserted + out.duplicate, 1);
    }
}

#[test]
fn reference_opened_applied_require_same_operation_exposure() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let anchor = "跨操作曝光归属锚点";
    seed_three_hits(&mut store, anchor);
    let full = inject_with_embedder(&mut store, inject_req(anchor, 20_000, None), None).unwrap();
    let third_id = full.hits[2].knowledge_id.clone();
    let pos = full.injection.find(&format!("({third_id})")).unwrap();
    let budget = full.injection[..full.injection[..pos].rfind('\n').unwrap()]
        .chars()
        .count();

    let op1 = inject_with_embedder(&mut store, inject_req(anchor, budget, None), None).unwrap();
    let op2 = inject_with_embedder(&mut store, inject_req(anchor, budget, None), None).unwrap();
    let id1 = op1.operation_id.clone().unwrap();
    let id2 = op2.operation_id.clone().unwrap();
    assert_ne!(id1, id2);
    assert_eq!(op1.decision_id, op2.decision_id);
    assert_eq!(op1.rendered_ids, op2.rendered_ids);
    let id_a = op1.rendered_ids[0].clone();
    let decision = op1.decision_id.as_ref().map(|d| d.as_str().to_owned());
    let event_scope = MemoryScope::global();

    // op1 曝光 A，op2 尚未曝光 A。
    record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            &id1,
            decision.clone(),
            None,
            None,
            vec![id_a.clone()],
            None,
        ),
    )
    .unwrap();

    assert!(
        record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Opened,
                &id2,
                decision.clone(),
                None,
                None,
                vec![id_a.clone()],
                Some("cross-op-open")
            ),
        )
        .is_err(),
        "同 decision 但不同 operation 的曝光不能支撑 op2 opened"
    );
    assert!(
        record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Applied,
                &id2,
                decision.clone(),
                None,
                None,
                vec![id_a.clone()],
                Some("cross-op-apply")
            ),
        )
        .is_err(),
        "同 decision 但不同 operation 的曝光不能支撑 op2 applied"
    );
    assert_eq!(opened_count(&store, &id_a, &event_scope), 0);

    // 补 op2 曝光后成功。
    record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            &id2,
            decision.clone(),
            None,
            None,
            vec![id_a.clone()],
            None,
        ),
    )
    .unwrap();
    assert_eq!(
        record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Opened,
                &id2,
                decision.clone(),
                None,
                None,
                vec![id_a.clone()],
                Some("same-op-open")
            ),
        )
        .unwrap()
        .inserted,
        1
    );
    assert_eq!(
        record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Applied,
                &id2,
                decision,
                None,
                None,
                vec![id_a.clone()],
                Some("same-op-apply")
            ),
        )
        .unwrap()
        .inserted,
        1
    );
}

#[test]
fn opened_applied_require_non_empty_occurred_at_without_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::harness("occurred-at").unwrap();
    let (inj, _) =
        inject_three_hits_two_rendered(&mut store, "发生时间必填校验锚点", Some(scope.clone()));
    let op = inj.operation_id.clone().unwrap();
    let decision = inj.decision_id.as_ref().map(|d| d.as_str().to_owned());
    let id_a = inj.rendered_ids[0].clone();

    // Exposed 允许 occurred_at=None。
    record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Exposed,
            &op,
            decision.clone(),
            None,
            Some(scope.clone()),
            vec![id_a.clone()],
            None,
        ),
    )
    .unwrap();

    let before = epoch_and_g(&store);
    for bad_ts in [None, Some("   "), Some("not-a-timestamp")] {
        for action in [RenderFeedbackAction::Opened, RenderFeedbackAction::Applied] {
            let mut req = feedback(
                action,
                &op,
                decision.clone(),
                None,
                Some(scope.clone()),
                vec![id_a.clone()],
                Some("ts-check"),
            );
            req.occurred_at = bad_ts.map(str::to_owned);
            assert!(matches!(
                record_render_feedback(&store, &req),
                Err(EngineError::InvalidData(_))
            ));
        }
    }
    assert_eq!(opened_count(&store, &id_a, &scope), 0);
    assert_eq!(
        epoch_and_g(&store),
        before,
        "非法 occurred_at 不得写 opened_count/epoch/G"
    );
}

#[test]
fn manifest_replay_is_idempotent_and_conflict_is_rejected_without_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::harness("manifest-conflict").unwrap();
    let (inj, _) =
        inject_three_hits_two_rendered(&mut store, "清单防覆盖冲突锚点", Some(scope.clone()));
    let op = inj.operation_id.clone().unwrap();
    let before_items = manifest_items(&store, &op);

    // 完全相同重放幂等 Ok。
    gswiki_engine::persist_render_manifest_for_inject(&store, &inj).unwrap();
    assert_eq!(manifest_items(&store, &op), before_items);

    // items 不同（空集合）拒绝且不改原行。
    let mut fewer = inj.clone();
    fewer.rendered_ids = Vec::new();
    assert!(gswiki_engine::persist_render_manifest_for_inject(&store, &fewer).is_err());
    assert_eq!(manifest_items(&store, &op), before_items);

    // header epoch 不同拒绝且不改原 header。
    let mut epoch_diff = inj.clone();
    epoch_diff.rank_state_epoch = Some(epoch_diff.rank_state_epoch.unwrap_or(0) + 99);
    assert!(gswiki_engine::persist_render_manifest_for_inject(&store, &epoch_diff).is_err());

    // header scope 不同拒绝。
    let mut scope_diff = inj.clone();
    scope_diff.memory_scope = None;
    assert!(gswiki_engine::persist_render_manifest_for_inject(&store, &scope_diff).is_err());

    let stored_epoch: Option<i64> = store
        .connection()
        .query_row(
            "SELECT rank_state_epoch FROM canonical_memory_render_operation WHERE operation_id=?1",
            [&op],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_epoch, inj.rank_state_epoch.map(|v| v as i64));
}

#[test]
fn search_slice_exposure_supports_unscoped_applied_feedback_and_manifest_union() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let anchor = "网页搜索采用统一锚点";
    seed_three_hits(&mut store, anchor);
    gswiki_engine::SearchService::new(&mut store)
        .rebuild_index()
        .unwrap();
    let outcome = SearchService::new(&mut store)
        .search(QuerySpec::for_text(anchor, 2))
        .unwrap();
    assert!(outcome.memory_scope.is_none());
    let op = outcome.operation_id.as_str().to_owned();
    let decision = outcome.decision_id.as_ref().unwrap().as_str().to_owned();
    let id_a = outcome.slice.items[0].knowledge_id.as_str().to_owned();
    let id_b = outcome.slice.items[1].knowledge_id.as_str().to_owned();

    let exposed =
        record_search_slice_exposed(&store, &op, None, std::slice::from_ref(&id_a), Some(T1))
            .unwrap();
    assert_eq!((exposed.inserted, exposed.duplicate), (1, 0));

    // 只为本次曝光集合补齐 manifest item，未曝光的 slice 内 id_b 不进入 manifest。
    let items = manifest_items(&store, &op);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].0, id_a);
    let (header_decision, header_epoch, scope_type, scope_id): (
        String,
        i64,
        Option<String>,
        Option<String>,
    ) = store
        .connection()
        .query_row(
            "SELECT decision_id,rank_state_epoch,scope_type,scope_id
             FROM canonical_memory_render_operation WHERE operation_id=?1",
            [&op],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(header_decision, decision);
    assert_eq!(header_epoch, 0);
    assert_eq!(scope_type, None);
    assert_eq!(scope_id, None);

    let apply_req = feedback(
        RenderFeedbackAction::Applied,
        &op,
        Some(decision.clone()),
        Some(0),
        None,
        vec![id_a.clone()],
        Some("web-search-apply-a"),
    );
    let before_apply = epoch_and_g(&store);
    let applied = record_render_feedback(&store, &apply_req).unwrap();
    assert_eq!((applied.inserted, applied.duplicate), (1, 0));
    let after_apply = epoch_and_g(&store);
    assert_eq!(applied_count(&store, &id_a, &MemoryScope::global()), 1);

    let replay = record_render_feedback(&store, &apply_req).unwrap();
    assert_eq!((replay.inserted, replay.duplicate), (0, 1));
    assert_eq!(applied_count(&store, &id_a, &MemoryScope::global()), 1);
    assert_eq!(epoch_and_g(&store), after_apply);
    assert_ne!(after_apply, before_apply);

    // id_b 未在曝光清单，Applied 拒绝且不写计数。
    assert!(record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Applied,
            &op,
            Some(decision),
            Some(0),
            None,
            vec![id_b.clone()],
            Some("web-search-apply-b"),
        ),
    )
    .is_err());
    assert_eq!(applied_count(&store, &id_b, &MemoryScope::global()), 0);
}

#[test]
fn search_slice_exposure_scoped_applied_matches_manifest_scope_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope_a = MemoryScope::harness("searchScopeA").unwrap();
    let scope_b = MemoryScope::harness("searchScopeB").unwrap();
    seed_three_hits(&mut store, "网页 scoped 采用锚点");
    gswiki_engine::SearchService::new(&mut store)
        .rebuild_index()
        .unwrap();
    let outcome = SearchService::new(&mut store)
        .with_memory_scope(scope_a.clone())
        .unwrap()
        .search(QuerySpec::for_text("网页 scoped 采用锚点", 2))
        .unwrap();
    let op = outcome.operation_id.as_str().to_owned();
    let decision = outcome.decision_id.as_ref().unwrap().as_str().to_owned();
    let id_a = outcome.slice.items[0].knowledge_id.as_str().to_owned();

    record_search_slice_exposed(
        &store,
        &op,
        Some(&scope_a),
        std::slice::from_ref(&id_a),
        Some(T1),
    )
    .unwrap();
    assert_eq!(
        manifest_items(&store, &op).len(),
        1,
        "scoped search 写 manifest item"
    );

    for wrong in [Some(scope_b), None] {
        assert!(record_render_feedback(
            &store,
            &feedback(
                RenderFeedbackAction::Applied,
                &op,
                Some(decision.clone()),
                outcome.rank_state_epoch,
                wrong,
                vec![id_a.clone()],
                Some("scoped-apply-wrong"),
            ),
        )
        .is_err());
    }
    let ok = record_render_feedback(
        &store,
        &feedback(
            RenderFeedbackAction::Applied,
            &op,
            Some(decision),
            outcome.rank_state_epoch,
            Some(scope_a.clone()),
            vec![id_a.clone()],
            Some("scoped-apply-ok"),
        ),
    )
    .unwrap();
    assert_eq!(ok.inserted, 1);
    assert_eq!(applied_count(&store, &id_a, &scope_a), 1);
}
