//! [修改内容→影响范围→验证方式]
//! Web 搜索页 DOM 曝光回报（record_search_slice_exposed）集成测试（严格 TDD）。
//! 验证：仅 slice 内 ID 落库、非 slice 计 ignored_unrendered、重投幂等、
//! revision 取自服务端 slice、exposed 不推 epoch/G、新 operation 可再曝光、
//! scope None 落 global、scoped decision 跨 scope 拒绝。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, QuerySpec, ValidInterval,
};
use gswiki_engine::{
    rank_state_epoch, render_feedback::record_search_slice_exposed,
    retrieval::retrieval_generation, CanonicalEngine, CommandControl, EngineError, MemoryScope,
    MemoryService, SearchService, Store,
};

const T1: &str = "2026-12-24T09:00:00Z";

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
            CommandControl::new("search-exposure-test", "publish claim", id.as_str()),
        )
        .unwrap();
    id
}

fn seed_and_search(
    store: &mut Store,
    anchor: &str,
    scope: Option<&MemoryScope>,
) -> (gswiki_engine::SearchOutcome, KnowledgeId) {
    let ids: Vec<KnowledgeId> = (0..4)
        .map(|index| {
            publish_claim(
                store,
                &format!("{anchor} 第{index}项 独立记忆证据说明 编号{index}"),
            )
        })
        .collect();
    // 额外发布一个可能不在 slice 中的合法知识对象（由 limit 截断）。
    let outside = publish_claim(
        store,
        format!("{anchor}outside 完全独立的另一条知识").as_str(),
    );
    let query = QuerySpec::for_text(anchor, 2);
    let mut service = SearchService::new(store);
    if let Some(scope) = scope {
        service = service.with_memory_scope(scope.clone()).unwrap();
    }
    let outcome = service.search(query).unwrap();
    assert_eq!(outcome.slice.items.len(), 2, "slice must page to 2 items");
    let slice_ids: Vec<&str> = outcome
        .slice
        .items
        .iter()
        .map(|item| item.knowledge_id.as_str())
        .collect();
    assert!(ids.iter().any(|id| slice_ids.contains(&id.as_str())));
    (outcome, outside)
}

