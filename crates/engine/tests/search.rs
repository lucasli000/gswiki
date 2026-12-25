#![allow(clippy::unwrap_used)]

use gswiki_domain::{
    AssertionForm, AssertionPayload, Budget, CanonicalPayload, KnowledgeId, OutputDetail,
    QuerySpec, SnapshotSelector, ValidInterval,
};
use gswiki_engine::{
    CandidateArtifactManifest, CandidateBatch, CanonicalEngine, CommandControl, FusedCandidate,
    SearchService, Store,
};

/// A large unapplied backlog is drained by rebuilding, not by replaying every event.
///
/// The service was down while 134k canonical commits accumulated; replaying them one
/// by one leaves the index thousands of commits behind for minutes. The rebuild path
/// reads Canonical, clears the backlog bookkeeping and advances the watermark at once.
#[test]
fn a_large_outbox_backlog_triggers_a_full_rebuild_and_is_cleared() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish(&mut store, "Backlog Concept", "backlog-1");
    SearchService::new(&mut store)
        .search(query("Backlog", 5))
        .unwrap();
    // Simulate a long outage: more pending events than the replay threshold.
    for index in 0..6_000 {
        store
            .connection()
            .execute(
                "INSERT INTO outbox(event_id, event_kind, payload_json, commit_seq)
                 VALUES (?1, 'canonical.publish', ?2, ?3)",
                rusqlite::params![
                    format!("evt-backlog-{index}"),
                    format!("{{\"commit_seq\":{}}}", index + 100),
                    (index + 100) as i64
                ],
            )
            .unwrap();
    }
    let outcome = SearchService::new(&mut store)
        .search(query("Backlog", 5))
        .unwrap();
    assert_eq!(
        outcome.staleness.pending_events, 0,
        "backlog cleared by rebuild"
    );
    assert_eq!(
        outcome.staleness.index_commit, outcome.staleness.canonical_commit,
        "watermark advanced to canonical"
    );
}

