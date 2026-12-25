#![allow(clippy::unwrap_used)]

use gswiki_domain::{
    AssertionForm, AssertionPayload, Budget, CanonicalPayload, ContentHash, DecisionId,
    KnowledgeId, OutputDetail, ParticipantTarget, QuerySpec, RelationPayload, RoleParticipant,
    SnapshotSelector, ValidInterval,
};
use gswiki_engine::{
    memory_event::{rank_state_epoch, MemoryAccessEvent, MemoryScope},
    record_applied, record_exposed, record_opened, restore_recall, retire_recall, CanonicalEngine,
    CommandControl, SearchOutcome, SearchService, Store,
};

fn publish(store: &mut Store, name: &str, key: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: format!("{name} scoped search fixture"),
            },
            None,
            CommandControl::new("memory-scope-search", "publish fixture", key),
        )
        .unwrap();
    id
}

fn query(text: &str, limit: u32) -> QuerySpec {
    QuerySpec {
        text: text.into(),
        snapshot: SnapshotSelector::Latest,
        as_of_recorded: None,
        valid_at: None,
        relation_allowlist: vec![],
        max_depth: 0,
        budget: Budget {
            max_items: limit,
            ..Budget::default()
        },
        detail: OutputDetail::default(),
        cursor: None,
    }
}

fn decision_chain(store: &Store, outcome: &SearchOutcome) -> (String, serde_json::Value) {
    let (query_hash, chain_json): (String, String) = store
        .connection()
        .query_row(
            "SELECT query_hash,chain_json FROM canonical_recall_decision WHERE decision_id=?1",
            [outcome.decision_id.as_ref().unwrap().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    (query_hash, serde_json::from_str(&chain_json).unwrap())
}

fn expected_decision(
    domain: &[u8],
    snapshot_id: &str,
    chain_key: &str,
    fusion_hash: &str,
) -> DecisionId {
    let mut material = Vec::new();
    material.extend_from_slice(domain);
    material.extend_from_slice(snapshot_id.as_bytes());
    material.push(0);
    material.extend_from_slice(chain_key.as_bytes());
    material.push(0);
    material.extend_from_slice(fusion_hash.as_bytes());
    DecisionId::from_value(format!(
        "dec_{}",
        ContentHash::from_bytes(&material).hex_suffix()
    ))
    .unwrap()
}

fn cursor_json(outcome: &SearchOutcome) -> serde_json::Value {
    let encoded = outcome.slice.next_cursor.as_deref().unwrap();
    serde_json::from_slice(&hex::decode(encoded).unwrap()).unwrap()
}

fn legacy_cursor(outcome: &SearchOutcome) -> String {
    let value = cursor_json(outcome);
    hex::encode(
        serde_json::to_vec(&serde_json::json!({
            "snapshot_id": value["snapshot_id"],
            "query_hash": value["query_hash"],
            "offset": value["offset"],
        }))
        .unwrap(),
    )
}

fn search_with_scope(store: &mut Store, scope: &MemoryScope, spec: QuerySpec) -> SearchOutcome {
    SearchService::new(store)
        .with_memory_scope(scope.clone())
        .unwrap()
        .search(spec)
        .unwrap()
}

fn pin_legacy_generation(store: &mut Store) {
    gswiki_engine::outbox::OutboxWorker::new(&*store)
        .process_pending()
        .unwrap();
    SearchService::new(store).rebuild_index().unwrap();
    store
        .connection()
        .execute(
            "UPDATE canonical_search_meta SET value='0' WHERE key='retrieval_generation'",
            [],
        )
        .unwrap();
}

fn set_recall_status(store: &Store, knowledge_id: &KnowledgeId, scope: &MemoryScope, status: &str) {
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_access_state(
                knowledge_id,scope_type,scope_id,recall_status,created_at,updated_at
             ) VALUES (?1,?2,?3,?4,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')
             ON CONFLICT(knowledge_id,scope_type,scope_id) DO UPDATE SET
                recall_status=excluded.recall_status",
            rusqlite::params![
                knowledge_id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id,
                status
            ],
        )
        .unwrap();
}

fn publish_relation(
    store: &mut Store,
    source: &KnowledgeId,
    target: &KnowledgeId,
    key: &str,
) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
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
            CommandControl::new("memory-scope-search", "publish relation", key),
        )
        .unwrap();
    id
}

