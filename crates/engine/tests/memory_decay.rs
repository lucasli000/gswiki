#![allow(clippy::unwrap_used, clippy::expect_used)]

// [修改内容→影响范围→验证方式]
// 分 Scope 召回衰减契约（docs/RECALL_DECAY_SPEC.md §7 第 1–6 组）验收测试。
// 覆盖阈值边界、last_activity 有效来源、opened/applied/review 对称恢复与幂等、
// scoped Inject cooling 降权补位、dry_run/max_batch/批量单 epoch/故障回滚、scope 隔离。
// 运行：cargo test -p gswiki-engine --test memory_decay

use chrono::{DateTime, Duration, Utc};
use gswiki_domain::{CanonicalPayload, KnowledgeId, QuerySpec};
use gswiki_engine::{
    apply_recall_decay, rank_state_epoch, retire_recall, retrieval_generation,
    review_memory_with_meta, review_memory_with_meta_outcome, CanonicalEngine, CommandControl,
    MemoryAccessEvent, MemoryScope, MemoryScopeType, MemoryService, RecallDecayPolicy,
    RecallStatus, ReviewMemoryMeta, ReviewProjectionStatus, SearchService, Store,
};
use rusqlite::params;

fn store() -> (tempfile::TempDir, Store) {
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
                summary: format!("{name} decay summary"),
            },
            None,
            CommandControl::new("memory-decay-test", "publish fixture", key),
        )
        .unwrap();
    id
}

fn at(now: DateTime<Utc>, days_ago: i64) -> String {
    (now - Duration::days(days_ago)).to_rfc3339()
}

fn generation(store: &Store) -> u64 {
    retrieval_generation(store.connection()).unwrap()
}

fn seed_access(
    store: &Store,
    id: &KnowledgeId,
    scope: &MemoryScope,
    status: &str,
    created_at: &str,
    updated_at: &str,
) {
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_access_state(
                knowledge_id,scope_type,scope_id,recall_status,created_at,updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(knowledge_id,scope_type,scope_id) DO UPDATE SET
                recall_status=excluded.recall_status,
                created_at=excluded.created_at,
                updated_at=excluded.updated_at",
            params![
                id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id,
                status,
                created_at,
                updated_at
            ],
        )
        .unwrap();
}

fn set_status(store: &Store, id: &KnowledgeId, scope: &MemoryScope, status: &str) {
    store
        .connection()
        .execute(
            "UPDATE canonical_memory_access_state SET recall_status=?4
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
            params![
                id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id,
                status
            ],
        )
        .unwrap();
}