/// Publish must not make the next search rebuild the whole index.
///
/// The old watermark compared only `canonical_commit`, so every publish made the next
/// search DELETE and re-insert all documents. This sentinel row proves the index is
/// updated incrementally: a full rebuild would overwrite it, the outbox path leaves it
/// alone and only touches the published object.
#[test]
fn a_publish_does_not_force_a_full_index_rebuild() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let first = publish(&mut store, "Sentinel Concept", "incremental-1");
    SearchService::new(&mut store)
        .search(query("Sentinel", 5))
        .unwrap();
    store
        .connection()
        .execute(
            "UPDATE canonical_search_document SET title='SENTINEL-DO-NOT-REBUILD' WHERE knowledge_id=?1",
            [first.as_str()],
        )
        .unwrap();

    let second = publish(&mut store, "Second Concept", "incremental-2");
    let outcome = SearchService::new(&mut store)
        .search(query("Second", 5))
        .unwrap();
    // The published object is searchable through the outbox path...
    assert!(outcome
        .slice
        .items
        .iter()
        .any(|item| item.knowledge_id == second));
    // ...while the sentinel from the previous index survives, proving no full rebuild.
    let title: String = store
        .connection()
        .query_row(
            "SELECT title FROM canonical_search_document WHERE knowledge_id=?1",
            [first.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(title, "SENTINEL-DO-NOT-REBUILD");
    // Freshness is reported, not assumed.
    let staleness = &outcome.staleness;
    assert!(staleness.index_commit > 0);
    assert_eq!(staleness.dead_events, 0);
}

fn publish(store: &mut Store, name: &str, key: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    let mut canonical = CanonicalEngine::new(store);
    canonical
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: format!("{name} searchable summary"),
            },
            None,
            CommandControl::new("search-test", "publish search fixture", key),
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

fn legacy_cursor(encoded: &str) -> String {
    let bytes = hex::decode(encoded).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let object = value.as_object().unwrap();
    // Re-encode only the pre-decision_id cursor fields. This keeps the fixture
    // honest if cursor metadata grows later: old cursors must still load the chain.
    hex::encode(
        serde_json::to_vec(&serde_json::json!({
            "snapshot_id": object["snapshot_id"],
            "query_hash": object["query_hash"],
            "offset": object["offset"],
        }))
        .unwrap(),
    )
}

#[test]
fn pagination_stays_on_snapshot_across_concurrent_publish() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let first_id = publish(&mut store, "Rust Alpha", "search-a");
    let second_id = publish(&mut store, "Rust Beta", "search-b");
    let third_id = publish(&mut store, "Rust Gamma", "search-c");

    let mut service = SearchService::new(&mut store);
    let first = service.search(query("Rust", 2)).unwrap();
    assert_eq!(first.slice.items.len(), 2);
    assert!(first.slice.next_cursor.is_some());
    assert!(!first.slice.coverage.complete);
    assert_eq!(first.slice.coverage.omitted, 1);
    let artifacts = store.artifact_store().unwrap();
    let candidate_manifest: CandidateArtifactManifest =
        serde_json::from_slice(&artifacts.get(&first.candidate_root).unwrap()).unwrap();
    let batch =
        CandidateBatch::decode(&artifacts.get(&candidate_manifest.chunks[0]).unwrap()).unwrap();
    assert_eq!(batch.records.len(), 3);
    let fused: Vec<FusedCandidate> =
        serde_json::from_slice(&artifacts.get(&first.fusion_root).unwrap()).unwrap();
    assert_eq!(fused.len(), 3);
    assert!(fused
        .iter()
        .all(|candidate| !candidate.occurrence_ids.is_empty()));

    let late_id = publish(&mut store, "Rust Late", "search-late");
    let mut next_query = query("Rust", 2);
    next_query.cursor = first.slice.next_cursor.clone();
    let mut service = SearchService::new(&mut store);
    let second = service.search(next_query).unwrap();
    assert_eq!(second.snapshot_id, first.snapshot_id);
    assert_eq!(second.cache, "snapshot_chain");
    assert_eq!(second.slice.items.len(), 1);
    assert!(second.slice.next_cursor.is_none());
    assert!(second.slice.coverage.complete);
    let seen: Vec<_> = first
        .slice
        .items
        .iter()
        .chain(second.slice.items.iter())
        .map(|item| item.knowledge_id.clone())
        .collect();
    assert_eq!(seen.len(), 3);
    assert!(seen.contains(&first_id));
    assert!(seen.contains(&second_id));
    assert!(seen.contains(&third_id));
    assert!(!seen.contains(&late_id));

    let latest = service.search(query("Rust", 10)).unwrap();
    assert_ne!(latest.snapshot_id, first.snapshot_id);
    assert_eq!(latest.slice.items.len(), 4);
    assert!(latest
        .slice
        .items
        .iter()
        .any(|item| item.knowledge_id == late_id));
}