fn fusion_ids(store: &Store, outcome: &SearchOutcome) -> Vec<String> {
    let fused: Vec<serde_json::Value> = serde_json::from_slice(
        &store
            .artifact_store()
            .unwrap()
            .get(&outcome.fusion_root)
            .unwrap(),
    )
    .unwrap();
    fused
        .iter()
        .map(|candidate| candidate["knowledge_id"].as_str().unwrap().to_owned())
        .collect()
}

fn page_ids(outcome: &SearchOutcome) -> Vec<String> {
    outcome
        .slice
        .items
        .iter()
        .map(|item| item.knowledge_id.as_str().to_owned())
        .collect()
}

#[test]
fn legacy_and_scoped_chains_keep_distinct_storage_and_decision_contracts() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish(&mut store, "Scope Format Alpha", "format-a");
    publish(&mut store, "Scope Format Beta", "format-b");
    pin_legacy_generation(&mut store);

    let legacy = SearchService::new(&mut store)
        .search(query("Scope Format", 1))
        .unwrap();
    let (legacy_storage_key, legacy_chain) = decision_chain(&store, &legacy);
    assert_eq!(legacy.rank_state_epoch, Some(0));
    assert_eq!(legacy.memory_scope, None);
    assert_eq!(legacy_chain["query_hash"], legacy_storage_key);
    assert!(legacy_chain.get("chain_key").is_none());
    assert!(legacy_chain.get("format_version").is_none());
    assert!(legacy_chain.get("rank_state_epoch").is_none());
    assert!(legacy_chain.get("memory_scope").is_none());
    assert_eq!(
        legacy.decision_id.as_ref().unwrap(),
        &expected_decision(
            b"gswiki.decision.v2\0",
            legacy.snapshot_id.as_str(),
            &legacy_storage_key,
            legacy.fusion_root.hash.as_str(),
        )
    );
    let legacy_cursor = cursor_json(&legacy);
    assert!(legacy_cursor.get("chain_key").is_none());
    assert!(legacy_cursor.get("format_version").is_none());
    assert!(legacy_cursor.get("memory_scope").is_none());

    let global = SearchService::new(&mut store)
        .with_memory_scope(MemoryScope::global())
        .unwrap()
        .search(query("Scope Format", 1))
        .unwrap();
    let (global_storage_key, global_chain) = decision_chain(&store, &global);
    assert_eq!(global.rank_state_epoch, Some(0));
    assert_eq!(global.memory_scope, Some(MemoryScope::global()));
    assert_ne!(global.decision_id, legacy.decision_id);
    assert_ne!(global_chain["query_hash"], global_storage_key);
    assert_eq!(global_chain["chain_key"], global_storage_key);
    assert_eq!(global_chain["format_version"], 3);
    assert_eq!(global_chain["rank_state_epoch"], 0);
    assert_eq!(global_chain["memory_scope"]["scope_type"], "global");
    assert_eq!(global_chain["memory_scope"]["scope_id"], "");
    assert_eq!(
        global.decision_id.as_ref().unwrap(),
        &expected_decision(
            b"gswiki.decision.v3\0",
            global.snapshot_id.as_str(),
            &global_storage_key,
            global.fusion_root.hash.as_str(),
        )
    );
    let global_cursor = cursor_json(&global);
    assert!(global_cursor.get("decision_id").is_some());
    assert_eq!(global_cursor["chain_key"], global_storage_key);
    assert_eq!(global_cursor["format_version"], 3);
    assert_eq!(global_cursor["memory_scope"]["scope_type"], "global");

    let harness = SearchService::new(&mut store)
        .with_memory_scope(MemoryScope::harness(" DSH ").unwrap())
        .unwrap()
        .search(query("Scope Format", 1))
        .unwrap();
    assert_eq!(
        harness.memory_scope.as_ref().unwrap().scope_id,
        "dsh",
        "scope normalization is part of request identity"
    );
    assert_ne!(harness.decision_id, global.decision_id);
    assert_ne!(harness.decision_id, legacy.decision_id);
    let normalized = SearchService::new(&mut store)
        .with_memory_scope(MemoryScope::harness("dsh").unwrap())
        .unwrap()
        .search(query("Scope Format", 1))
        .unwrap();
    assert_eq!(normalized.decision_id, harness.decision_id);
    assert_eq!(normalized.cache, "snapshot_chain");

    for outcome in [&legacy, &global] {
        let (storage_key, _) = decision_chain(&store, outcome);
        let cached_chains: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_search_chain
                 WHERE snapshot_id=?1 AND query_hash=?2",
                rusqlite::params![outcome.snapshot_id.as_str(), storage_key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cached_chains, 1);
        let run_key: String = store
            .connection()
            .query_row(
                "SELECT query_hash FROM canonical_search_run WHERE operation_id=?1",
                [outcome.operation_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(run_key, storage_key);
    }
}

#[test]
fn scoped_and_legacy_cursors_cannot_cross_scope_boundaries() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish(&mut store, "Scope Cursor Alpha", "cursor-a");
    publish(&mut store, "Scope Cursor Beta", "cursor-b");
    pin_legacy_generation(&mut store);
    let scope_a = MemoryScope::harness("scope-a").unwrap();
    let scope_b = MemoryScope::harness("scope-b").unwrap();

    let scoped = SearchService::new(&mut store)
        .with_memory_scope(scope_a.clone())
        .unwrap()
        .search(query("Scope Cursor", 1))
        .unwrap();
    let mut cross_scope = query("Scope Cursor", 1);
    cross_scope.cursor = scoped.slice.next_cursor.clone();
    assert!(SearchService::new(&mut store)
        .with_memory_scope(scope_b)
        .unwrap()
        .search(cross_scope.clone())
        .is_err());

    // A scoped cursor stripped to the old three fields cannot select a scoped
    // chain from legacy unscoped mode, nor vice versa.
    let mut stripped_scoped = cross_scope.clone();
    stripped_scoped.cursor = Some(legacy_cursor(&scoped));
    assert!(SearchService::new(&mut store)
        .search(stripped_scoped.clone())
        .is_err());
    assert!(SearchService::new(&mut store)
        .with_memory_scope(scope_a)
        .unwrap()
        .search(stripped_scoped)
        .is_err());

    let legacy = SearchService::new(&mut store)
        .search(query("Scope Cursor", 1))
        .unwrap();
    let mut valid_legacy = query("Scope Cursor", 1);
    valid_legacy.cursor = Some(legacy_cursor(&legacy));
    let second = SearchService::new(&mut store).search(valid_legacy).unwrap();
    assert_eq!(second.decision_id, legacy.decision_id);
    assert_eq!(second.slice.items.len(), 1);
}

