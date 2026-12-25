#![allow(clippy::unwrap_used, clippy::expect_used)]

// [修改内容→影响范围→验证方式]
// 覆盖 recall dormant/resume 轴与 retired 隔离、scope 隔离、no-op/重投 epoch 与 G 不变、
// 公共 append 拦截 recall axis，以及 scoped Inject 排除 dormant 而 Search 保留 dormant。
// 运行：cargo test -p gswiki-engine --test memory_dormant

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ParticipantTarget, QuerySpec,
    RelationPayload, RoleParticipant, ValidInterval,
};
use gswiki_engine::{
    append_memory_event,
    memory_inject::{inject, InjectRequest},
    rank_state_epoch, restore_recall, retire_recall, retrieval_generation, set_recall_dormant,
    CanonicalEngine, CommandControl, MemoryEventKind, MemoryScope, MemoryScopeType, MemoryService,
    NewMemoryEvent, RecallStatus, SearchService, Store,
};
use serde_json::json;

const T1: &str = "2026-03-01T00:00:00Z";
const T2: &str = "2026-03-02T00:00:00Z";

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
                summary: format!("{name} synthetic dormant summary"),
            },
            None,
            CommandControl::new("memory-dormant-test", "publish fixture", key),
        )
        .unwrap();
    id
}

fn link(store: &mut Store, source: &KnowledgeId, target: &KnowledgeId) -> KnowledgeId {
    let relation_id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            relation_id.clone(),
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Relation,
                claim_text: None,
                relation: Some(RelationPayload {
                    predicate_id: "depends_on".into(),
                    participants: vec![
                        RoleParticipant {
                            role_id: "source".into(),
                            ordinal: 0,
                            target: ParticipantTarget::Knowledge {
                                id: source.clone(),
                                basis_revision: None,
                            },
                        },
                        RoleParticipant {
                            role_id: "dependency".into(),
                            ordinal: 1,
                            target: ParticipantTarget::Knowledge {
                                id: target.clone(),
                                basis_revision: None,
                            },
                        },
                    ],
                    strength: None,
                    distribution: None,
                }),
                valid: ValidInterval::unknown(),
            }),
            None,
            CommandControl::new(
                "memory-dormant-test",
                "link concepts",
                &format!("link:{}:{}", source.as_str(), target.as_str()),
            ),
        )
        .unwrap();
    relation_id
}

fn generation(store: &Store) -> u64 {
    retrieval_generation(store.connection()).unwrap()
}

