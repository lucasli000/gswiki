//! Regression tests for review findings #4, #6, #9, #10, #11, #12, #13.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use chrono::{Duration, Utc};
use gswiki_domain::{CanonicalPayload, KnowledgeId, QuerySpec};
use gswiki_engine::{
    apply_recall_decay, rank_state_epoch, render_feedback::record_render_feedback,
    render_feedback::record_search_slice_exposed, retire_recall, retire_review,
    retrieval_generation, review_memory_with_meta, set_recall_dormant, CanonicalEngine,
    CommandControl, EngineError, MemoryScope, RecallDecayPolicy, RecallStatus,
    RenderFeedbackAction, RenderFeedbackRequest, ReviewMemoryMeta, Store,
};

fn new_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    (dir, store)
}

fn publish(store: &mut Store, name: &str, key: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: format!("{name} review-fix summary body"),
            },
            None,
            CommandControl::new("review-fixes-test", "publish fixture", key),
        )
        .unwrap();
    id
}

fn review_at(
    store: &mut Store,
    id: &KnowledgeId,
    event_id: &str,
    occurred_at: String,
    scope: Option<MemoryScope>,
) -> gswiki_engine::Result<gswiki_engine::MemoryState> {
    review_memory_with_meta(
        store,
        id,
        4,
        "review-fix-harness",
        Some(0.7),
        &ReviewMemoryMeta {
            event_id: Some(event_id.to_owned()),
            occurred_at: Some(occurred_at),
            scope,
            decision_id: None,
        },
    )
}

fn seed_active_access(store: &Store, id: &KnowledgeId, scope: &MemoryScope, created_at: &str) {
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_access_state(
                knowledge_id,scope_type,scope_id,recall_status,created_at,updated_at
             ) VALUES (?1,?2,?3,'active',?4,?4)",
            rusqlite::params![
                id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id,
                created_at
            ],
        )
        .unwrap();
}

fn access_status(store: &Store, id: &KnowledgeId, scope: &MemoryScope) -> String {
    store
        .connection()
        .query_row(
            "SELECT recall_status FROM canonical_memory_access_state
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
            rusqlite::params![id.as_str(), scope.scope_type.as_str(), scope.scope_id],
            |row| row.get(0),
        )
        .unwrap()
}

// #4
#[test]
fn decay_skips_non_active_knowledge_without_rollback() {
    let (_dir, mut store) = new_store();
    let scope = MemoryScope::harness("decay-merged-fix").unwrap();
    let merged = publish(&mut store, "Decay Merged", "decay-merged");
    let normal1 = publish(&mut store, "Decay Normal One", "decay-normal-1");
    let normal2 = publish(&mut store, "Decay Normal Two", "decay-normal-2");
    let old = (Utc::now() - Duration::days(40)).to_rfc3339();
    for id in [&merged, &normal1, &normal2] {
        seed_active_access(&store, id, &scope, &old);
    }
    store
        .connection()
        .execute(
            "UPDATE knowledge_object SET state='merged' WHERE knowledge_id=?1",
            [merged.as_str()],
        )
        .unwrap();
    let epoch_before = rank_state_epoch(&store).unwrap();

    let report = apply_recall_decay(
        &store,
        &scope,
        RecallDecayPolicy {
            dry_run: false,
            ..RecallDecayPolicy::default()
        },
        Utc::now(),
    )
    .expect("decay must not roll back on merged knowledge_object");

    assert_eq!(report.changes.len(), 2);
    assert_eq!(
        access_status(&store, &merged, &scope),
        "active",
        "non-active knowledge must keep its recall_status"
    );
    assert_eq!(access_status(&store, &normal1, &scope), "dormant");
    assert_eq!(access_status(&store, &normal2, &scope), "dormant");
    assert_eq!(rank_state_epoch(&store).unwrap(), epoch_before + 1);
}