#[test]
fn epoch_advances_only_for_real_transitions_and_is_visible_across_connections() {
    let directory = tempfile::tempdir().unwrap();
    let mut reader = Store::open(directory.path()).unwrap();
    let writer = Store::open(directory.path()).unwrap();
    let retired = publish(&mut reader, "Scope Epoch Retired", "epoch-retired");
    let kept = publish(&mut reader, "Scope Epoch Kept", "epoch-kept");
    pin_legacy_generation(&mut reader);
    let scope = MemoryScope::harness("DSH").unwrap();

    let legacy_before = SearchService::new(&mut reader)
        .search(query("Scope Epoch", 10))
        .unwrap();
    let scoped_before = search_with_scope(&mut reader, &scope, query("Scope Epoch", 10));
    assert_eq!(rank_state_epoch(&reader).unwrap(), 0);

    retire_recall(&writer, &retired, &scope, "epoch-retire-1", None).unwrap();
    assert_eq!(rank_state_epoch(&reader).unwrap(), 1);
    let after_retire = search_with_scope(&mut reader, &scope, query("Scope Epoch", 10));
    assert_eq!(after_retire.rank_state_epoch, Some(1));
    assert!(!page_ids(&after_retire).contains(&retired.as_str().to_owned()));
    assert!(page_ids(&after_retire).contains(&kept.as_str().to_owned()));
    assert_ne!(after_retire.decision_id, scoped_before.decision_id);

    // A second event for an already retired row is a no-op for rank state.
    retire_recall(&writer, &retired, &scope, "epoch-retire-noop", None).unwrap();
    assert_eq!(rank_state_epoch(&reader).unwrap(), 1);
    let after_noop = search_with_scope(&mut reader, &scope, query("Scope Epoch", 10));
    assert_eq!(after_noop.decision_id, after_retire.decision_id);

    // Fresh unscoped retrieval follows the persisted generation after the legacy
    // starting point. It still does not borrow scoped-global retirement state.
    let unscoped_after = SearchService::new(&mut reader)
        .search(query("Scope Epoch", 10))
        .unwrap();
    let (_, unscoped_chain) = decision_chain(&reader, &unscoped_after);
    assert_eq!(unscoped_after.rank_state_epoch, Some(1));
    assert_eq!(unscoped_after.memory_scope, None);
    assert_eq!(unscoped_chain["format_version"], 4);
    assert_ne!(unscoped_after.decision_id, legacy_before.decision_id);
    assert!(page_ids(&unscoped_after).contains(&retired.as_str().to_owned()));

    restore_recall(&writer, &retired, &scope, "epoch-restore-1", None).unwrap();
    assert_eq!(rank_state_epoch(&reader).unwrap(), 2);
    let after_restore = search_with_scope(&mut reader, &scope, query("Scope Epoch", 10));
    assert!(page_ids(&after_restore).contains(&retired.as_str().to_owned()));
    restore_recall(&writer, &retired, &scope, "epoch-restore-noop", None).unwrap();
    assert_eq!(rank_state_epoch(&reader).unwrap(), 2);
}