#[test]
fn decision_id_stays_with_chain_across_cache_pages_and_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let first_id = publish(&mut store, "Decision Alpha", "decision-a");
    let second_id = publish(&mut store, "Decision Beta", "decision-b");
    let third_id = publish(&mut store, "Decision Gamma", "decision-c");

    let first = SearchService::new(&mut store)
        .search(query("Decision", 1))
        .unwrap();
    assert_eq!(first.cache, "new_index");
    let decision_id = first.decision_id.clone().unwrap();
    assert!(!decision_id.as_str().is_empty());
    assert!(decision_id.as_str().starts_with("dec_"));

    let cached = SearchService::new(&mut store)
        .search(query("Decision", 1))
        .unwrap();
    assert_eq!(cached.cache, "snapshot_chain");
    assert_eq!(cached.decision_id.as_ref(), Some(&decision_id));
    assert_ne!(cached.operation_id, first.operation_id);

    // A different chain in the same content snapshot must not borrow the first
    // chain's identity merely because snapshot_id is unchanged.
    let other = SearchService::new(&mut store)
        .search(query("Decision", 2))
        .unwrap();
    assert_eq!(other.snapshot_id, first.snapshot_id);
    assert_ne!(other.decision_id, first.decision_id);

    let late_id = publish(&mut store, "Decision Late", "decision-late");
    drop(store);

    // Reopen the process's store and page through the retained decision cursor.
    // The old chain decides both the items and the decision_id; the newly
    // published object and current operation ids must not rewrite it. A v4
    // decision cursor cannot be downgraded to the legacy three-field form.
    let mut store = Store::open(directory.path()).unwrap();
    let mut stripped_query = query("Decision", 1);
    stripped_query.cursor = Some(legacy_cursor(first.slice.next_cursor.as_deref().unwrap()));
    assert!(SearchService::new(&mut store)
        .search(stripped_query)
        .is_err());
    let mut second_query = query("Decision", 1);
    second_query.cursor = first.slice.next_cursor.clone();
    let second = SearchService::new(&mut store).search(second_query).unwrap();
    assert_eq!(second.cache, "snapshot_chain");
    assert_eq!(second.snapshot_id, first.snapshot_id);
    assert_eq!(second.decision_id, first.decision_id);
    assert_ne!(second.operation_id, first.operation_id);

    let mut third_query = query("Decision", 1);
    third_query.cursor = second.slice.next_cursor.clone();
    let third = SearchService::new(&mut store).search(third_query).unwrap();
    assert_eq!(third.snapshot_id, first.snapshot_id);
    assert_eq!(third.decision_id, first.decision_id);
    assert_ne!(third.operation_id, second.operation_id);
    assert!(third.slice.next_cursor.is_none());

    let seen: Vec<_> = first
        .slice
        .items
        .iter()
        .chain(second.slice.items.iter())
        .chain(third.slice.items.iter())
        .map(|item| item.knowledge_id.clone())
        .collect();
    let unique: std::collections::HashSet<_> = seen.iter().collect();
    assert_eq!(seen.len(), 3, "pages must not repeat an item: {seen:?}");
    assert_eq!(unique.len(), 3, "pages must not omit an item: {seen:?}");
    assert!(unique.contains(&first_id));
    assert!(unique.contains(&second_id));
    assert!(unique.contains(&third_id));
    assert!(!unique.contains(&late_id));

    let operation_ids: std::collections::HashSet<_> = [
        &first.operation_id,
        &cached.operation_id,
        &second.operation_id,
        &third.operation_id,
    ]
    .into_iter()
    .collect();
    assert_eq!(
        operation_ids.len(),
        4,
        "each invocation is a new audit operation"
    );

    let latest = SearchService::new(&mut store)
        .search(query("Decision", 10))
        .unwrap();
    assert_ne!(latest.snapshot_id, first.snapshot_id);
    assert_ne!(latest.decision_id, first.decision_id);
    assert_ne!(latest.decision_id, other.decision_id);
    assert!(latest
        .slice
        .items
        .iter()
        .any(|item| item.knowledge_id == late_id));
}