fn recall_status(store: &Store, id: &KnowledgeId, scope: &MemoryScope) -> String {
    store
        .connection()
        .query_row(
            "SELECT recall_status FROM canonical_memory_access_state
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
            params![id.as_str(), scope.scope_type.as_str(), scope.scope_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn policy(cooling: i64, dormant: i64, max_batch: i64, dry_run: bool) -> RecallDecayPolicy {
    RecallDecayPolicy {
        cooling_after_days: cooling,
        dormant_after_days: dormant,
        max_batch,
        dry_run,
    }
}

fn access_event(
    event_id: &str,
    id: &KnowledgeId,
    store: &Store,
    scope: &MemoryScope,
    occurred_at: &str,
    decision_id: Option<gswiki_domain::DecisionId>,
) -> MemoryAccessEvent {
    let revision_id: String = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    MemoryAccessEvent {
        event_id: event_id.into(),
        knowledge_id: id.clone(),
        revision_id: gswiki_domain::RevisionId::from_value(revision_id).unwrap(),
        occurred_at: Some(occurred_at.to_owned()),
        scope: scope.clone(),
        decision_id,
    }
}

#[test]
fn decay_thresholds_and_no_skip_rules() {
    let (_dir, mut store) = store();
    let scope = MemoryScope::harness("dsh").unwrap();
    let now = DateTime::parse_from_rfc3339("2026-03-31T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let young = publish(&mut store, "Decay Young Alpha", "decay-young");
    let boundary_cool = publish(&mut store, "Decay Boundary Beta", "decay-cool");
    let jump_dormant = publish(&mut store, "Decay Jump Gamma", "decay-jump");
    let already_cooling = publish(&mut store, "Decay Cooling Delta", "decay-already-cool");

    seed_access(&store, &young, &scope, "active", &at(now, 5), &at(now, 5));
    seed_access(
        &store,
        &boundary_cool,
        &scope,
        "active",
        &at(now, 10),
        &at(now, 5),
    );
    seed_access(
        &store,
        &jump_dormant,
        &scope,
        "active",
        &at(now, 30),
        &at(now, 1),
    );
    seed_access(
        &store,
        &already_cooling,
        &scope,
        "cooling",
        &at(now, 20),
        &at(now, 2),
    );

    let e0 = rank_state_epoch(&store).unwrap();
    let g0 = generation(&store);
    let report = apply_recall_decay(&store, &scope, policy(10, 30, 200, false), now).unwrap();
    assert_eq!(report.evaluated, 4);
    assert_eq!(report.cooled, 1);
    assert_eq!(report.dormant_marked, 1);
    assert_eq!(report.unchanged, 2);
    assert!(!report.dry_run);
    assert_eq!(report.changes.len(), 2);

    assert_eq!(recall_status(&store, &young, &scope), "active");
    assert_eq!(recall_status(&store, &boundary_cool, &scope), "cooling");
    assert_eq!(recall_status(&store, &jump_dormant, &scope), "dormant");
    assert_eq!(recall_status(&store, &already_cooling, &scope), "cooling");
    assert_eq!(rank_state_epoch(&store).unwrap(), e0 + 1);
    assert_eq!(generation(&store), g0 + 1);

    // Event payload & updated_at use injected clock; replaying at same now is a no-op.
    let (_, last_event, updated_at): (String, String, String) = store
        .connection()
        .query_row(
            "SELECT recall_status,last_event_id,updated_at FROM canonical_memory_access_state
             WHERE knowledge_id=?1 AND scope_type='harness' AND scope_id='dsh'",
            [boundary_cool.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert!(!last_event.is_empty());
    assert_eq!(updated_at, now.to_rfc3339());
    let payload: String = store
        .connection()
        .query_row(
            "SELECT payload_json FROM canonical_memory_event_log WHERE event_id=?1",
            [&last_event],
            |row| row.get(0),
        )
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["axis"], "recall");
    assert_eq!(payload["action"], "decay");
    assert_eq!(payload["from"], "active");
    assert_eq!(payload["to"], "cooling");

    // Second scan at same now: already cooling not yet dormant -> no-op, zero epoch/G.
    let e1 = rank_state_epoch(&store).unwrap();
    let g1 = generation(&store);
    let second = apply_recall_decay(&store, &scope, policy(10, 30, 200, false), now).unwrap();
    assert_eq!(second.evaluated, 3, "dormant rows are not decay candidates");
    assert_eq!(second.changes.len(), 0);
    assert_eq!(second.unchanged, 3);
    assert_eq!(rank_state_epoch(&store).unwrap(), e1);
    assert_eq!(generation(&store), g1);

    // Invalid policies -> InvalidData, nothing changed.
    for bad in [
        policy(0, 30, 10, false),
        policy(10, 10, 10, false),
        policy(10, 5, 10, false),
        policy(1, 30, 0, false),
    ] {
        assert!(apply_recall_decay(&store, &scope, bad, now).is_err());
    }
    assert_eq!(rank_state_epoch(&store).unwrap(), e1);
}

#[test]
fn last_activity_ignores_exposed_and_low_quality_review() {
    let (_dir, mut store) = store();
    let scope = MemoryScope::harness("dsh").unwrap();
    let now = DateTime::parse_from_rfc3339("2026-03-31T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let only_exposed = publish(&mut store, "Activity Exposed", "act-exp");
    let low_review = publish(&mut store, "Activity LowReview", "act-low");
    let with_opened = publish(&mut store, "Activity Opened", "act-open");
    let with_applied = publish(&mut store, "Activity Applied", "act-app");
    let with_review = publish(&mut store, "Activity Review", "act-rev");
    let all = [
        &only_exposed,
        &low_review,
        &with_opened,
        &with_applied,
        &with_review,
    ];
    for (i, id) in all.iter().enumerate() {
        seed_access(&store, id, &scope, "active", &at(now, 40), &at(now, 40));
        let _ = i;
    }

    // Exposed & review(quality=2) happened 2 days ago but must NOT delay decay.
    // Exposed 2 days ago via typed projection: updates last_exposed_at only, must NOT delay decay.
    let exposed_search = SearchService::new(&mut store)
        .with_memory_scope(scope.clone())
        .unwrap()
        .search(QuerySpec::for_text("Activity", 10))
        .unwrap();
    assert!(exposed_search
        .slice
        .items
        .iter()
        .any(|i| i.knowledge_id == only_exposed));
    gswiki_engine::record_exposed(&store, &exposed_search, &scope, Some(&at(now, 2))).unwrap();
    assert!(MemoryService::new(&store)
        .access_state(&only_exposed, &scope)
        .unwrap()
        .unwrap()
        .last_exposed_at
        .is_some());
    let meta_low = ReviewMemoryMeta {
        event_id: Some("rev-low".into()),
        occurred_at: Some(at(now, 2)),
        scope: Some(scope.clone()),
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &low_review, 2, "dsh", None, &meta_low).unwrap();

    let opened_ev = access_event("open-1", &with_opened, &store, &scope, &at(now, 2), None);
    gswiki_engine::record_opened(&store, &opened_ev).unwrap();

    // Applied uses real Search decision attribution.
    let scoped_search = SearchService::new(&mut store)
        .with_memory_scope(scope.clone())
        .unwrap()
        .search(QuerySpec::for_text("Activity Applied", 5))
        .unwrap();
    let item = scoped_search
        .slice
        .items
        .iter()
        .find(|item| item.knowledge_id == with_applied)
        .unwrap()
        .clone();
    gswiki_engine::record_exposed(&store, &scoped_search, &scope, Some(&at(now, 2))).unwrap();
    let app_ev = MemoryAccessEvent {
        event_id: "app-1".into(),
        knowledge_id: with_applied.clone(),
        revision_id: item.revision_id.clone(),
        occurred_at: Some(at(now, 2)),
        scope: scope.clone(),
        decision_id: scoped_search.decision_id.clone(),
    };
    gswiki_engine::record_applied(&store, &app_ev).unwrap();

    let meta_good = ReviewMemoryMeta {
        event_id: Some("rev-good".into()),
        occurred_at: Some(at(now, 3)),
        scope: Some(scope.clone()),
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &with_review, 4, "dsh", None, &meta_good).unwrap();

    // Offset string ordering trap: review occurred_at written with +00:00 vs Z is parsed by chrono.
    let report = apply_recall_decay(&store, &scope, policy(10, 30, 200, false), now).unwrap();
    assert_eq!(recall_status(&store, &low_review, &scope), "dormant");
    assert_eq!(recall_status(&store, &with_opened, &scope), "active");
    assert_eq!(recall_status(&store, &with_applied, &scope), "active");
    assert_eq!(recall_status(&store, &with_review, &scope), "active");
    assert_eq!(
        report.changes.len(),
        2,
        "only_exposed and low_review must decay: {report:?}"
    );
    assert_eq!(report.changes[0].to, RecallStatus::Dormant);
    assert_eq!(recall_status(&store, &only_exposed, &scope), "dormant");
}

#[test]
fn recovery_symmetry_and_retired_protection() {
    let (_dir, mut store) = store();
    let scope = MemoryScope::harness("dsh").unwrap();
    let now = DateTime::parse_from_rfc3339("2026-03-31T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let cooling_open = publish(&mut store, "Recover Open Cooling", "rec-open-c");
    let dormant_open = publish(&mut store, "Recover Open Dormant", "rec-open-d");
    let cooling_app = publish(&mut store, "Recover App Cooling", "rec-app-c");
    let dormant_app = publish(&mut store, "Recover App Dormant", "rec-app-d");
    let cooling_rev = publish(&mut store, "Recover Rev Cooling", "rec-rev-c");
    let dormant_rev = publish(&mut store, "Recover Rev Dormant", "rec-rev-d");
    let cooling_low = publish(&mut store, "Recover Low Cooling", "rec-low-c");
    let exposed_keep = publish(&mut store, "Recover Exposed Keep", "rec-exp");
    let retired_keep = publish(&mut store, "Recover Retired Keep", "rec-ret");

    let cooling_ids = [
        &cooling_open,
        &cooling_app,
        &cooling_rev,
        &cooling_low,
        &exposed_keep,
    ];
    for id in cooling_ids {
        seed_access(&store, id, &scope, "cooling", &at(now, 20), &at(now, 20));
    }
    for id in [&dormant_open, &dormant_app, &dormant_rev] {
        seed_access(&store, id, &scope, "dormant", &at(now, 40), &at(now, 40));
    }
    seed_access(
        &store,
        &retired_keep,
        &scope,
        "active",
        &at(now, 5),
        &at(now, 5),
    );

    // Opened recovers cooling & dormant, advances epoch exactly once; duplicate does NOT recover again.
    let e0 = rank_state_epoch(&store).unwrap();
    let g0 = generation(&store);
    gswiki_engine::record_opened(
        &store,
        &access_event(
            "rec-open-1",
            &cooling_open,
            &store,
            &scope,
            &at(now, 1),
            None,
        ),
    )
    .unwrap();
    assert_eq!(recall_status(&store, &cooling_open, &scope), "active");
    assert_eq!(rank_state_epoch(&store).unwrap(), e0 + 1);
    assert_eq!(generation(&store), g0 + 1);

    gswiki_engine::record_opened(
        &store,
        &access_event(
            "rec-open-2",
            &dormant_open,
            &store,
            &scope,
            &at(now, 1),
            None,
        ),
    )
    .unwrap();
    assert_eq!(recall_status(&store, &dormant_open, &scope), "active");

    set_status(&store, &cooling_open, &scope, "cooling");
    let e_dup = rank_state_epoch(&store).unwrap();
    gswiki_engine::record_opened(
        &store,
        &access_event(
            "rec-open-1",
            &cooling_open,
            &store,
            &scope,
            &at(now, 1),
            None,
        ),
    )
    .unwrap();
    assert_eq!(
        recall_status(&store, &cooling_open, &scope),
        "cooling",
        "duplicate open must not recover"
    );
    assert_eq!(rank_state_epoch(&store).unwrap(), e_dup);

    // Applied recovers both; duplicate applied does not.
    let scoped_search = SearchService::new(&mut store)
        .with_memory_scope(scope.clone())
        .unwrap()
        .search(QuerySpec::for_text("Recover App", 10))
        .unwrap();
    gswiki_engine::record_exposed(&store, &scoped_search, &scope, Some(&at(now, 1))).unwrap();
    for (eid, kid) in [("app-rec-1", &cooling_app), ("app-rec-2", &dormant_app)] {
        let item = scoped_search
            .slice
            .items
            .iter()
            .find(|i| i.knowledge_id.as_str() == kid.as_str())
            .unwrap();
        let ev = MemoryAccessEvent {
            event_id: eid.into(),
            knowledge_id: (*kid).clone(),
            revision_id: item.revision_id.clone(),
            occurred_at: Some(at(now, 1)),
            scope: scope.clone(),
            decision_id: scoped_search.decision_id.clone(),
        };
        let e_before = rank_state_epoch(&store).unwrap();
        gswiki_engine::record_applied(&store, &ev).unwrap();
        assert_eq!(recall_status(&store, kid, &scope), "active");
        assert_eq!(rank_state_epoch(&store).unwrap(), e_before + 1);
    }

    // Review quality>=3 recovers both with single epoch advance.
    for (eid, kid) in [("rev-rec-1", &cooling_rev), ("rev-rec-2", &dormant_rev)] {
        let e_before = rank_state_epoch(&store).unwrap();
        let meta = ReviewMemoryMeta {
            event_id: Some(eid.into()),
            occurred_at: Some(at(now, 1)),
            scope: Some(scope.clone()),
            decision_id: None,
        };
        let outcome =
            review_memory_with_meta_outcome(&mut store, kid, 3, "dsh", None, &meta).unwrap();
        assert_eq!(outcome.scoped_outcome, ReviewProjectionStatus::Applied);
        assert_eq!(recall_status(&store, kid, &scope), "active");
        assert_eq!(rank_state_epoch(&store).unwrap(), e_before + 1);
    }

    // Low quality review & stale review & duplicate review must NOT recover.
    let meta_low = ReviewMemoryMeta {
        event_id: Some("rev-low-keep".into()),
        occurred_at: Some(at(now, 1)),
        scope: Some(scope.clone()),
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &cooling_low, 2, "dsh", None, &meta_low).unwrap();
    assert_eq!(recall_status(&store, &cooling_low, &scope), "cooling");

    // Advance watermark on cooling_rev, then push it back to cooling and send older review.
    let meta_new = ReviewMemoryMeta {
        event_id: Some("rev-wm-new".into()),
        occurred_at: Some(at(now, 1)),
        scope: Some(scope.clone()),
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &cooling_rev, 5, "dsh", None, &meta_new).unwrap();
    set_status(&store, &cooling_rev, &scope, "cooling");
    let e_stale = rank_state_epoch(&store).unwrap();
    let meta_stale = ReviewMemoryMeta {
        event_id: Some("rev-stale-old".into()),
        occurred_at: Some(at(now, 3)),
        scope: Some(scope.clone()),
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &cooling_rev, 5, "dsh", None, &meta_stale).unwrap();
    assert_eq!(recall_status(&store, &cooling_rev, &scope), "cooling");
    assert_eq!(rank_state_epoch(&store).unwrap(), e_stale);

    // Duplicate positive review must not recover.
    set_status(&store, &cooling_rev, &scope, "cooling");
    review_memory_with_meta(&mut store, &cooling_rev, 5, "dsh", None, &meta_new).unwrap();
    assert_eq!(recall_status(&store, &cooling_rev, &scope), "cooling");

    // Exposed never recovers and never decays recency; retired never changes.
    // Real exposed on a cooling row must not flip it back to active.
    let exp_search = SearchService::new(&mut store)
        .with_memory_scope(scope.clone())
        .unwrap()
        .search(QuerySpec::for_text("Recover Exposed Keep", 5))
        .unwrap();
    gswiki_engine::record_exposed(&store, &exp_search, &scope, Some(&at(now, 1))).unwrap();
    assert_eq!(recall_status(&store, &exposed_keep, &scope), "cooling");
    retire_recall(&store, &retired_keep, &scope, "ret-1", Some(&at(now, 5))).unwrap();
    assert_eq!(recall_status(&store, &retired_keep, &scope), "retired");

    gswiki_engine::record_opened(
        &store,
        &access_event(
            "open-retired",
            &retired_keep,
            &store,
            &scope,
            &at(now, 1),
            None,
        ),
    )
    .unwrap();
    assert_eq!(recall_status(&store, &retired_keep, &scope), "retired");
    let meta_ret = ReviewMemoryMeta {
        event_id: Some("rev-retired".into()),
        occurred_at: Some(at(now, 1)),
        scope: Some(scope.clone()),
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &retired_keep, 5, "dsh", None, &meta_ret).unwrap();
    assert_eq!(recall_status(&store, &retired_keep, &scope), "retired");

    let e_decay_ret = rank_state_epoch(&store).unwrap();
    apply_recall_decay(&store, &scope, policy(15, 30, 200, false), now).unwrap();
    assert_eq!(recall_status(&store, &retired_keep, &scope), "retired");
    assert_eq!(
        recall_status(&store, &exposed_keep, &scope),
        "cooling",
        "cooling age 20 in [15,30) stays cooling"
    );
    assert_eq!(rank_state_epoch(&store).unwrap(), e_decay_ret);
}

#[test]
fn scoped_inject_cooling_backfills_and_search_keeps_cooling_dormant() {
    let (_dir, mut store) = store();
    let ids: Vec<KnowledgeId> = (0..8)
        .map(|i| {
            publish(
                &mut store,
                &format!("CoolingRankToken concept {i}"),
                &format!("cool-rank-{i}"),
            )
        })
        .collect();
    let scope = MemoryScope::harness("cool-inject").unwrap();
    let now = Utc::now();

    for id in &ids {
        seed_access(
            &store,
            id,
            &scope,
            "active",
            &now.to_rfc3339(),
            &now.to_rfc3339(),
        );
    }
    let mut search = SearchService::new(&mut store);
    search = search.with_memory_scope(scope.clone()).unwrap();
    let top = search
        .search(QuerySpec::for_text("CoolingRankToken", 12))
        .unwrap();
    assert!(top.slice.items.len() >= 8);
    let ordered: Vec<KnowledgeId> = top.slice.items[..8]
        .iter()
        .map(|i| i.knowledge_id.clone())
        .collect();

    // Top 2 in Search relevance are cooling: scoped Inject with limit 3 must pick active first.
    for id in &ordered[..2] {
        set_status(&store, id, &scope, "cooling");
    }
    set_recall_dormant_one(&store, &ordered[2]);
    retire_recall(&store, &ordered[3], &scope, "ret-inject-3", None).unwrap();

    let request = |limit: usize| gswiki_engine::memory_inject::InjectRequest {
        prompt: "CoolingRankToken".into(),
        max_chars: Some(4000),
        memory_limit: Some(limit),
        due_limit: Some(0),
        allowlist: None,
        exclude: None,
        memory_scope: Some(scope.clone()),
        session_id: None,
    };
    let result = gswiki_engine::memory_inject::inject(&mut store, request(3)).unwrap();
    assert_eq!(result.hits.len(), 3);
    assert!(!result.hits.iter().any(|h| h.knowledge_id == ordered[0].as_str() || h.knowledge_id == ordered[1].as_str()), "cooling should not enter while active enough: {:?}", result.hits);
    assert!(!result.hits.iter().any(|h| h.knowledge_id == ordered[2].as_str() || h.knowledge_id == ordered[3].as_str()), "dormant/retired excluded");

    // Active insufficient (only 3 active among top 6, limit 5): cooling backfills at tail in stable order.
    let result2 = gswiki_engine::memory_inject::inject(&mut store, request(6)).unwrap();
    let positions: Vec<usize> = ordered[..2]
        .iter()
        .map(|kid| {
            result2
                .hits
                .iter()
                .position(|h| h.knowledge_id == kid.as_str())
                .expect("cooling backfills")
        })
        .collect();
    assert!(
        positions[0] >= 4,
        "cooling must follow all active hits: {:?}",
        result2
            .hits
            .iter()
            .map(|h| &h.knowledge_id)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        positions[1],
        positions[0] + 1,
        "cooling group keeps relative order"
    );

    // Unscoped legacy Inject unchanged: cooling items are not demoted by scope A's projection.
    let unscoped = gswiki_engine::memory_inject::inject(
        &mut store,
        gswiki_engine::memory_inject::InjectRequest {
            memory_scope: None,
            ..request(4)
        },
    )
    .unwrap();
    assert!(unscoped
        .hits
        .iter()
        .any(|h| h.knowledge_id == ordered[0].as_str() || h.knowledge_id == ordered[1].as_str()));

    // Search still finds cooling & dormant.
    let mut search_after = SearchService::new(&mut store);
    search_after = search_after.with_memory_scope(scope.clone()).unwrap();
    let found = search_after
        .search(QuerySpec::for_text("CoolingRankToken", 12))
        .unwrap();
    for (kid, expected) in [(&ordered[0], "cooling"), (&ordered[2], "dormant")] {
        let item = found
            .slice
            .items
            .iter()
            .find(|i| i.knowledge_id == *kid)
            .expect("searchable");
        assert_eq!(item.recall_status.as_deref(), Some(expected));
    }
    let _ = MemoryService::new(&store);
}

fn set_recall_dormant_one(store: &Store, id: &KnowledgeId) {
    store
        .connection()
        .execute(
            "UPDATE canonical_memory_access_state SET recall_status='dormant' WHERE knowledge_id=?1",
            [id.as_str()],
        )
        .unwrap();
}

#[test]
fn dry_run_batch_limit_single_epoch_and_rollback() {
    let (_dir, mut store) = store();
    let scope = MemoryScope::harness("dsh").unwrap();
    let now = DateTime::parse_from_rfc3339("2026-03-31T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let ids: Vec<KnowledgeId> = (0..4)
        .map(|i| {
            let id = publish(
                &mut store,
                &format!("Batch Decay {i}"),
                &format!("batch-decay-{i}"),
            );
            seed_access(
                &store,
                &id,
                &scope,
                "active",
                &at(now, 40),
                &format!("2026-01-0{}T00:00:00Z", i + 1),
            );
            id
        })
        .collect();

    // dry_run=true reports full plan with zero side effects.
    let e0 = rank_state_epoch(&store).unwrap();
    let g0 = generation(&store);
    let dry = apply_recall_decay(&store, &scope, policy(10, 20, 2, true), now).unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.evaluated, 4);
    assert_eq!(dry.dormant_marked, 2);
    assert_eq!(dry.changes.len(), 2);
    assert_eq!(rank_state_epoch(&store).unwrap(), e0);
    assert_eq!(generation(&store), g0);
    for id in &ids {
        assert_eq!(recall_status(&store, id, &scope), "active");
    }
    let decay_events: i64 = store.connection().query_row("SELECT COUNT(*) FROM canonical_memory_event_log WHERE json_extract(payload_json,'$.action')='decay'", [], |r| r.get(0)).unwrap();
    assert_eq!(decay_events, 0);

    // max_batch=2 bounds each batch; next batch continues with remaining items.
    let b1 = apply_recall_decay(&store, &scope, policy(10, 20, 2, false), now).unwrap();
    assert_eq!(b1.evaluated, 4);
    assert_eq!(b1.changes.len(), 2);
    assert_eq!(
        rank_state_epoch(&store).unwrap(),
        e0 + 1,
        "batch advances epoch once"
    );
    assert_eq!(generation(&store), g0 + 1);
    assert_eq!(recall_status(&store, &ids[0], &scope), "dormant");
    assert_eq!(recall_status(&store, &ids[1], &scope), "dormant");
    assert_eq!(recall_status(&store, &ids[2], &scope), "active");

    let b2 = apply_recall_decay(&store, &scope, policy(10, 20, 2, false), now).unwrap();
    assert_eq!(b2.evaluated, 2);
    assert_eq!(recall_status(&store, &ids[2], &scope), "dormant");
    assert_eq!(recall_status(&store, &ids[3], &scope), "dormant");

    // Trigger failure on 2nd state update rolls back the whole batch including 1st item's event and epoch.
    let rollback_ids: Vec<KnowledgeId> = (0..2)
        .map(|i| {
            let id = publish(
                &mut store,
                &format!("Rollback Decay {i}"),
                &format!("rb-decay-{i}"),
            );
            seed_access(
                &store,
                &id,
                &scope,
                "active",
                &at(now, 40),
                &format!("2026-02-0{}T00:00:00Z", i + 1),
            );
            id
        })
        .collect();
    store
        .connection()
        .execute_batch(&format!(
            "CREATE TRIGGER fail_decay_rb BEFORE UPDATE ON canonical_memory_access_state
             WHEN NEW.knowledge_id='{}' AND NEW.recall_status='dormant'
             BEGIN SELECT RAISE(FAIL, 'injected decay failure'); END;",
            rollback_ids[1].as_str()
        ))
        .unwrap();
    let e_before = rank_state_epoch(&store).unwrap();
    let g_before = generation(&store);
    assert!(apply_recall_decay(&store, &scope, policy(10, 20, 200, false), now).is_err());
    assert_eq!(recall_status(&store, &rollback_ids[0], &scope), "active");
    assert_eq!(recall_status(&store, &rollback_ids[1], &scope), "active");
    assert_eq!(rank_state_epoch(&store).unwrap(), e_before);
    assert_eq!(generation(&store), g_before);
    let rb_events: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1 AND json_extract(payload_json,'$.action')='decay'",
        [rollback_ids[0].as_str()],
        |r| r.get(0),
    ).unwrap();
    assert_eq!(rb_events, 0, "partial event insert rolled back");
}

#[test]
fn scope_isolation_and_explicit_global_vs_default_harness() {
    let (_dir, mut store) = store();
    let scope_a = MemoryScope::harness("scope-a").unwrap();
    let scope_b = MemoryScope::harness("scope-b").unwrap();
    let global = MemoryScope::global();
    let now = DateTime::parse_from_rfc3339("2026-03-31T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let shared = publish(&mut store, "Shared Scope Item", "scope-shared");
    seed_access(
        &store,
        &shared,
        &scope_a,
        "active",
        &at(now, 40),
        &at(now, 40),
    );
    seed_access(
        &store,
        &shared,
        &scope_b,
        "active",
        &at(now, 40),
        &at(now, 40),
    );
    seed_access(
        &store,
        &shared,
        &global,
        "active",
        &at(now, 40),
        &at(now, 40),
    );

    let report = apply_recall_decay(&store, &scope_a, policy(10, 30, 200, false), now).unwrap();
    assert_eq!(report.changes.len(), 1);
    assert_eq!(recall_status(&store, &shared, &scope_a), "dormant");
    assert_eq!(recall_status(&store, &shared, &scope_b), "active");
    assert_eq!(recall_status(&store, &shared, &global), "active");

    apply_recall_decay(&store, &global, policy(10, 30, 200, false), now).unwrap();
    assert_eq!(recall_status(&store, &shared, &global), "dormant");
    assert_eq!(recall_status(&store, &shared, &scope_b), "active");

    // Review with meta.scope=None defaults to normalized harness scope and must not touch global or scope B.
    let meta_default = ReviewMemoryMeta {
        event_id: Some("rev-none-scope".into()),
        occurred_at: Some(at(now, 1)),
        scope: None,
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &shared, 4, "scope-a", None, &meta_default).unwrap();
    assert_eq!(
        recall_status(&store, &shared, &scope_a),
        "active",
        "None defaults to harness(scope-a)"
    );
    assert_eq!(
        recall_status(&store, &shared, &global),
        "dormant",
        "explicit global not touched by None scope"
    );
    assert_eq!(recall_status(&store, &shared, &scope_b), "active");

    // Also verify MemoryScopeType::Global with non-empty id is rejected via MemoryScope::new.
    assert!(MemoryScope::new(MemoryScopeType::Global, "non-empty").is_err());
}

#[test]
fn due_items_not_starved_by_unexpired_old_updated_at_rows() {
    let (_dir, mut store) = store();
    let scope = MemoryScope::harness("dsh").unwrap();
    let now = DateTime::parse_from_rfc3339("2026-03-31T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let starver = publish(&mut store, "Starver Recent Review", "starver-1");
    let due1 = publish(&mut store, "Starver Due One", "starver-due-1");
    let due2 = publish(&mut store, "Starver Due Two", "starver-due-2");

    // starver 的 updated_at 最旧（2026-01-01），但昨天刚有 quality=4 有效复习，活动年龄 1 天未到期。
    seed_access(
        &store,
        &starver,
        &scope,
        "active",
        &at(now, 40),
        "2026-01-01T00:00:00Z",
    );
    let meta = ReviewMemoryMeta {
        event_id: Some("starver-rev-1".into()),
        occurred_at: Some(at(now, 1)),
        scope: Some(scope.clone()),
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &starver, 4, "dsh", None, &meta).unwrap();
    // review 不触碰仍 active 行的 access.updated_at，starver 依旧排在最前。
    assert_eq!(
        store
            .connection()
            .query_row::<String, _, _>(
                "SELECT updated_at FROM canonical_memory_access_state WHERE knowledge_id=?1",
                [starver.as_str()],
                |r| r.get(0),
            )
            .unwrap(),
        "2026-01-01T00:00:00Z"
    );

    seed_access(
        &store,
        &due1,
        &scope,
        "active",
        &at(now, 40),
        "2026-02-01T00:00:00Z",
    );
    seed_access(
        &store,
        &due2,
        &scope,
        "active",
        &at(now, 40),
        "2026-02-02T00:00:00Z",
    );

    // max_batch=1：第一批必须冷却 1 个真实到期项，而不是把配额花在未到期的 starver 上。
    // evaluated 语义固定为「本轮评估的候选行总数」= 3；unchanged = evaluated - changes.len()。
    let e0 = rank_state_epoch(&store).unwrap();
    let b1 = apply_recall_decay(&store, &scope, policy(10, 60, 1, false), now).unwrap();
    assert_eq!(
        b1.changes.len(),
        1,
        "batch 1 must write 1 due change: {b1:?}"
    );
    assert_eq!(b1.evaluated, 3);
    assert_eq!(b1.cooled, 1);
    assert_eq!(b1.unchanged, b1.evaluated - b1.changes.len());
    assert_eq!(
        recall_status(&store, &starver, &scope),
        "active",
        "unexpired starver must stay active"
    );
    assert_eq!(
        recall_status(&store, &due1, &scope),
        "cooling",
        "earliest due row cools first"
    );
    assert_eq!(recall_status(&store, &due2, &scope), "active");
    assert_eq!(rank_state_epoch(&store).unwrap(), e0 + 1);

    // dry_run 同样最多返回 max_batch 条计划变更，且零写入。
    let g_before = generation(&store);
    let dry = apply_recall_decay(&store, &scope, policy(10, 60, 1, true), now).unwrap();
    assert!(dry.dry_run);
    assert_eq!(
        dry.evaluated, 3,
        "cooling due1 仍未到 dormant，active 候选 3 行全评估"
    );
    assert_eq!(dry.changes.len(), 1);
    assert_eq!(dry.changes[0].knowledge_id, due2);
    assert_eq!(generation(&store), g_before);
    assert_eq!(recall_status(&store, &due2, &scope), "active");

    // 第二批处理完剩余到期项；第三批 0 变更不推 epoch。
    let b2 = apply_recall_decay(&store, &scope, policy(10, 60, 1, false), now).unwrap();
    assert_eq!(b2.changes.len(), 1);
    assert_eq!(recall_status(&store, &due2, &scope), "cooling");
    assert_eq!(recall_status(&store, &starver, &scope), "active");
    let e2 = rank_state_epoch(&store).unwrap();
    let b3 = apply_recall_decay(&store, &scope, policy(10, 60, 1, false), now).unwrap();
    assert_eq!(b3.changes.len(), 0);
    assert_eq!(rank_state_epoch(&store).unwrap(), e2);
}

#[test]
fn duplicate_decay_event_with_restored_state_conflicts_and_rolls_back() {
    let (_dir, mut store) = store();
    let scope = MemoryScope::harness("dsh").unwrap();
    let now = DateTime::parse_from_rfc3339("2026-03-31T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let id = publish(&mut store, "Duplicate Decay Conflict", "dup-decay-conflict");
    seed_access(&store, &id, &scope, "active", &at(now, 40), &at(now, 40));

    // 第一次同一 now 衰减：active -> cooling，写入确定性 event_id。
    let first = apply_recall_decay(&store, &scope, policy(10, 60, 200, false), now).unwrap();
    assert_eq!(first.cooled, 1);
    assert_eq!(recall_status(&store, &id, &scope), "cooling");

    // 更早 occurred_at（now-12d，但仍 >= cooling 阈值 10 天，故再次到期）的 quality=4 复习把状态恢复为 active。
    let meta = ReviewMemoryMeta {
        event_id: Some("dup-restore-review".into()),
        occurred_at: Some(at(now, 12)),
        scope: Some(scope.clone()),
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &id, 4, "dsh", None, &meta).unwrap();
    assert_eq!(recall_status(&store, &id, &scope), "active");

    // 同一 now 再跑：event_id 相同 -> append Duplicate，但库内当前 recall_status='active' != to('cooling')。
    // 按新规格必须返回 InvalidState 并整事务回滚，绝不返回 cooled=1 而库里仍 active 的假报告。
    let e_before = rank_state_epoch(&store).unwrap();
    let g_before = generation(&store);
    let err = apply_recall_decay(&store, &scope, policy(10, 60, 200, false), now)
        .expect_err("duplicate event conflicting with current status must fail");
    assert!(
        matches!(err, gswiki_engine::EngineError::InvalidState(_)),
        "unexpected error: {err}"
    );
    assert_eq!(
        recall_status(&store, &id, &scope),
        "active",
        "DB status unchanged after rollback"
    );
    assert_eq!(
        rank_state_epoch(&store).unwrap(),
        e_before,
        "epoch not advanced on conflict"
    );
    assert_eq!(generation(&store), g_before, "G not advanced on conflict");
    let decay_events: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1 AND json_extract(payload_json,'$.action')='decay'",
        [id.as_str()],
        |r| r.get(0),
    ).unwrap();
    assert_eq!(decay_events, 1, "no second decay event written");
}