#[test]
fn legacy_v2_cursor_survives_scoped_retire_restore_and_cache_eviction() {
    let directory = tempfile::tempdir().unwrap();
    let mut reader = Store::open(directory.path()).unwrap();
    let writer = Store::open(directory.path()).unwrap();
    publish(&mut reader, "Legacy Gate Alpha", "legacy-gate-a");
    publish(&mut reader, "Legacy Gate Beta", "legacy-gate-b");
    pin_legacy_generation(&mut reader);
    let scope = MemoryScope::harness("legacy-gate").unwrap();
    let first = SearchService::new(&mut reader)
        .search(query("Legacy Gate", 1))
        .unwrap();
    let ordered = fusion_ids(&reader, &first);
    let retired = KnowledgeId::from_value(ordered[1].clone()).unwrap();

    retire_recall(&writer, &retired, &scope, "legacy-gate-retire", None).unwrap();
    reader
        .connection()
        .execute(
            "DELETE FROM canonical_search_chain WHERE snapshot_id=?1",
            [first.snapshot_id.as_str()],
        )
        .unwrap();
    let mut page_query = query("Legacy Gate", 1);
    page_query.cursor = first.slice.next_cursor.clone();
    let second = SearchService::new(&mut reader)
        .search(page_query.clone())
        .unwrap();
    assert_eq!(second.decision_id, first.decision_id);
    assert_eq!(second.rank_state_epoch, Some(0));
    assert_eq!(second.memory_scope, None);
    assert_eq!(page_ids(&second), vec![ordered[1].clone()]);
    assert!(second.slice.items[0].recall_status.is_none());
    assert_ne!(second.operation_id, first.operation_id);

    restore_recall(&writer, &retired, &scope, "legacy-gate-restore", None).unwrap();
    reader
        .connection()
        .execute(
            "DELETE FROM canonical_search_chain WHERE snapshot_id=?1",
            [first.snapshot_id.as_str()],
        )
        .unwrap();
    let restored = SearchService::new(&mut reader).search(page_query).unwrap();
    assert_eq!(restored.decision_id, first.decision_id);
    assert_eq!(page_ids(&restored), vec![ordered[1].clone()]);
    assert!(restored.slice.items[0].recall_status.is_none());
}