#[test]
fn interleaved_cold_computes_share_one_deterministic_decision_id() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let first_id = publish(&mut store, "Interleave Alpha", "interleave-a");
    let second_id = publish(&mut store, "Interleave Beta", "interleave-b");
    let third_id = publish(&mut store, "Interleave Gamma", "interleave-c");
    SearchService::new(&mut store).rebuild_index().unwrap();

    // Both readers compute the same logical chain before either writer persists it.
    let (page_a, audit_a) = SearchService::new(&mut store)
        .search_compute(query("Interleave", 1))
        .unwrap();
    let (page_b, audit_b) = SearchService::new(&mut store)
        .search_compute(query("Interleave", 1))
        .unwrap();
    assert_ne!(page_a.operation_id, page_b.operation_id);
    assert_eq!(page_a.decision_id, page_b.decision_id);
    assert!(page_a
        .decision_id
        .as_ref()
        .is_some_and(|id| id.as_str().starts_with("dec_")));

    // A wins the retained-chain INSERT OR IGNORE. B's cursor nevertheless loads
    // that A chain, so B's original random operation id cannot be the decision id.
    SearchService::persist_audit(&store, audit_a).unwrap();
    SearchService::persist_audit(&store, audit_b).unwrap();
    let mut second_query = query("Interleave", 1);
    second_query.cursor = page_b.slice.next_cursor.clone();
    let second = SearchService::new(&mut store).search(second_query).unwrap();
    assert_eq!(second.decision_id, page_a.decision_id);
    assert_eq!(second.decision_id, page_b.decision_id);
    assert_ne!(second.operation_id, page_a.operation_id);
    assert_ne!(second.operation_id, page_b.operation_id);

    let mut third_query = query("Interleave", 1);
    third_query.cursor = second.slice.next_cursor.clone();
    let third = SearchService::new(&mut store).search(third_query).unwrap();
    assert_eq!(third.decision_id, page_b.decision_id);
    assert!(third.slice.next_cursor.is_none());

    let seen: Vec<_> = page_b
        .slice
        .items
        .iter()
        .chain(second.slice.items.iter())
        .chain(third.slice.items.iter())
        .map(|item| item.knowledge_id.clone())
        .collect();
    let unique: std::collections::HashSet<_> = seen.iter().collect();
    assert_eq!(seen.len(), 3, "pages must not repeat an item: {seen:?}");
    assert_eq!(unique.len(), 3, "pages must not omit an item: {seen:?}");
    assert!(unique.contains(&first_id));
    assert!(unique.contains(&second_id));
    assert!(unique.contains(&third_id));

    let operation_ids: std::collections::HashSet<_> = [
        &page_a.operation_id,
        &page_b.operation_id,
        &second.operation_id,
        &third.operation_id,
    ]
    .into_iter()
    .collect();
    assert_eq!(operation_ids.len(), 4);
}

#[test]
fn legacy_search_outcome_json_deserializes_without_a_fabricated_decision() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish(&mut store, "Legacy Decision", "legacy-decision");
    let outcome = SearchService::new(&mut store)
        .search(query("Legacy", 10))
        .unwrap();
    let mut json = serde_json::to_value(&outcome).unwrap();
    json.as_object_mut().unwrap().remove("decision_id");
    json.as_object_mut().unwrap().remove("rank_state_epoch");
    json.as_object_mut().unwrap().remove("memory_scope");

    let legacy: gswiki_engine::SearchOutcome = serde_json::from_value(json).unwrap();
    assert!(legacy.decision_id.is_none());
    assert!(legacy.rank_state_epoch.is_none());
    assert!(legacy.memory_scope.is_none());
    let serialized = serde_json::to_value(&legacy).unwrap();
    assert!(serialized.get("decision_id").is_none());
}

#[test]
fn two_character_chinese_query_uses_like_and_preserves_audit() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish(&mut store, "内存宫殿", "search-cjk");
    let mut service = SearchService::new(&mut store);
    let outcome = service.search(query("内存", 10)).unwrap();
    assert_eq!(outcome.slice.items.len(), 1);
    assert_eq!(outcome.slice.items[0].knowledge_id, id);
    let artifacts = store.artifact_store().unwrap();
    let manifest: CandidateArtifactManifest =
        serde_json::from_slice(&artifacts.get(&outcome.candidate_root).unwrap()).unwrap();
    let batch = CandidateBatch::decode(&artifacts.get(&manifest.chunks[0]).unwrap()).unwrap();
    assert_eq!(batch.records[0].route, "like");
}