// #6
#[test]
fn review_rejects_far_future_occurred_at_without_side_effects() {
    let (_dir, mut store) = new_store();
    let id = publish(&mut store, "Future Review", "future-review");
    let harness_scope = MemoryScope::harness("review-fix-harness").unwrap();
    review_at(
        &mut store,
        &id,
        "rev-base",
        (Utc::now() - Duration::hours(1)).to_rfc3339(),
        Some(harness_scope.clone()),
    )
    .unwrap();

    let snapshot = |store: &Store| {
        let epoch = rank_state_epoch(store).unwrap();
        let watermarks: Vec<(String, i64, i64)> = store
            .connection()
            .prepare(
                "SELECT projection,occurred_seconds,occurred_nanos
                 FROM canonical_memory_review_watermark WHERE knowledge_id=?1
                 ORDER BY projection",
            )
            .unwrap()
            .query_map([id.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let state: Vec<(String, i64, String, i64)> = store
            .connection()
            .prepare(
                "SELECT review_status,review_count,due_at,repetitions
                 FROM canonical_memory_review_state_v2 WHERE knowledge_id=?1",
            )
            .unwrap()
            .query_map([id.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let events: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        (epoch, watermarks, state, events)
    };

    let before = snapshot(&store);
    let result = review_at(
        &mut store,
        &id,
        "rev-future-24h",
        (Utc::now() + Duration::hours(24)).to_rfc3339(),
        Some(harness_scope.clone()),
    );
    assert!(
        matches!(result, Err(EngineError::InvalidData(_))),
        "occurred_at 24h in future must be InvalidData, got {result:?}"
    );
    assert_eq!(
        snapshot(&store),
        before,
        "future review must not write anything"
    );

    review_at(
        &mut store,
        &id,
        "rev-past-1m",
        (Utc::now() - Duration::minutes(1)).to_rfc3339(),
        Some(harness_scope.clone()),
    )
    .expect("occurred_at now-1min must be accepted");
    review_at(
        &mut store,
        &id,
        "rev-future-1m",
        (Utc::now() + Duration::minutes(1)).to_rfc3339(),
        Some(harness_scope.clone()),
    )
    .expect("occurred_at now+1min within tolerance must be accepted");
}

// #11
#[test]
fn recall_retirement_and_dormant_replay_after_merge_is_idempotent() {
    let (_dir, mut store) = new_store();
    let id = publish(&mut store, "Retire Replay", "retire-replay");
    let id2 = publish(&mut store, "Dormant Replay", "dormant-replay");
    let scope = MemoryScope::harness("retire-replay-harness").unwrap();
    let occurred = (Utc::now() - Duration::minutes(5)).to_rfc3339();

    let retired = retire_recall(&store, &id, &scope, "ev-retire-merge", Some(&occurred)).unwrap();
    assert_eq!(retired.recall_status, RecallStatus::Retired);
    let epoch_after_retire = rank_state_epoch(&store).unwrap();

    let dormant = set_recall_dormant(
        &store,
        &id2,
        &scope,
        "ev-dormant-merge",
        Some(&occurred),
        true,
    )
    .unwrap();
    assert_eq!(dormant.recall_status, RecallStatus::Dormant);
    let epoch_before_merge_replays = rank_state_epoch(&store).unwrap();

    store
        .connection()
        .execute(
            "UPDATE knowledge_object SET state='merged' WHERE knowledge_id IN (?1,?2)",
            rusqlite::params![id.as_str(), id2.as_str()],
        )
        .unwrap();
    // Direct SQL ko.state update fires index-outbox triggers that bump G; snapshot G after it.
    let g_before_merge_replays = retrieval_generation(store.connection()).unwrap();

    let replayed = retire_recall(&store, &id, &scope, "ev-retire-merge", Some(&occurred))
        .expect("idempotent retire replay must succeed even when ko.state='merged'");
    assert_eq!(replayed.recall_status, RecallStatus::Retired);

    let replayed_dormant = set_recall_dormant(
        &store,
        &id2,
        &scope,
        "ev-dormant-merge",
        Some(&occurred),
        true,
    )
    .expect("idempotent dormant replay must succeed even when ko.state='merged'");
    assert_eq!(replayed_dormant.recall_status, RecallStatus::Dormant);

    assert_eq!(
        rank_state_epoch(&store).unwrap(),
        epoch_before_merge_replays
    );
    assert!(epoch_before_merge_replays >= epoch_after_retire);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        g_before_merge_replays
    );

    let later = (Utc::now() - Duration::minutes(1)).to_rfc3339();
    let conflict = retire_recall(&store, &id, &scope, "ev-retire-merge", Some(&later));
    assert!(
        conflict.is_err(),
        "same event_id with different occurred_at must conflict"
    );
}

// #12
#[test]
fn retire_review_without_occurred_at_writes_non_null_event_time_matching_watermark() {
    let (_dir, mut store) = new_store();
    let id = publish(&mut store, "Retire Review Time", "retire-review-time");
    let scope = MemoryScope::harness("retire-review-scope").unwrap();
    review_at(
        &mut store,
        &id,
        "rev-before-retire",
        (Utc::now() - Duration::hours(2)).to_rfc3339(),
        Some(scope.clone()),
    )
    .unwrap();

    retire_review(&mut store, &id, &scope, "ev-review-retire-null", None)
        .expect("retire_review with default occurred_at succeeds");

    let occurred: Option<String> = store
        .connection()
        .query_row(
            "SELECT occurred_at FROM canonical_memory_event_log WHERE event_id=?1",
            ["ev-review-retire-null"],
            |row| row.get(0),
        )
        .unwrap();
    let occurred = occurred.expect("retired review event must persist non-NULL occurred_at");
    let parsed = chrono::DateTime::parse_from_rfc3339(&occurred)
        .unwrap()
        .with_timezone(&Utc);
    let (secs, nanos): (i64, i64) = store
        .connection()
        .query_row(
            "SELECT occurred_seconds,occurred_nanos FROM canonical_memory_review_watermark
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
            rusqlite::params![id.as_str(), scope.scope_type.as_str(), scope.scope_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(parsed.timestamp(), secs);
    assert_eq!(i64::from(parsed.timestamp_subsec_nanos()), nanos);
}

fn unscoped_search_fixture() -> (tempfile::TempDir, Store, gswiki_engine::SearchOutcome) {
    let (dir, mut store) = new_store();
    for idx in 0..4 {
        publish(
            &mut store,
            &format!("Exposure Anchor Item {idx}"),
            &format!("exposure-item-{idx}"),
        );
    }
    gswiki_engine::SearchService::new(&mut store)
        .rebuild_index()
        .unwrap();
    let outcome = gswiki_engine::SearchService::new(&mut store)
        .search(QuerySpec::for_text("Exposure Anchor Item", 2))
        .unwrap();
    assert!(outcome.memory_scope.is_none());
    (dir, store, outcome)
}

fn feedback_req(
    action: RenderFeedbackAction,
    op: &str,
    decision: &str,
    epoch: Option<u64>,
    scope: Option<MemoryScope>,
    ids: Vec<String>,
    event_id: &str,
) -> RenderFeedbackRequest {
    RenderFeedbackRequest {
        action,
        operation_id: op.to_owned(),
        decision_id: Some(decision.to_owned()),
        rank_state_epoch: epoch,
        memory_scope: scope,
        knowledge_ids: ids,
        event_id: Some(event_id.to_owned()),
        occurred_at: Some(Utc::now().to_rfc3339()),
    }
}

// #9
#[test]
fn unscoped_chain_exposed_with_harness_scope_allows_matching_opened_only() {
    let (_dir, store, outcome) = unscoped_search_fixture();
    let op = outcome.operation_id.as_str().to_owned();
    let decision = outcome.decision_id.as_ref().unwrap().as_str().to_owned();
    let id_a = outcome.slice.items[0].knowledge_id.as_str().to_owned();
    let harness_a = MemoryScope::harness("exposure-harness-a").unwrap();
    let harness_b = MemoryScope::harness("exposure-harness-b").unwrap();

    record_search_slice_exposed(
        &store,
        &op,
        Some(&harness_a),
        std::slice::from_ref(&id_a),
        Some("2026-12-24T09:00:00Z"),
    )
    .unwrap();

    let opened = record_render_feedback(
        &store,
        &feedback_req(
            RenderFeedbackAction::Opened,
            &op,
            &decision,
            outcome.rank_state_epoch,
            Some(harness_a.clone()),
            vec![id_a.clone()],
            "open-harness-a",
        ),
    )
    .expect("Opened with the same Some(harness_a) must match exposure manifest scope");
    assert_eq!(opened.inserted, 1);

    assert!(record_render_feedback(
        &store,
        &feedback_req(
            RenderFeedbackAction::Opened,
            &op,
            &decision,
            outcome.rank_state_epoch,
            Some(harness_b),
            vec![id_a],
            "open-harness-b",
        ),
    )
    .is_err());
}

// #10
#[test]
fn slice_exposure_join_picks_decision_of_run_snapshot() {
    let (_dir, store, outcome) = unscoped_search_fixture();
    let op = outcome.operation_id.as_str().to_owned();
    let real_decision = outcome.decision_id.as_ref().unwrap().as_str().to_owned();
    let id_a = outcome.slice.items[0].knowledge_id.as_str().to_owned();

    let (snapshot_id, query_hash, chain_json, fusion_json, created_at): (
        String,
        String,
        String,
        String,
        String,
    ) = store
        .connection()
        .query_row(
            "SELECT snapshot_id,query_hash,chain_json,fusion_root_json,created_at
             FROM canonical_recall_decision WHERE decision_id=?1",
            [&real_decision],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    let fake_decision = "dec_fake_sibling_snapshot_00000000000000000000000000000000";
    // Re-insert real row after fake row so fake row has the smaller rowid and would
    // win an unordered scan that ignores snapshot_id.
    store
        .connection()
        .execute(
            "DELETE FROM canonical_recall_decision WHERE decision_id=?1",
            [&real_decision],
        )
        .unwrap();
    store
        .connection()
        .execute(
            "INSERT INTO canonical_recall_decision(
                decision_id,snapshot_id,query_hash,original_operation_id,
                fusion_root_json,chain_json,created_at
             ) VALUES (?1,'snap_other_snapshot',?2,?3,?4,?5,?6)",
            rusqlite::params![
                fake_decision,
                query_hash,
                outcome.operation_id.as_str(),
                fusion_json,
                chain_json,
                created_at
            ],
        )
        .unwrap();
    store
        .connection()
        .execute(
            "INSERT INTO canonical_recall_decision(
                decision_id,snapshot_id,query_hash,original_operation_id,
                fusion_root_json,chain_json,created_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            rusqlite::params![
                real_decision,
                snapshot_id,
                query_hash,
                outcome.operation_id.as_str(),
                fusion_json,
                chain_json,
                created_at
            ],
        )
        .unwrap();

    record_search_slice_exposed(
        &store,
        &op,
        None,
        std::slice::from_ref(&id_a),
        Some("2026-12-24T09:00:00Z"),
    )
    .expect("exposure must resolve the decision matching run snapshot");

    let event_decision: String = store
        .connection()
        .query_row(
            "SELECT decision_id FROM canonical_memory_event_log
             WHERE event_kind='exposed' AND knowledge_id=?1",
            [&id_a],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(event_decision, real_decision);
}

#[test]
fn review_retirement_none_occurred_at_replay_is_idempotent() {
    let (_dir, mut store) = new_store();
    let id_retire = publish(&mut store, "Review Replay Retire", "review-replay-retire");
    let id_restore = publish(&mut store, "Review Replay Restore", "review-replay-restore");
    let scope = MemoryScope::harness("review-replay-none-scope").unwrap();
    for (idx, id) in [id_retire.clone(), id_restore.clone()].iter().enumerate() {
        review_at(
            &mut store,
            id,
            &format!("rev-init-replay-none-{idx}"),
            (Utc::now() - Duration::hours(2)).to_rfc3339(),
            Some(scope.clone()),
        )
        .unwrap();
    }
    // Put id_restore into retired state with an explicit timestamp first.
    retire_review(
        &mut store,
        &id_restore,
        &scope,
        "ev-restore-base-retire",
        Some((Utc::now() - Duration::hours(1)).to_rfc3339().as_str()),
    )
    .unwrap();

    let first_retire = retire_review(
        &mut store,
        &id_retire,
        &scope,
        "ev-replay-retire-none",
        None,
    )
    .unwrap();
    assert_eq!(
        first_retire.review_status,
        gswiki_engine::ReviewStatus::Retired
    );
    std::thread::sleep(std::time::Duration::from_millis(20));
    let epoch_before_replay = rank_state_epoch(&store).unwrap();
    let g_before_replay = retrieval_generation(store.connection()).unwrap();
    let events_before_replay: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1",
            [id_retire.as_str()],
            |row| row.get(0),
        )
        .unwrap();

    let replay_retire = retire_review(
        &mut store,
        &id_retire,
        &scope,
        "ev-replay-retire-none",
        None,
    )
    .expect("retire_review replay with occurred_at=None must be idempotent Duplicate");
    assert_eq!(replay_retire.review_status, first_retire.review_status);
    assert_eq!(rank_state_epoch(&store).unwrap(), epoch_before_replay);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        g_before_replay
    );
    let events_after_replay: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1",
            [id_retire.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(events_after_replay, events_before_replay);

    let first_restore = gswiki_engine::restore_review(
        &mut store,
        &id_restore,
        &scope,
        "ev-replay-restore-none",
        None,
    )
    .unwrap();
    assert_eq!(
        first_restore.review_status,
        gswiki_engine::ReviewStatus::Scheduled
    );
    std::thread::sleep(std::time::Duration::from_millis(20));
    let epoch_before_restore_replay = rank_state_epoch(&store).unwrap();
    let g_before_restore_replay = retrieval_generation(store.connection()).unwrap();
    let replay_restore = gswiki_engine::restore_review(
        &mut store,
        &id_restore,
        &scope,
        "ev-replay-restore-none",
        None,
    )
    .expect("restore_review replay with occurred_at=None must be idempotent Duplicate");
    assert_eq!(replay_restore.review_status, first_restore.review_status);
    assert_eq!(
        rank_state_epoch(&store).unwrap(),
        epoch_before_restore_replay
    );
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        g_before_restore_replay
    );
}

// #13
#[test]
fn fresh_v4_chain_does_not_collide_with_v3_chain_storage_key() {
    let (_dir, mut store) = new_store();
    for idx in 0..4 {
        publish(
            &mut store,
            &format!("Generation Collision Item {idx}"),
            &format!("gen-collision-{idx}"),
        );
    }
    gswiki_engine::outbox::OutboxWorker::new(&store)
        .process_pending()
        .unwrap();
    gswiki_engine::SearchService::new(&mut store)
        .rebuild_index()
        .unwrap();
    let scope = MemoryScope::harness("v3-v4-collision").unwrap();

    // Produce a real v3 chain at rank_state_epoch=5 with G=0.
    store
        .connection()
        .execute_batch(
            "UPDATE canonical_search_meta SET value='0' WHERE key='retrieval_generation';
             UPDATE canonical_search_meta SET value='5' WHERE key='rank_state_epoch';",
        )
        .unwrap();
    let mut v3_service = gswiki_engine::SearchService::new(&mut store);
    v3_service = v3_service.with_memory_scope(scope.clone()).unwrap();
    let v3_outcome = v3_service
        .search(QuerySpec::for_text("Generation Collision Item", 2))
        .unwrap();
    let v3_chain_json: String = store
        .connection()
        .query_row(
            "SELECT chain_json FROM canonical_recall_decision WHERE decision_id=?1",
            [v3_outcome.decision_id.as_ref().unwrap().as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let v3_chain: serde_json::Value = serde_json::from_str(&v3_chain_json).unwrap();
    assert_eq!(v3_chain["format_version"], 3);
    assert_eq!(v3_chain["rank_state_epoch"], 5);

    // Set G equal to the v3 epoch so v4 chain_key would equal the v3 chain_key.
    store
        .connection()
        .execute(
            "UPDATE canonical_search_meta SET value='5' WHERE key='retrieval_generation'",
            [],
        )
        .unwrap();

    let mut v4_service = gswiki_engine::SearchService::new(&mut store);
    v4_service = v4_service.with_memory_scope(scope.clone()).unwrap();
    let v4_outcome = v4_service
        .search(QuerySpec::for_text("Generation Collision Item", 2))
        .unwrap();
    let v4_decision_chain: String = store
        .connection()
        .query_row(
            "SELECT chain_json FROM canonical_recall_decision WHERE decision_id=?1",
            [v4_outcome.decision_id.as_ref().unwrap().as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let v4_chain: serde_json::Value = serde_json::from_str(&v4_decision_chain).unwrap();

    assert_eq!(
        v4_chain["chain_key"], v3_chain["chain_key"],
        "precondition: with G == epoch the v3/v4 chain_key values collide"
    );
    assert_eq!(
        v4_chain["format_version"], 4,
        "fresh search must return v4 chain, not reused v3"
    );
    assert_ne!(v4_outcome.decision_id, v3_outcome.decision_id);

    let retained_v3: String = store
        .connection()
        .query_row(
            "SELECT chain_json FROM canonical_search_chain WHERE snapshot_id=?1 AND query_hash=?2",
            rusqlite::params![
                v3_chain["snapshot_id"].as_str().unwrap(),
                v3_chain["chain_key"].as_str().unwrap()
            ],
            |row| row.get(0),
        )
        .expect("original v3 chain cache row must remain intact");
    assert_eq!(retained_v3, v3_chain_json);

    // 旧 V3 决策游标仍能拿到自己的 V3 链。
    let v3_cursor = v3_outcome
        .slice
        .next_cursor
        .clone()
        .expect("v3 page has next cursor");
    let mut cursor_query = QuerySpec::for_text("Generation Collision Item", 2);
    cursor_query.cursor = Some(v3_cursor);
    let mut cursor_service = gswiki_engine::SearchService::new(&mut store);
    cursor_service = cursor_service.with_memory_scope(scope.clone()).unwrap();
    let v3_page = cursor_service.search(cursor_query).unwrap();
    assert_eq!(v3_page.decision_id, v3_outcome.decision_id);
}