fn exposed_count(store: &Store, knowledge_id: &str, scope: &MemoryScope) -> u64 {
    MemoryService::new(store)
        .access_state(&KnowledgeId::from_value(knowledge_id).unwrap(), scope)
        .unwrap()
        .map(|state| state.exposed_count)
        .unwrap_or(0)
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

fn epoch_and_g(store: &Store) -> (u64, u64) {
    (
        rank_state_epoch(store).unwrap(),
        retrieval_generation(store.connection()).unwrap(),
    )
}

#[test]
fn web_search_slice_exposure_intersects_slice_is_idempotent_and_reexposes_on_new_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::harness("SearchExposureWeb").unwrap();
    let (outcome, outside_id) = seed_and_search(&mut store, "网页曝光切片锚点", Some(&scope));
    let op1 = outcome.operation_id.as_str().to_owned();

    let id_a = outcome.slice.items[0].knowledge_id.as_str().to_owned();
    let id_b = outcome.slice.items[1].knowledge_id.as_str().to_owned();
    let outside_str = outside_id.as_str().to_owned();
    let fake_str = KnowledgeId::new().as_str().to_owned();

    // 1) 部分 slice IDs + 不在 slice 的 ID（含真实知识但不在本页的 outside）。
    let before = epoch_and_g(&store);
    let first = record_search_slice_exposed(
        &store,
        &op1,
        Some(&scope),
        &[id_a.clone(), outside_str.clone(), fake_str.clone()],
        Some(T1),
    )
    .unwrap();
    assert_eq!(
        (first.inserted, first.duplicate, first.ignored_unrendered),
        (1, 0, 2)
    );
    assert_eq!(epoch_and_g(&store), before, "exposed 不推 epoch/G");
    assert_eq!(exposed_count(&store, &id_a, &scope), 1);
    assert_eq!(exposed_count(&store, &id_b, &scope), 0);

    // 不在 slice 的 ID 零事件、零计数。
    for other in [&outside_str, &fake_str] {
        assert_eq!(exposed_event_count(&store, other, &scope), 0);
        assert_eq!(exposed_count(&store, other, &scope), 0);
    }

    // revision 与 decision/scope/evidence 均取服务端持久 slice/decision，非调用方伪造。
    let (rev, decision, evidence, event_op): (String, String, String, String) = store
        .connection()
        .query_row(
            "SELECT revision_id, decision_id,
                    json_extract(payload_json,'$.evidence'),
                    json_extract(payload_json,'$.operation_id')
             FROM canonical_memory_event_log
             WHERE event_kind='exposed' AND knowledge_id=?1",
            [&id_a],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(rev, outcome.slice.items[0].revision_id.as_str());
    assert_eq!(decision, outcome.decision_id.as_ref().unwrap().as_str());
    assert_eq!(evidence, "operation_slice_v1");
    assert_eq!(event_op, op1);

    // 2) 重投与部分重叠：同 operation 重投返回 duplicate，exposed_count/epoch/G 不变。
    let replay = record_search_slice_exposed(
        &store,
        &op1,
        Some(&scope),
        &[id_a.clone(), id_a.clone(), id_b.clone()],
        Some(T1),
    )
    .unwrap();
    assert_eq!(
        (replay.inserted, replay.duplicate, replay.ignored_unrendered),
        (1, 1, 0)
    );
    assert_eq!(epoch_and_g(&store), before);
    assert_eq!(exposed_count(&store, &id_a, &scope), 1);
    assert_eq!(exposed_count(&store, &id_b, &scope), 1);

    // 3) 同一 operation 的新 run 可再次曝光（exposed_event_id 随 operation_id 变化）。
    let query2 = QuerySpec::for_text("网页曝光切片锚点", 2);
    let outcome2 = SearchService::new(&mut store)
        .with_memory_scope(scope.clone())
        .unwrap()
        .search(query2)
        .unwrap();
    let op2 = outcome2.operation_id.as_str().to_owned();
    assert_ne!(op2, op1);
    let second = record_search_slice_exposed(
        &store,
        &op2,
        Some(&scope),
        std::slice::from_ref(&id_a),
        Some(T1),
    )
    .unwrap();
    assert_eq!(
        (second.inserted, second.duplicate, second.ignored_unrendered),
        (1, 0, 0)
    );
    assert_eq!(exposed_count(&store, &id_a, &scope), 2);
    assert_eq!(exposed_event_count(&store, &id_a, &scope), 2);
    assert_eq!(epoch_and_g(&store), before);
}

#[test]
fn missing_run_bad_operation_and_conflicting_scope_are_rejected_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = MemoryScope::harness("scopeA").unwrap();
    let (outcome, _outside) = seed_and_search(&mut store, "网页曝光归属校验锚点", Some(&scope));
    let op = outcome.operation_id.as_str().to_owned();
    let id_a = outcome.slice.items[0].knowledge_id.as_str().to_owned();

    // 非法 operation_id 与不存在 run 均报错且不写事件。
    assert!(matches!(
        record_search_slice_exposed(
            &store,
            "not-an-op",
            Some(&scope),
            std::slice::from_ref(&id_a),
            None
        ),
        Err(EngineError::InvalidData(_))
    ));
    assert!(matches!(
        record_search_slice_exposed(
            &store,
            "op_missing_run_123",
            Some(&scope),
            std::slice::from_ref(&id_a),
            None
        ),
        Err(EngineError::NotFound(_) | EngineError::InvalidState(_))
    ));

    // 持久 decision 是 scoped（scopeA），请求 scopeB / global / None 冲突均拒绝。
    let other_scope = MemoryScope::harness("scopeB").unwrap();
    for requested in [Some(&other_scope), Some(&MemoryScope::global()), None] {
        assert!(
            record_search_slice_exposed(&store, &op, requested, std::slice::from_ref(&id_a), None)
                .is_err(),
            "scoped decision 必须拒绝跨 scope 请求"
        );
    }
    assert_eq!(exposed_event_count(&store, &id_a, &other_scope), 0);
    assert_eq!(
        exposed_event_count(&store, &id_a, &MemoryScope::global()),
        0
    );
    assert_eq!(exposed_event_count(&store, &id_a, &scope), 0);

    // scope 规范化后等价（首尾空白 scope_id）应正常通过。
    let padded = MemoryScope {
        scope_type: scope.scope_type,
        scope_id: format!(" {} ", scope.scope_id),
    };
    let ok = record_search_slice_exposed(
        &store,
        &op,
        Some(&padded),
        std::slice::from_ref(&id_a),
        None,
    )
    .unwrap();
    assert_eq!(ok.inserted, 1);
    assert_eq!(exposed_count(&store, &id_a, &scope), 1);
}

#[test]
fn none_scope_records_global_exposure_for_legacy_unscoped_decision() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let (outcome, _outside) = seed_and_search(&mut store, "网页曝光空范围锚点", None);
    assert!(outcome.memory_scope.is_none());
    let op = outcome.operation_id.as_str().to_owned();
    let id_a = outcome.slice.items[0].knowledge_id.as_str().to_owned();
    let global = MemoryScope::global();

    // None 请求：legacy unscoped decision 允许，事件落 global scope。
    let out = record_search_slice_exposed(&store, &op, None, std::slice::from_ref(&id_a), Some(T1))
        .unwrap();
    assert_eq!(
        (out.inserted, out.duplicate, out.ignored_unrendered),
        (1, 0, 0)
    );
    assert_eq!(exposed_count(&store, &id_a, &global), 1);
    assert_eq!(exposed_event_count(&store, &id_a, &global), 1);

    // 显式 global 与 None 指向同一 global scope，同 operation 重投为 duplicate。
    let explicit_global = record_search_slice_exposed(
        &store,
        &op,
        Some(&global),
        std::slice::from_ref(&id_a),
        Some(T1),
    )
    .unwrap();
    assert_eq!(
        (
            explicit_global.inserted,
            explicit_global.duplicate,
            explicit_global.ignored_unrendered
        ),
        (0, 1, 0)
    );
    assert_eq!(exposed_count(&store, &id_a, &global), 1);

    // legacy unscoped decision 请求非 global 的 scoped scope 仍由 decision scope 规则放行，
    // 但显式 scoped decision 与 legacy 互不混淆（上方测试已覆盖 scoped 拒绝）。
    let harness = MemoryScope::harness("legacy-other").unwrap();
    let other = record_search_slice_exposed(
        &store,
        &op,
        Some(&harness),
        std::slice::from_ref(&id_a),
        Some(T1),
    )
    .unwrap();
    assert_eq!(other.inserted, 1);
    assert_eq!(exposed_count(&store, &id_a, &harness), 1);
}