#[test]
fn like_candidates_rank_title_hits_above_body_hits() {
    // 双字 CJK 词（trigram 索引不可见，只能走 LIKE）曾是固定 0.2 分，
    // 真匹配被向量噪声整页埋没。现在标题命中 0.75、正文命中 0.45。
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let title_hit = publish(&mut store, "熔断机制", "like-title");
    let body_hit = {
        let id = KnowledgeId::new();
        let mut canonical = CanonicalEngine::new(&mut store);
        canonical
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "守护进程".into(),
                    aliases: vec![],
                    summary: "该机制在熔断时保护现场".into(),
                },
                None,
                CommandControl::new("search-test", "publish search fixture", "like-body"),
            )
            .unwrap();
        id
    };
    let mut service = SearchService::new(&mut store);
    let outcome = service.search(query("熔断", 10)).unwrap();
    let items = &outcome.slice.items;
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].knowledge_id, title_hit,
        "标题命中应排在正文命中之前"
    );
    assert_eq!(items[1].knowledge_id, body_hit);
}

#[test]
fn bodiless_concept_cannot_outrank_readable_assertion_on_title_alone() {
    // 行为锁定：空壳 concept（投影 summary=0 → readability 0.2）即使标题精确
    // 匹配（title 1.8），adjustment 也只有 0.36，远低于有正文 assertion 的
    // 1.0–1.8——readability 降权本身已足够，不需要额外的 title 封顶。
    // （曾误判需要 title 帽，数学分析后回退；此测试防止未来有人削弱降权。）
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let concept_id = {
        let id = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "五维模型".into(),
                    aliases: vec![],
                    summary: String::new(), // 空壳：投影无 heading 正文可回退
                },
                None,
                CommandControl::new("search-test", "publish search fixture", "shell-concept"),
            )
            .unwrap();
        id
    };
    let assertion_id = {
        let id = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some(
                        "[测试 > 情绪研究综述] 本文综述情绪研究的多个流派，\
                         其中五维模型是被提及的框架之一。正文其余部分讨论\
                         注意力、记忆与动机的交互，篇幅较长以稀释词频。"
                            .into(),
                    ),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new(
                    "search-test",
                    "publish search fixture",
                    "readable-assertion",
                ),
            )
            .unwrap();
        id
    };
    let mut service = SearchService::new(&mut store);
    let outcome = service.search(query("五维模型", 10)).unwrap();
    let items = &outcome.slice.items;
    assert_eq!(items.len(), 2, "concept 与 assertion 都应命中: {items:?}");
    assert_eq!(
        items[0].knowledge_id, assertion_id,
        "有正文 assertion 必须排在空壳 concept 之前"
    );
    assert_eq!(items[1].knowledge_id, concept_id);
}

#[test]
fn historical_snapshot_requires_a_matching_retained_chain() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish(&mut store, "Snapshot Concept", "snapshot-concept");
    let mut service = SearchService::new(&mut store);
    let first = service.search(query("Snapshot", 10)).unwrap();
    publish(&mut store, "Snapshot Later", "snapshot-later");

    let mut retained_query = query("Snapshot", 10);
    retained_query.snapshot = SnapshotSelector::At(first.snapshot_id.clone());
    let mut service = SearchService::new(&mut store);
    let retained = service.search(retained_query).unwrap();
    assert_eq!(retained.slice.items.len(), 1);

    let mut missing_query = query("Different", 10);
    missing_query.snapshot = SnapshotSelector::At(first.snapshot_id.clone());
    assert!(matches!(
        service.search(missing_query),
        Err(gswiki_engine::EngineError::NotFound(_))
    ));
}

#[test]
fn cursor_cannot_be_reused_for_another_query() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish(&mut store, "Cursor Alpha", "cursor-a");
    publish(&mut store, "Cursor Beta", "cursor-b");
    let mut service = SearchService::new(&mut store);
    let first = service.search(query("Cursor", 1)).unwrap();
    let mut invalid = query("Other", 1);
    invalid.cursor = first.slice.next_cursor;
    assert!(service.search(invalid).is_err());
}