fn row_meta(store: &Store, id: &KnowledgeId, scope: &MemoryScope) -> (String, String, String) {
    store
        .connection()
        .query_row(
            "SELECT recall_status,last_event_id,updated_at FROM canonical_memory_access_state
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
            rusqlite::params![id.as_str(), scope.scope_type.as_str(), scope.scope_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn scoped_request(prompt: &str, scope: &MemoryScope, limit: usize) -> InjectRequest {
    InjectRequest {
        session_id: None,
        prompt: prompt.into(),
        max_chars: Some(4000),
        memory_limit: Some(limit),
        due_limit: Some(0),
        allowlist: None,
        exclude: None,
        memory_scope: Some(scope.clone()),
    }
}

#[test]
fn dormant_resume_and_retired_axes_stay_isolated() {
    let (_dir, mut store) = store();
    let id = publish(&mut store, "Dormant Axis Alpha", "dormant-axis-alpha");
    let scope = MemoryScope::harness("DSH").unwrap();

    // No prior access row defaults to active; dormant=true creates a dormant projection row.
    let g0 = generation(&store);
    let state = set_recall_dormant(&store, &id, &scope, "dorm-1", Some(T1), true).unwrap();
    assert_eq!(state.recall_status, RecallStatus::Dormant);
    assert_eq!(state.scope.scope_id, "dsh");
    assert_eq!(state.last_event_id.as_deref(), Some("dorm-1"));
    assert_eq!(rank_state_epoch(&store).unwrap(), 1);
    assert_eq!(generation(&store), g0 + 1);

    let (kind, action, target_status, revision): (String, String, String, String) = store
        .connection()
        .query_row(
            "SELECT event_kind,json_extract(payload_json,'$.action'),
                    json_extract(payload_json,'$.target_status'),revision_id
             FROM canonical_memory_event_log WHERE event_id='dorm-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(kind, "observed");
    assert_eq!(action, "dormant");
    assert_eq!(target_status, "dormant");
    let head: String = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(revision, head);

    // resume only flips dormant -> active.
    let resumed = set_recall_dormant(&store, &id, &scope, "resume-1", Some(T2), false).unwrap();
    assert_eq!(resumed.recall_status, RecallStatus::Active);
    assert_eq!(rank_state_epoch(&store).unwrap(), 2);
    assert_eq!(generation(&store), g0 + 2);

    // cooling -> dormant is a real transition; resume on cooling is a no-op.
    store
        .connection()
        .execute(
            "UPDATE canonical_memory_access_state SET recall_status='cooling'
             WHERE knowledge_id=?1 AND scope_type='harness' AND scope_id='dsh'",
            [id.as_str()],
        )
        .unwrap();
    let from_cooling =
        set_recall_dormant(&store, &id, &scope, "dorm-cooling", Some(T2), true).unwrap();
    assert_eq!(from_cooling.recall_status, RecallStatus::Dormant);
    assert_eq!(rank_state_epoch(&store).unwrap(), 3);
    assert_eq!(generation(&store), g0 + 3);

    // dormant -> retire_recall -> Retired; resume must never clear Retired.
    let retired = retire_recall(&store, &id, &scope, "retire-after-dorm", Some(T2)).unwrap();
    assert_eq!(retired.recall_status, RecallStatus::Retired);
    let epoch_after_retire = rank_state_epoch(&store).unwrap();
    let gen_after_retire = generation(&store);
    let before = row_meta(&store, &id, &scope);

    for (event_id, flag) in [("retired-dorm", true), ("retired-resume", false)] {
        let state = set_recall_dormant(&store, &id, &scope, event_id, Some(T2), flag).unwrap();
        assert_eq!(state.recall_status, RecallStatus::Retired);
    }
    assert_eq!(row_meta(&store, &id, &scope), before);
    assert_eq!(rank_state_epoch(&store).unwrap(), epoch_after_retire);
    assert_eq!(generation(&store), gen_after_retire);

    // Direct retire on active, then dormant=true and resume=false both leave it retired.
    let id2 = publish(&mut store, "Dormant Axis Beta", "dormant-axis-beta");
    retire_recall(&store, &id2, &scope, "retire-direct", Some(T1)).unwrap();
    assert_eq!(
        set_recall_dormant(&store, &id2, &scope, "d-on-ret", Some(T2), true)
            .unwrap()
            .recall_status,
        RecallStatus::Retired
    );
    assert_eq!(
        set_recall_dormant(&store, &id2, &scope, "r-on-ret", Some(T2), false)
            .unwrap()
            .recall_status,
        RecallStatus::Retired
    );

    // Existing restore_recall semantics remain intact after a later retirement.
    let restored = restore_recall(&store, &id, &scope, "retire-axis-restore", Some(T2)).unwrap();
    assert_eq!(restored.recall_status, RecallStatus::Active);
}

#[test]
fn dormant_is_scoped_and_validates_inputs() {
    let (_dir, mut store) = store();
    let id = publish(&mut store, "Dormant Scope Gamma", "dormant-scope-gamma");
    let raw_a = MemoryScope {
        scope_type: MemoryScopeType::Harness,
        scope_id: "  DSH  ".into(),
    };
    let scope_b = MemoryScope::harness("other").unwrap();

    let state = set_recall_dormant(&store, &id, &raw_a, "  scoped-dorm  ", None, true).unwrap();
    assert_eq!(state.scope.scope_id, "dsh");
    assert_eq!(state.last_event_id.as_deref(), Some("scoped-dorm"));
    assert!(MemoryService::new(&store)
        .access_state(&id, &scope_b)
        .unwrap()
        .is_none());

    let epoch = rank_state_epoch(&store).unwrap();
    let gen = generation(&store);
    assert!(set_recall_dormant(&store, &id, &raw_a, "   ", None, false).is_err());
    let bad_scope = MemoryScope {
        scope_type: MemoryScopeType::Harness,
        scope_id: "  ".into(),
    };
    assert!(set_recall_dormant(&store, &id, &bad_scope, "bad-scope", None, true).is_err());
    assert!(set_recall_dormant(
        &store,
        &KnowledgeId::new(),
        &raw_a,
        "missing-id",
        None,
        true
    )
    .is_err());
    assert_eq!(rank_state_epoch(&store).unwrap(), epoch);
    assert_eq!(generation(&store), gen);
}

#[test]
fn dormant_noop_and_replay_keep_epoch_generation_and_updated_at() {
    let (_dir, mut store) = store();
    let id = publish(&mut store, "Dormant Noop Delta", "dormant-noop-delta");
    let scope = MemoryScope::harness("dsh").unwrap();

    // resume on an absent/active projection is a no-op and creates no row.
    let g0 = generation(&store);
    let initial = set_recall_dormant(&store, &id, &scope, "resume-noop", Some(T1), false).unwrap();
    assert_eq!(initial.recall_status, RecallStatus::Active);
    assert!(MemoryService::new(&store)
        .access_state(&id, &scope)
        .unwrap()
        .is_none());
    assert_eq!(rank_state_epoch(&store).unwrap(), 0);
    assert_eq!(generation(&store), g0);

    set_recall_dormant(&store, &id, &scope, "dorm-first", Some(T1), true).unwrap();
    let before = row_meta(&store, &id, &scope);
    assert_eq!(rank_state_epoch(&store).unwrap(), 1);

    // Same-state no-op with a fresh event_id does not touch projection metadata or clocks.
    let noop = set_recall_dormant(&store, &id, &scope, "dorm-second", Some(T2), true).unwrap();
    assert_eq!(noop.recall_status, RecallStatus::Dormant);
    assert_eq!(noop.last_event_id.as_deref(), Some("dorm-first"));
    assert_eq!(row_meta(&store, &id, &scope), before);

    // Exact event_id replay after state changes returns current state without re-applying.
    let replay = set_recall_dormant(&store, &id, &scope, "dorm-first", Some(T1), true).unwrap();
    assert_eq!(replay.recall_status, RecallStatus::Dormant);
    assert_eq!(row_meta(&store, &id, &scope), before);
    assert_eq!(rank_state_epoch(&store).unwrap(), 1);
    assert_eq!(generation(&store), g0 + 1);

    // Resume advances once, then further resume is a no-op.
    set_recall_dormant(&store, &id, &scope, "resume-real", Some(T2), false).unwrap();
    let after_resume = row_meta(&store, &id, &scope);
    assert_eq!(after_resume.0, "active");
    assert_eq!(after_resume.1, "resume-real");
    assert_eq!(rank_state_epoch(&store).unwrap(), 2);
    assert_eq!(generation(&store), g0 + 2);
    set_recall_dormant(&store, &id, &scope, "resume-noop-2", Some(T2), false).unwrap();
    assert_eq!(row_meta(&store, &id, &scope), after_resume);
    assert_eq!(rank_state_epoch(&store).unwrap(), 2);
    assert_eq!(generation(&store), g0 + 2);

    let schema_version: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(schema_version, 36);
}

#[test]
fn public_append_rejects_any_recall_axis_payload() {
    let (_dir, mut store) = store();
    let id = publish(&mut store, "Raw Recall Guard", "raw-recall-guard");
    let scope = MemoryScope::harness("dsh").unwrap();
    let head: String = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();

    for kind in [
        MemoryEventKind::Observed,
        MemoryEventKind::Opened,
        MemoryEventKind::Retired,
        MemoryEventKind::Restored,
    ] {
        let event = NewMemoryEvent {
            event_id: format!("raw-recall-{}", kind.as_str()),
            event_kind: kind,
            knowledge_id: Some(id.as_str().into()),
            revision_id: Some(head.clone()),
            capture_id: None,
            occurred_at: Some(T1.into()),
            scope: scope.clone(),
            decision_id: None,
            payload: json!({"axis": "recall", "action": "dormant"}),
        };
        assert!(append_memory_event(&store, &event).is_err());
    }
    assert_eq!(rank_state_epoch(&store).unwrap(), 0);
    assert_eq!(generation(&store), 1); // Canonical publish alone advanced G from 0 to 1.
    assert!(MemoryService::new(&store)
        .access_state(&id, &scope)
        .unwrap()
        .is_none());
    let logged: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(logged, 0);
}

#[test]
fn scoped_inject_excludes_dormant_backfills_actives_and_resume_restores() {
    let (_dir, mut store) = store();
    let ids: Vec<KnowledgeId> = (0..8)
        .map(|i| {
            publish(
                &mut store,
                &format!("DormantFillToken concept {i}"),
                &format!("dormant-fill-{i}"),
            )
        })
        .collect();
    let scope_a = MemoryScope::harness("inject-dorm-a").unwrap();
    let scope_b = MemoryScope::harness("inject-dorm-b").unwrap();

    // Learn Search's current top order, then put its top `memory_limit` candidates into dormant.
    let mut search = SearchService::new(&mut store);
    search = search.with_memory_scope(scope_a.clone()).unwrap();
    let top = search
        .search(QuerySpec::for_text("DormantFillToken", 12))
        .unwrap();
    assert!(top.slice.items.len() >= 6);
    let memory_limit = 3;
    let front: Vec<KnowledgeId> = top.slice.items[..memory_limit]
        .iter()
        .map(|item| item.knowledge_id.clone())
        .collect();
    for (i, id) in front.iter().enumerate() {
        set_recall_dormant(&store, id, &scope_a, &format!("front-dorm-{i}"), None, true).unwrap();
    }

    // Search(scope A) still returns dormant items and labels recall_status="dormant".
    let mut search_after = SearchService::new(&mut store);
    search_after = search_after.with_memory_scope(scope_a.clone()).unwrap();
    let found = search_after
        .search(QuerySpec::for_text("DormantFillToken", 12))
        .unwrap();
    for id in &front {
        let item = found
            .slice
            .items
            .iter()
            .find(|item| &item.knowledge_id == id)
            .expect("dormant item remains searchable");
        assert_eq!(item.recall_status.as_deref(), Some("dormant"));
    }

    // Scoped Inject excludes dormant and backfills later active hits up to memory_limit.
    let scoped = inject(
        &mut store,
        scoped_request("DormantFillToken", &scope_a, memory_limit),
    )
    .unwrap();
    assert_eq!(scoped.hits.len(), memory_limit, "hits: {:?}", scoped.hits);
    for hit in &scoped.hits {
        assert!(!front.contains(&KnowledgeId::from_value(&hit.knowledge_id).unwrap()));
    }

    // Scope B and legacy unscoped Inject (memory_scope=None) keep existing behavior.
    let scoped_b = inject(
        &mut store,
        scoped_request("DormantFillToken", &scope_b, memory_limit),
    )
    .unwrap();
    assert!(scoped_b
        .hits
        .iter()
        .any(|hit| front.iter().any(|id| id.as_str() == hit.knowledge_id)));
    let unscoped = inject(
        &mut store,
        InjectRequest {
            memory_scope: None,
            ..scoped_request("DormantFillToken", &scope_a, memory_limit)
        },
    )
    .unwrap();
    assert!(unscoped
        .hits
        .iter()
        .any(|hit| front.iter().any(|id| id.as_str() == hit.knowledge_id)));

    // Resume restores scoped Inject eligibility.
    set_recall_dormant(&store, &front[0], &scope_a, "front-resume-0", None, false).unwrap();
    let mut found_restored = false;
    for _ in 0..3 {
        let result = inject(&mut store, scoped_request("DormantFillToken", &scope_a, 8)).unwrap();
        if result
            .hits
            .iter()
            .any(|hit| hit.knowledge_id == front[0].as_str())
        {
            found_restored = true;
            break;
        }
    }
    assert!(found_restored, "resumed item must be injectable again");
    let _ = ids;
}

#[test]
fn scoped_graph_filters_dormant_targets_and_relations_before_limit() {
    let (_dir, mut store) = store();
    let seed = publish(
        &mut store,
        "Dormant Graph Scoped Seed",
        "dormant-graph-seed",
    );
    let mut neighbours: Vec<KnowledgeId> = (0..5)
        .map(|i| {
            publish(
                &mut store,
                &format!("GraphNeighbourNode {i}"),
                &format!("gn-{i}"),
            )
        })
        .collect();
    neighbours.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let relations: Vec<KnowledgeId> = neighbours
        .iter()
        .map(|target| link(&mut store, &seed, target))
        .collect();
    let scope = MemoryScope::harness("inject-dorm-graph").unwrap();

    set_recall_dormant(&store, &neighbours[0], &scope, "gd-target", None, true).unwrap();
    set_recall_dormant(&store, &relations[1], &scope, "gd-relation", None, true).unwrap();

    let request = scoped_request("Dormant Graph Scoped Seed", &scope, 4);
    let result = inject(&mut store, request).unwrap();
    let graph_hits: Vec<String> = result
        .hits
        .iter()
        .filter(|hit| hit.from_graph)
        .map(|hit| hit.knowledge_id.clone())
        .collect();
    let expected: Vec<String> = neighbours[2..]
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    assert_eq!(graph_hits, expected);
    assert_eq!(result.graph_expanded, 3);
}
