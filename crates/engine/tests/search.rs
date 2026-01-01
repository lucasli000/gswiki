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
    assert!(service.search(missing_query).is_err());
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