#[test]
fn graph_expansion_includes_related_candidates() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let root = publish(&mut store, "AlphaNode", "graph-root");
    let related = publish(&mut store, "BetaNode", "graph-related");
    let unrelated = publish(&mut store, "GammaNode", "graph-unrelated");
    {
        let mut canonical = CanonicalEngine::new(&mut store);
        canonical
            .publish(
                KnowledgeId::new(),
                gswiki_domain::CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
                    form: gswiki_domain::AssertionForm::Relation,
                    claim_text: None,
                    relation: Some(gswiki_domain::RelationPayload {
                        predicate_id: "depends_on".into(),
                        participants: vec![
                            gswiki_domain::RoleParticipant {
                                role_id: "source".into(),
                                ordinal: 0,
                                target: gswiki_domain::ParticipantTarget::Knowledge {
                                    id: root.clone(),
                                    basis_revision: None,
                                },
                            },
                            gswiki_domain::RoleParticipant {
                                role_id: "dependency".into(),
                                ordinal: 1,
                                target: gswiki_domain::ParticipantTarget::Knowledge {
                                    id: related.clone(),
                                    basis_revision: None,
                                },
                            },
                        ],
                        strength: None,
                        distribution: None,
                    }),
                    valid: gswiki_domain::ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("graph-test", "link root to related", "graph-link"),
            )
            .unwrap();
    }

    let mut service = SearchService::new(&mut store);
    let mut q = query("AlphaNode", 10);
    q.max_depth = 1;
    let outcome = service.search(q).unwrap();
    let found_ids: Vec<_> = outcome
        .slice
        .items
        .iter()
        .map(|item| item.knowledge_id.clone())
        .collect();
    assert!(found_ids.contains(&root));
    assert!(found_ids.contains(&related));
    assert!(!found_ids.contains(&unrelated));
    assert!(outcome.candidate_root.hash.as_str().starts_with("sha256:"));

    // max_depth=0 should not include graph neighbors
    let mut service2 = SearchService::new(&mut store);
    let shallow = service2.search(query("AlphaNode", 10)).unwrap();
    let shallow_ids: Vec<_> = shallow
        .slice
        .items
        .iter()
        .map(|item| item.knowledge_id.clone())
        .collect();
    assert!(shallow_ids.contains(&root));
    assert!(!shallow_ids.contains(&related));
}

#[test]
fn search_items_and_fused_candidates_expose_raw_rrf_and_routes() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish(&mut store, "P4", "raw-rrf-contract");
    let outcome = SearchService::new(&mut store)
        .search(query("P4", 10))
        .unwrap();
    let item = outcome
        .slice
        .items
        .iter()
        .find(|item| item.knowledge_id == id)
        .unwrap();
    let item_json = serde_json::to_value(item).unwrap();
    let relevance = item_json["relevance"].as_f64().unwrap();
    // Independent oracle for query P4: exact rank 0 contributes 3/(60+0+1),
    // while LIKE rank 0 contributes 0.4/(60+0+1) to total relevance only.
    let expected_direct = 3.0 / 61.0;
    let expected_total = expected_direct + 0.4 / 61.0;
    assert!((relevance - expected_total).abs() < 1e-12, "{relevance}");
    let direct_relevance = item_json["direct_relevance"].as_f64().unwrap();
    assert!((direct_relevance - expected_direct).abs() < 1e-12);
    assert!(item_json["match_routes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|route| route == "exact"));

    let artifacts = store.artifact_store().unwrap();
    let fused: Vec<serde_json::Value> =
        serde_json::from_slice(&artifacts.get(&outcome.fusion_root).unwrap()).unwrap();
    let candidate = fused
        .iter()
        .find(|candidate| candidate["knowledge_id"] == id.as_str())
        .unwrap();
    assert_eq!(candidate["relevance"].as_f64(), Some(relevance));
    assert_eq!(
        candidate["direct_relevance"].as_f64(),
        Some(direct_relevance)
    );
    assert_eq!(candidate["match_routes"], item_json["match_routes"]);
}