#[test]
fn issued_scoped_cursor_keeps_positions_and_only_updates_recall_annotations() {
    let directory = tempfile::tempdir().unwrap();
    let mut reader = Store::open(directory.path()).unwrap();
    let writer = Store::open(directory.path()).unwrap();
    publish(&mut reader, "Scope History Alpha", "history-a");
    publish(&mut reader, "Scope History Beta", "history-b");
    publish(&mut reader, "Scope History Gamma", "history-c");
    pin_legacy_generation(&mut reader);
    let scope = MemoryScope::harness("history").unwrap();
    let first = search_with_scope(&mut reader, &scope, query("Scope History", 1));
    let ordered = fusion_ids(&reader, &first);
    assert_eq!(ordered.len(), 3);
    let retired = KnowledgeId::from_value(ordered[1].clone()).unwrap();

    retire_recall(&writer, &retired, &scope, "history-retire", None).unwrap();
    reader
        .connection()
        .execute(
            "DELETE FROM canonical_search_chain WHERE snapshot_id=?1",
            [first.snapshot_id.as_str()],
        )
        .unwrap();
    let mut second_query = query("Scope History", 1);
    second_query.cursor = first.slice.next_cursor.clone();
    let second = search_with_scope(&mut reader, &scope, second_query);
    assert_eq!(second.decision_id, first.decision_id);
    assert_eq!(second.rank_state_epoch, Some(0));
    assert_eq!(page_ids(&second), vec![ordered[1].clone()]);
    let retired_item = &second.slice.items[0];
    assert_eq!(retired_item.recall_status.as_deref(), Some("retired"));
    assert!(retired_item
        .guidance
        .as_deref()
        .unwrap()
        .contains("历史项，不可作为当前记忆"));

    let mut third_query = query("Scope History", 1);
    third_query.cursor = second.slice.next_cursor.clone();
    let third = search_with_scope(&mut reader, &scope, third_query);
    assert_eq!(page_ids(&third), vec![ordered[2].clone()]);
    assert_eq!(
        third.slice.items[0].recall_status.as_deref(),
        Some("active")
    );

    restore_recall(&writer, &retired, &scope, "history-restore", None).unwrap();
    let mut restored_query = query("Scope History", 1);
    restored_query.cursor = first.slice.next_cursor.clone();
    let restored = search_with_scope(&mut reader, &scope, restored_query);
    assert_eq!(restored.decision_id, first.decision_id);
    assert_eq!(page_ids(&restored), vec![ordered[1].clone()]);
    assert_eq!(
        restored.slice.items[0].recall_status.as_deref(),
        Some("active")
    );
    assert_eq!(
        first
            .slice
            .items
            .iter()
            .chain(second.slice.items.iter())
            .chain(third.slice.items.iter())
            .map(|item| item.knowledge_id.as_str().to_owned())
            .collect::<Vec<_>>(),
        ordered
    );
}

#[test]
fn scoped_new_chains_filter_only_retired_seeds_targets_and_relations() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let root = publish(&mut store, "Gate Root", "gate-root");
    let cooling = publish(&mut store, "Gate Cooling", "gate-cooling");
    let dormant = publish(&mut store, "Gate Dormant", "gate-dormant");
    let active = publish(&mut store, "Gate Active", "gate-active");
    let retired = publish(&mut store, "Gate Retired", "gate-retired");
    let blocked = publish(&mut store, "Gate Blocked", "gate-blocked");
    let scope = MemoryScope::harness("gate").unwrap();
    publish_relation(&mut store, &root, &cooling, "gate-rel-cooling");
    publish_relation(&mut store, &root, &dormant, "gate-rel-dormant");
    publish_relation(&mut store, &root, &active, "gate-rel-active");
    publish_relation(&mut store, &root, &retired, "gate-rel-retired");
    let retired_relation = publish_relation(&mut store, &root, &blocked, "gate-rel-blocked");
    let retired_seed = publish(&mut store, "Gate Seed Retired", "gate-seed-retired");
    let seed_neighbour = publish(&mut store, "Gate Seed Neighbour", "gate-seed-neighbour");
    publish_relation(&mut store, &retired_seed, &seed_neighbour, "gate-rel-seed");
    set_recall_status(&store, &cooling, &scope, "cooling");
    set_recall_status(&store, &dormant, &scope, "dormant");
    set_recall_status(&store, &retired, &scope, "retired");
    set_recall_status(&store, &retired_relation, &scope, "retired");
    set_recall_status(&store, &retired_seed, &scope, "retired");

    let mut graph_query = query("Gate Root", 20);
    graph_query.max_depth = 1;
    let outcome = search_with_scope(&mut store, &scope, graph_query.clone());
    let ids = page_ids(&outcome);
    for expected in [&root, &cooling, &dormant, &active] {
        assert!(
            ids.contains(&expected.as_str().to_owned()),
            "missing {expected}"
        );
    }
    for excluded in [&retired, &blocked] {
        assert!(!ids.contains(&excluded.as_str().to_owned()));
    }
    let status = |id: &KnowledgeId| {
        outcome
            .slice
            .items
            .iter()
            .find(|item| item.knowledge_id == *id)
            .and_then(|item| item.recall_status.as_deref())
    };
    assert_eq!(status(&cooling), Some("cooling"));
    assert_eq!(status(&dormant), Some("dormant"));
    assert_eq!(status(&active), Some("active"));

    let mut seed_query = query("Gate Seed Retired", 20);
    seed_query.max_depth = 1;
    let seed = search_with_scope(&mut store, &scope, seed_query);
    assert!(seed.slice.items.is_empty());

    // The same rows are neutral in another scope and in legacy-unscoped mode.
    let other = search_with_scope(
        &mut store,
        &MemoryScope::harness("other").unwrap(),
        graph_query.clone(),
    );
    assert!(page_ids(&other).contains(&retired.as_str().to_owned()));
    assert!(page_ids(&other).contains(&blocked.as_str().to_owned()));
    let legacy = SearchService::new(&mut store).search(graph_query).unwrap();
    assert!(page_ids(&legacy).contains(&retired.as_str().to_owned()));
    assert!(page_ids(&legacy).contains(&blocked.as_str().to_owned()));
    assert!(legacy
        .slice
        .items
        .iter()
        .all(|item| item.recall_status.is_none()));
}

#[test]
fn scoped_decisions_reject_cross_scope_access_events_but_accept_legacy_attribution() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish(&mut store, "Scope Event Alpha", "event-a");
    publish(&mut store, "Scope Event Beta", "event-b");
    pin_legacy_generation(&mut store);
    let scope_a = MemoryScope::harness("scope-a").unwrap();
    let scope_b = MemoryScope::harness("scope-b").unwrap();
    let scoped = search_with_scope(&mut store, &scope_a, query("Scope Event", 1));
    let legacy = SearchService::new(&mut store)
        .search(query("Scope Event", 1))
        .unwrap();
    let item = &scoped.slice.items[0];
    let mut legacy_json = serde_json::to_value(&legacy).unwrap();
    legacy_json
        .as_object_mut()
        .unwrap()
        .remove("rank_state_epoch");
    legacy_json.as_object_mut().unwrap().remove("memory_scope");
    let legacy_compat: SearchOutcome = serde_json::from_value(legacy_json).unwrap();
    assert!(legacy_compat.rank_state_epoch.is_none());
    assert_eq!(
        record_exposed(&store, &legacy_compat, &scope_b, None).unwrap(),
        1
    );

    assert!(record_exposed(&store, &scoped, &scope_b, None).is_err());
    assert_eq!(record_exposed(&store, &scoped, &scope_a, None).unwrap(), 1);
    let access = |event_id: &str, scope: &MemoryScope, outcome: &SearchOutcome| MemoryAccessEvent {
        event_id: event_id.into(),
        knowledge_id: item.knowledge_id.clone(),
        revision_id: item.revision_id.clone(),
        occurred_at: None,
        scope: scope.clone(),
        decision_id: outcome.decision_id.clone(),
    };
    assert!(record_opened(&store, &access("open-b", &scope_b, &scoped)).is_err());
    record_opened(&store, &access("open-a", &scope_a, &scoped)).unwrap();
    assert!(record_applied(&store, &access("applied-b", &scope_b, &scoped)).is_err());
    record_applied(&store, &access("applied-a", &scope_a, &scoped)).unwrap();
    let cross_scope_events: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log
             WHERE decision_id=?1 AND scope_type='harness' AND scope_id='scope-b'",
            [scoped.decision_id.as_ref().unwrap().as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cross_scope_events, 0);

    // Legacy None has no scoped isolation claim and keeps old attribution behavior.
    let legacy_item = &legacy.slice.items[0];
    assert_eq!(record_exposed(&store, &legacy, &scope_b, None).unwrap(), 0);
    let legacy_access = |event_id: &str| MemoryAccessEvent {
        event_id: event_id.into(),
        knowledge_id: legacy_item.knowledge_id.clone(),
        revision_id: legacy_item.revision_id.clone(),
        occurred_at: None,
        scope: scope_b.clone(),
        decision_id: legacy.decision_id.clone(),
    };
    record_opened(&store, &legacy_access("legacy-open-b")).unwrap();
    record_applied(&store, &legacy_access("legacy-applied-b")).unwrap();
}
