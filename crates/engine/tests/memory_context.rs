//! [修改内容→影响范围→验证方式]
//! 记忆上下文集成测试：多 Agent + 信任 + 设备社交全流程。
#![allow(clippy::unwrap_used)]
#![allow(clippy::expect_used)]
//! 影响范围：测试，不改产品代码。
//! 验证方式：真实 DB 上的端到端验证。

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, EvidenceId, KnowledgeId, ParticipantTarget,
    RelationPayload, RevisionId, RoleParticipant, SourceId, SourceRevisionId, ValidInterval,
};
use gswiki_engine::{
    agent_brain, memory_context, memory_inject, memory_kind, CanonicalEngine, CommandControl,
    EvidenceService, MemoryScope, RegisterEvidenceInput, SearchService, Store,
};

fn setup_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    (dir, store)
}

fn context_request(prompt: &str) -> memory_context::MemoryContextRequest {
    memory_context::MemoryContextRequest {
        prompt: prompt.into(),
        agent_id: None,
        session_id: None,
        task_type: None,
        budget: None,
        memory_limit: None,
        allowlist: None,
        memory_scope: None,
    }
}

fn inject_request(prompt: &str) -> memory_inject::InjectRequest {
    memory_inject::InjectRequest {
        session_id: None,
        prompt: prompt.into(),
        max_chars: None,
        memory_limit: None,
        due_limit: None,
        allowlist: None,
        exclude: None,
        memory_scope: None,
    }
}

fn publish_assertion(store: &mut Store, text: &str) -> KnowledgeId {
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
            CommandControl::new("context-test", "publish assertion", id.as_str()),
        )
        .unwrap();
    id
}

fn publish_concept(store: &mut Store, name: &str, summary: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    publish_concept_revision(store, &id, name, summary, None, id.as_str());
    id
}

fn publish_concept_revision(
    store: &mut Store,
    id: &KnowledgeId,
    name: &str,
    summary: &str,
    expected_revision: Option<RevisionId>,
    key: &str,
) -> RevisionId {
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: summary.into(),
            },
            expected_revision,
            CommandControl::new("context-test", "publish concept", key),
        )
        .unwrap()
        .head_revisions[0]
        .revision_id
        .clone()
}

fn attach_evidence(
    store: &Store,
    knowledge_id: &KnowledgeId,
    revision_id: &RevisionId,
    effect: &str,
    source_name: &str,
) {
    let source = SourceId::new();
    let source_revision = SourceRevisionId::new();
    let evidence = EvidenceId::new();
    let service = EvidenceService::new(store);
    service
        .register_source(&source, "context-test", source_name)
        .unwrap();
    service
        .register_source_revision(
            &source_revision,
            &source,
            Some("1"),
            "source-hash",
            "2026-01-01T00:00:00Z",
        )
        .unwrap();
    service
        .register_evidence(&RegisterEvidenceInput {
            evidence_id: &evidence,
            source_revision_id: &source_revision,
            locator: "synthetic passage",
            excerpt: "synthetic evidence",
            content_hash: "evidence-hash",
            subject_id: knowledge_id,
            subject_revision: revision_id,
            effect,
        })
        .unwrap();
}

fn link_concepts(store: &mut Store, source: &KnowledgeId, target: &KnowledgeId) {
    CanonicalEngine::new(store)
        .publish(
            KnowledgeId::new(),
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
                "context-test",
                "link concepts",
                &format!("link:{}:{}", source.as_str(), target.as_str()),
            ),
        )
        .unwrap();
}

fn mark_episode(store: &Store, id: &KnowledgeId, session_id: &str) {
    memory_kind::mark_kind(
        store,
        id.as_str(),
        memory_kind::MemoryKind::Episodic,
        Some("preference"),
        Some(session_id),
        0.8,
    )
    .unwrap();
}

fn assert_neutral(response: &memory_context::MemoryContextResponse) {
    let trust = &response.trust_summary;
    let neutral = !response.should_inject
        && response.items.is_empty()
        && response.due.is_empty()
        && response.session_context.is_empty()
        && response.injection.is_empty()
        && response.agent_notes.is_empty()
        && trust.verified == 0
        && trust.corroborated == 0
        && trust.single_source == 0
        && trust.unverified == 0;
    assert!(
        neutral,
        "expected a completely silent context: {response:?}"
    );
}

#[test]
fn multi_agent_context_injection() {
    let (_d, mut store) = setup_store();

    // 主 Agent 请求上下文
    let result = memory_context::build_context(
        &mut store,
        memory_context::MemoryContextRequest {
            prompt: "分析订单异常".into(),
            agent_id: Some("main".into()),
            session_id: Some("sess_001".into()),
            task_type: Some(memory_context::TaskType::Question),
            budget: Some(800),
            memory_limit: Some(3),
            allowlist: None,
            memory_scope: None,
        },
    )
    .unwrap();

    assert!(result.elapsed_ms < 5000, "should complete within 5s");
    assert!(
        !result.injection.is_empty() || result.items.is_empty(),
        "injection or empty"
    );
}

#[test]
fn agent_learning_loop() {
    let (_d, mut store) = setup_store();

    // 记录失败
    let result = agent_brain::learn(
        &mut store,
        agent_brain::AgentLearnRequest {
            agent_id: "muse".into(),
            harness_id: None,
            session_id: Some("sess_001".into()),
            task: "处理退款".into(),
            outcome: agent_brain::LearnOutcome::Failure,
            action: "直接退款".into(),
            result: "用户不满".into(),
            user_correction: Some("应该先确认原因".into()),
        },
    )
    .unwrap();

    assert!(result.queued_for_review);
    assert_eq!(result.memory_kind, Some("episodic".into()));
}

#[test]
fn device_social_registration() {
    let (_d, store) = setup_store();

    let info = memory_context::DeviceInfo {
        device_id: "iphone_15".into(),
        device_type: "mobile".into(),
        last_seen: chrono::Utc::now().to_rfc3339(),
        session_id: Some("sess_mobile".into()),
    };

    memory_context::register_device(&store, &info).unwrap();
    let devices = memory_context::list_devices(&store).unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_type, "mobile");
}

#[test]
fn autonomy_gradient() {
    let mut engine = agent_brain::AutonomyEngine::new();

    // 高置信度自动执行
    assert_eq!(
        engine.decide("deploy", 0.95),
        agent_brain::AutonomyDecision::AutoExecute
    );
    // 低置信度请求人类
    assert_eq!(
        engine.decide("delete", 0.2),
        agent_brain::AutonomyDecision::Reject
    );

    // 学习人类决策
    engine.learn_from_human("deploy", true);
    let confidence = engine.confidence_for("deploy");
    assert_eq!(confidence, 1.0);
}

#[test]
fn memory_kind_classification() {
    // 语义/情景/程序分类
    assert_eq!(
        memory_kind::MemoryKind::from_capture_kind("fact"),
        memory_kind::MemoryKind::Semantic
    );
    assert_eq!(
        memory_kind::MemoryKind::from_capture_kind("preference"),
        memory_kind::MemoryKind::Episodic
    );
    assert_eq!(
        memory_kind::MemoryKind::from_capture_kind("gotcha"),
        memory_kind::MemoryKind::Procedural
    );
}

#[test]
fn memory_relations_return_neighbours_not_self_loops() {
    // The relation lookup used to select the same column for both endpoints, so every
    // result was "node is related to node".
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ParticipantTarget,
        RelationPayload, RoleParticipant, ValidInterval,
    };
    use gswiki_engine::{CanonicalEngine, CommandControl};

    let (_d, mut store) = setup_store();

    let publish = |store: &mut Store, name: &str| {
        let id = KnowledgeId::new();
        CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: "relation fixture".into(),
                },
                None,
                CommandControl::new("test", "fixture", &format!("fixture:{name}")),
            )
            .expect("publish");
        id
    };

    let source = publish(&mut store, "relation source");
    let target = publish(&mut store, "relation target");
    let stranger = publish(&mut store, "relation stranger");

    CanonicalEngine::new(&mut store)
        .publish(
            KnowledgeId::new(),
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
            CommandControl::new("test", "link", "relation-link"),
        )
        .expect("publish relation");

    let relations = memory_context::get_memory_relations(&store, source.as_str(), 10).unwrap();
    assert!(!relations.is_empty(), "the source must have a neighbour");
    for relation in &relations {
        assert_ne!(
            relation.from_id, relation.to_id,
            "a relation must not point at itself"
        );
        assert_ne!(
            relation.to_id,
            source.as_str(),
            "the input must not be its own neighbour"
        );
        assert_ne!(
            relation.to_id,
            stranger.as_str(),
            "an unrelated object must not appear as a neighbour"
        );
    }
    assert!(
        relations.iter().any(|r| r.to_id == target.as_str()),
        "the linked object must be among the neighbours: {relations:?}"
    );
}

#[test]
fn trust_transparency() {
    let (_d, mut store) = setup_store();

    let result = memory_context::build_context(
        &mut store,
        memory_context::MemoryContextRequest {
            prompt: "知识图谱 关系".into(),
            agent_id: Some("research".into()),
            session_id: None,
            task_type: None,
            budget: Some(600),
            memory_limit: Some(3),
            allowlist: None,
            memory_scope: None,
        },
    )
    .unwrap();

    // 信任摘要应该有计数
    let total = result.trust_summary.verified
        + result.trust_summary.corroborated
        + result.trust_summary.single_source
        + result.trust_summary.unverified;
    assert_eq!(total, result.items.len() as u32);
}

#[test]
fn unrelated_p4_context_with_recent_session_is_silent() {
    let (_d, mut store) = setup_store();
    let unrelated = publish_assertion(&mut store, "项目交付状态：本周文档已归档，等待后续安排。");
    let recent = publish_assertion(&mut store, "最近会话讨论了其他项目的发布安排。");
    mark_episode(&store, &recent, "sess-p4-negative");
    gswiki_engine::record_access(
        &mut store,
        &[unrelated.clone(), recent.clone()],
        "context-negative",
    )
    .unwrap();

    let prompt = "完成P4 交付状态";
    let primary = memory_inject::inject(&mut store, inject_request(prompt)).unwrap();
    assert!(
        !primary.should_inject,
        "test premise: the primary gate rejects this fixture: {:?}",
        primary.hits
    );

    let mut request = context_request(prompt);
    request.session_id = Some("sess-p4-negative".into());
    let response = memory_context::build_context(&mut store, request).unwrap();
    assert_neutral(&response);
}

#[test]
fn direct_p4_and_gs_wiki_knowledge_is_injected() {
    let (_d, mut store) = setup_store();
    let concept = publish_concept(&mut store, "P4", "GS Wiki 第四阶段验收标识。");
    let assertion = publish_assertion(&mut store, "GS Wiki P4 的交付状态包括契约测试与检索验证。");

    for prompt in ["P4", "完成P4 GS Wiki"] {
        let primary = memory_inject::inject(&mut store, inject_request(prompt)).unwrap();
        assert!(primary.should_inject, "test premise for {prompt:?}");

        let response = memory_context::build_context(&mut store, context_request(prompt)).unwrap();
        assert!(response.should_inject, "{prompt:?} must enable injection");
        assert!(!response.items.is_empty(), "{prompt:?} must produce items");
        assert!(!response.injection.is_empty(), "{prompt:?} must inject");
        assert!(
            response.items.iter().any(|item| {
                item.knowledge_id == concept.as_str() || item.knowledge_id == assertion.as_str()
            }),
            "{prompt:?} must return direct P4 knowledge: {:?}",
            response.items
        );
        if prompt == "P4" {
            let item = response
                .items
                .iter()
                .find(|item| item.knowledge_id == concept.as_str())
                .unwrap();
            assert_eq!(item.trust, memory_context::TrustLevel::Unverified);
            assert_eq!(
                item.evidence_count, 0,
                "a normal missing integrity row is unknown, not an error"
            );
        }
    }
}

#[test]
fn context_score_is_direct_rrf_not_usability() {
    let (_d, mut store) = setup_store();
    let id = publish_assertion(&mut store, "分数透明 验证条目 直接相关性。");
    gswiki_engine::integrity::rebuild(&store).unwrap();
    store
        .connection()
        .execute(
            "UPDATE canonical_claim_state SET usability=0.99 WHERE knowledge_id=?1",
            [id.as_str()],
        )
        .unwrap();

    let prompt = "分数透明 验证条目";
    let primary = memory_inject::inject(&mut store, inject_request(prompt)).unwrap();
    let hit = primary
        .hits
        .iter()
        .find(|hit| hit.knowledge_id == id.as_str())
        .unwrap();
    assert_eq!(hit.usability, Some(0.99), "test premise");

    let response = memory_context::build_context(&mut store, context_request(prompt)).unwrap();
    let item = response
        .items
        .iter()
        .find(|item| item.knowledge_id == id.as_str())
        .unwrap();
    let direct = hit.direct_relevance.unwrap();
    assert!(
        (item.score - direct).abs() < 1e-12,
        "score must be direct RRF {direct}, not usability {:?}: {item:?}",
        hit.usability
    );
    assert_eq!(item.direct_relevance, hit.direct_relevance);
    assert_eq!(item.total_relevance, Some(hit.score));
    assert_eq!(item.usability, hit.usability);
    assert_eq!(item.match_routes, hit.match_routes);
}

#[test]
fn well_corroborated_grounding_is_not_a_verified_assessment() {
    let (_d, mut store) = setup_store();
    let id = KnowledgeId::new();
    let head = publish_concept_revision(
        &mut store,
        &id,
        "TrustHeadToken",
        "current supported head",
        None,
        "trust-head-v1",
    );
    for source in ["source-a", "source-b", "source-c"] {
        attach_evidence(&store, &id, &head, "supports", source);
    }
    gswiki_engine::integrity::rebuild(&store).unwrap();
    let state = gswiki_engine::integrity::integrity_for(&store, id.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(state.grounding, "well_corroborated", "test premise");
    assert_eq!(state.evidence_count, 3, "test premise");

    let response =
        memory_context::build_context(&mut store, context_request("TrustHeadToken")).unwrap();
    let item = response
        .items
        .iter()
        .find(|item| item.knowledge_id == id.as_str())
        .unwrap();
    assert_eq!(
        item.trust,
        memory_context::TrustLevel::Corroborated,
        "multi-source support is not an assessment verdict"
    );
    assert_eq!(item.evidence_count, 3);
    assert_eq!(response.trust_summary.verified, 0);
    assert_eq!(response.trust_summary.corroborated, 1);
}

#[test]
fn old_revision_support_does_not_inflate_current_head_trust() {
    let (_d, mut store) = setup_store();
    let id = KnowledgeId::new();
    let old = publish_concept_revision(
        &mut store,
        &id,
        "HeadEvidenceToken",
        "old supported revision",
        None,
        "head-evidence-v1",
    );
    for source in ["old-source-a", "old-source-b", "old-source-c"] {
        attach_evidence(&store, &id, &old, "supports", source);
    }
    let head = publish_concept_revision(
        &mut store,
        &id,
        "HeadEvidenceToken",
        "current unsupported revision",
        Some(old),
        "head-evidence-v2",
    );
    attach_evidence(&store, &id, &head, "refutes", "current-refutation");
    gswiki_engine::integrity::rebuild(&store).unwrap();
    let state = gswiki_engine::integrity::integrity_for(&store, id.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(state.grounding, "unsupported", "test premise");
    assert_eq!(state.evidence_count, 0, "test premise");

    let response =
        memory_context::build_context(&mut store, context_request("HeadEvidenceToken")).unwrap();
    let item = response
        .items
        .iter()
        .find(|item| item.knowledge_id == id.as_str())
        .unwrap();
    assert_ne!(item.trust, memory_context::TrustLevel::Verified);
    assert_eq!(item.trust, memory_context::TrustLevel::Unverified);
    assert_eq!(
        item.evidence_count, 0,
        "old supports and current refutes are not current-head support"
    );
    assert_eq!(response.trust_summary.verified, 0);
}

#[test]
fn usability_does_not_change_primary_hit_order() {
    let (_d, mut store) = setup_store();
    publish_assertion(&mut store, "顺序保持 验证条目 第一项。");
    publish_assertion(&mut store, "顺序保持 验证条目 第二项。");
    gswiki_engine::integrity::rebuild(&store).unwrap();

    let prompt = "顺序保持 验证条目";
    let query = gswiki_domain::QuerySpec::for_text(prompt, 10);
    let initial = SearchService::new(&mut store)
        .search(query.clone())
        .unwrap();
    assert_eq!(initial.slice.items.len(), 2, "test premise");
    let initial_ids: Vec<String> = initial
        .slice
        .items
        .iter()
        .map(|item| item.knowledge_id.as_str().to_owned())
        .collect();
    for (id, usability) in [(&initial_ids[0], 0.01), (&initial_ids[1], 0.99)] {
        store
            .connection()
            .execute(
                "UPDATE canonical_claim_state SET usability=?1 WHERE knowledge_id=?2",
                rusqlite::params![usability, id],
            )
            .unwrap();
    }
    let decorated = SearchService::new(&mut store).search(query).unwrap();
    let search_ids: Vec<String> = decorated
        .slice
        .items
        .iter()
        .map(|item| item.knowledge_id.as_str().to_owned())
        .collect();
    assert_eq!(search_ids, initial_ids, "test premise: stable search order");

    let primary = memory_inject::inject(&mut store, inject_request(prompt)).unwrap();
    let direct_ids: Vec<String> = primary
        .hits
        .iter()
        .filter(|hit| !hit.from_graph)
        .map(|hit| hit.knowledge_id.clone())
        .collect();
    assert_eq!(
        direct_ids, search_ids,
        "test premise: primary preserves order"
    );

    let mut request = context_request(prompt);
    request.task_type = Some(memory_context::TaskType::Question);
    let response = memory_context::build_context(&mut store, request).unwrap();
    let actual_ids: Vec<String> = response
        .items
        .iter()
        .map(|item| item.knowledge_id.clone())
        .collect();
    assert_eq!(
        actual_ids, direct_ids,
        "context must not re-sort by usability, trust, or task type"
    );
}

#[test]
fn like_or_graph_only_recall_is_silent() {
    let (_d, mut store) = setup_store();
    let seed = publish_concept(&mut store, "内存宫殿", "palace");
    let neighbour = publish_concept(&mut store, "宫殿索引", "index");
    link_concepts(&mut store, &seed, &neighbour);

    let prompt = "内存 请给出足够多的上下文";
    let primary = memory_inject::inject(&mut store, inject_request(prompt)).unwrap();
    assert!(!primary.should_inject, "test premise: LIKE/graph only");

    let response = memory_context::build_context(&mut store, context_request(prompt)).unwrap();
    assert_neutral(&response);
}

#[test]
fn allowlist_without_eligible_hits_does_not_leak_session() {
    let (_d, mut store) = setup_store();
    publish_concept(&mut store, "P4", "GS Wiki 第四阶段验收标识。");
    let allowed_but_ineligible =
        publish_assertion(&mut store, "项目交付状态：本周文档已归档，等待后续安排。");
    mark_episode(&store, &allowed_but_ineligible, "sess-allowlist");

    let prompt = "完成P4 交付状态";
    let allowlist = vec![allowed_but_ineligible.as_str().to_owned()];
    let mut primary_request = inject_request(prompt);
    primary_request.allowlist = Some(allowlist.clone());
    let primary = memory_inject::inject(&mut store, primary_request).unwrap();
    assert!(!primary.should_inject, "test premise: no eligible hit");

    let mut request = context_request(prompt);
    request.session_id = Some("sess-allowlist".into());
    request.allowlist = Some(allowlist);
    let response = memory_context::build_context(&mut store, request).unwrap();
    assert_neutral(&response);
}

#[test]
fn positive_session_context_contains_only_direct_hit_ids() {
    let (_d, mut store) = setup_store();
    let direct = publish_concept(&mut store, "P4", "GS Wiki 第四阶段验收标识。");
    let unrelated = publish_assertion(&mut store, "同一会话里的无关近期事件。");
    mark_episode(&store, &direct, "sess-positive");
    mark_episode(&store, &unrelated, "sess-positive");

    let mut request = context_request("完成P4 GS Wiki");
    request.session_id = Some("sess-positive".into());
    let response = memory_context::build_context(&mut store, request).unwrap();
    let direct_item = response
        .items
        .iter()
        .find(|item| item.knowledge_id == direct.as_str())
        .expect("direct hit must be present");
    assert_eq!(
        direct_item.memory_kind.as_deref(),
        Some("episodic"),
        "a non-semantic direct hit must retain its memory classification"
    );
    assert!(
        response
            .session_context
            .iter()
            .any(|event| event.knowledge_id == direct.as_str()),
        "the hit's own session event should remain: {:?}",
        response.session_context
    );
    assert!(
        response
            .session_context
            .iter()
            .all(|event| event.knowledge_id != unrelated.as_str()),
        "an unrelated recent event must not hitchhike: {:?}",
        response.session_context
    );
    assert!(
        response.session_context.iter().all(|event| response
            .items
            .iter()
            .any(|item| item.knowledge_id == event.knowledge_id)),
        "every session event must belong to a direct hit"
    );
}

#[test]
fn graph_neighbours_are_not_context_items_or_due_reviews() {
    let (_d, mut store) = setup_store();
    let seed = publish_concept(&mut store, "GraphSeedUnique", "graph seed summary");
    let neighbour = publish_concept(&mut store, "GraphNeighborUnique", "graph neighbour summary");
    link_concepts(&mut store, &seed, &neighbour);
    gswiki_engine::record_access(
        &mut store,
        &[seed.clone(), neighbour.clone()],
        "context-graph",
    )
    .unwrap();

    let prompt = "GraphSeedUnique";
    let primary = memory_inject::inject(&mut store, inject_request(prompt)).unwrap();
    assert!(
        primary
            .hits
            .iter()
            .any(|hit| hit.from_graph && hit.knowledge_id == neighbour.as_str()),
        "test premise: primary attaches the graph neighbour"
    );
    assert!(
        primary
            .due
            .iter()
            .any(|item| item.knowledge_id == neighbour.as_str()),
        "test premise: primary due contains the graph neighbour"
    );

    let response = memory_context::build_context(&mut store, context_request(prompt)).unwrap();
    assert!(
        response
            .items
            .iter()
            .any(|item| item.knowledge_id == seed.as_str()),
        "the direct seed must remain"
    );
    assert!(
        response
            .items
            .iter()
            .all(|item| item.knowledge_id != neighbour.as_str()),
        "graph-only context must not become a current fact"
    );
    assert!(
        response
            .due
            .iter()
            .all(|item| item.knowledge_id != neighbour.as_str()),
        "due reviews must also be limited to eligible direct hits"
    );
}

#[test]
fn empty_and_low_information_prompts_match_primary_semantics() {
    for prompt in ["", "   ", "hi", "好的", "继续"] {
        let (_d, mut store) = setup_store();
        let primary = memory_inject::inject(&mut store, inject_request(prompt)).unwrap();
        assert!(!primary.should_inject, "test premise for {prompt:?}");
        let response = memory_context::build_context(&mut store, context_request(prompt)).unwrap();
        assert_neutral(&response);
    }
}

#[test]
fn graph_due_limit_does_not_starve_direct_reviews() {
    let (_d, mut store) = setup_store();
    let seed = publish_concept(&mut store, "GraphDueSeedUnique", "direct graph due seed");
    let mut neighbours = Vec::new();
    let mut all_ids = vec![seed.clone()];
    for index in 0..4 {
        let neighbour = publish_concept(
            &mut store,
            &format!("GraphDueNeighbour{index}Unique"),
            "graph-only due neighbour",
        );
        link_concepts(&mut store, &seed, &neighbour);
        neighbours.push(neighbour.clone());
        all_ids.push(neighbour);
    }
    gswiki_engine::record_access(&mut store, &all_ids, "context-graph-due").unwrap();
    for (index, id) in neighbours.iter().enumerate() {
        store
            .connection()
            .execute(
                "UPDATE canonical_memory_state SET due_at=?1 WHERE knowledge_id=?2",
                rusqlite::params![format!("2020-01-0{}T00:00:00Z", index + 1), id.as_str()],
            )
            .unwrap();
    }
    store
        .connection()
        .execute(
            "UPDATE canonical_memory_state SET due_at='2021-01-01T00:00:00Z' WHERE knowledge_id=?1",
            [seed.as_str()],
        )
        .unwrap();

    let prompt = "GraphDueSeedUnique";
    let mut primary_request = inject_request(prompt);
    primary_request.memory_limit = Some(10);
    primary_request.due_limit = Some(3);
    let primary = memory_inject::inject(&mut store, primary_request).unwrap();
    assert_eq!(primary.due.len(), 3, "test premise: primary due is full");
    assert!(
        primary
            .due
            .iter()
            .all(|item| item.knowledge_id != seed.as_str()),
        "test premise: three graph reviews crowd out the direct seed"
    );

    let mut request = context_request(prompt);
    request.memory_limit = Some(10);
    let response = memory_context::build_context(&mut store, request).unwrap();
    assert!(
        response
            .due
            .iter()
            .any(|item| item.knowledge_id == seed.as_str()),
        "direct due reviews must be limited after filtering, got {:?}",
        response.due
    );
    assert!(
        response
            .due
            .iter()
            .all(|item| item.knowledge_id == seed.as_str()),
        "graph-only reviews must stay out of context"
    );
}

#[test]
fn unrelated_session_limit_does_not_starve_direct_events() {
    let (_d, mut store) = setup_store();
    let direct = publish_concept(&mut store, "P4", "GS Wiki 第四阶段验收标识。");
    mark_episode(&store, &direct, "sess-crowded");
    let older = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    store
        .connection()
        .execute(
            "UPDATE canonical_memory_kind SET occurred_at=?1 WHERE knowledge_id=?2",
            rusqlite::params![older, direct.as_str()],
        )
        .unwrap();
    for index in 0..6 {
        let unrelated = publish_assertion(&mut store, &format!("无关近期事件 {index}。"));
        mark_episode(&store, &unrelated, "sess-crowded");
    }

    let mut request = context_request("完成P4 GS Wiki");
    request.session_id = Some("sess-crowded".into());
    let response = memory_context::build_context(&mut store, request).unwrap();
    assert!(
        response
            .items
            .iter()
            .any(|item| item.knowledge_id == direct.as_str()),
        "test premise: direct item exists"
    );
    assert!(
        response
            .session_context
            .iter()
            .any(|event| event.knowledge_id == direct.as_str()),
        "five unrelated events must not hide the direct event: {:?}",
        response.session_context
    );
    assert!(
        response
            .session_context
            .iter()
            .all(|event| event.knowledge_id == direct.as_str()),
        "only direct-hit events belong in context"
    );
}

#[test]
fn budgets_without_a_complete_direct_item_are_silent() {
    for budget in [0, 1, 80] {
        let (_d, mut store) = setup_store();
        publish_concept(&mut store, "P4", "GS Wiki 第四阶段验收标识。");
        let mut request = context_request("P4");
        request.budget = Some(budget);
        let response = memory_context::build_context(&mut store, request).unwrap();
        assert_neutral(&response);
    }

    let (_d, mut store) = setup_store();
    let direct = publish_concept(&mut store, "P4", "GS Wiki 第四阶段验收标识。");
    let mut request = context_request("P4");
    request.budget = Some(500);
    let response = memory_context::build_context(&mut store, request).unwrap();
    assert!(response.should_inject);
    assert!(
        response.injection.contains(direct.as_str()),
        "the positive budget control must render a complete direct item"
    );
}

#[test]
fn context_integrity_read_failure_is_propagated() {
    let (_d, mut store) = setup_store();
    publish_concept(
        &mut store,
        "IntegrityFaultToken",
        "full integrity read fault fixture",
    );
    gswiki_engine::integrity::rebuild(&store).unwrap();
    store
        .connection()
        .execute("ALTER TABLE canonical_claim_state DROP COLUMN reasons", [])
        .unwrap();

    let prompt = "IntegrityFaultToken";
    let primary = memory_inject::inject(&mut store, inject_request(prompt)).unwrap();
    assert!(
        primary.should_inject,
        "test premise: Search only needs grounding/usability and still succeeds"
    );

    let result = memory_context::build_context(&mut store, context_request(prompt));
    assert!(
        result.is_err(),
        "the full ClaimIntegrity read fails after dropping reasons; context must not swallow it"
    );
}

fn scoped_context_request(
    prompt: &str,
    scope: &MemoryScope,
) -> memory_context::MemoryContextRequest {
    serde_json::from_value(serde_json::json!({
        "prompt": prompt,
        "memory_scope": scope,
    }))
    .unwrap()
}

fn set_context_scoped_review(store: &Store, id: &KnowledgeId, scope: &MemoryScope, due_at: &str) {
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_review_state_v2(
            knowledge_id,scope_type,scope_id,due_at,importance,review_status,created_at,updated_at
         ) VALUES (?1,?2,?3,?4,0.8,'scheduled','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            rusqlite::params![
                id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id,
                due_at
            ],
        )
        .unwrap();
}

fn assert_context_search_identity(
    response: &memory_context::MemoryContextResponse,
    scope_id: &str,
) {
    let wire = serde_json::to_value(response).unwrap();
    assert!(
        wire["decision_id"].is_string(),
        "missing context decision: {wire}"
    );
    assert!(
        wire["rank_state_epoch"].is_u64(),
        "missing context epoch: {wire}"
    );
    assert_eq!(wire["memory_scope"]["scope_id"], scope_id);
}

#[test]
fn session_scope_must_exactly_match_request_session_id() {
    let (_d, mut store) = setup_store();
    let scope = MemoryScope::session("session-a").unwrap();
    for session_id in [None, Some("session-b")] {
        let request =
            serde_json::from_value::<memory_context::MemoryContextRequest>(serde_json::json!({
                "prompt": "hi",
                "session_id": session_id,
                "memory_scope": &scope,
            }))
            .unwrap();
        assert!(
            memory_context::build_context(&mut store, request).is_err(),
            "session scope must reject mismatched session_id {session_id:?}"
        );
    }

    let matching =
        serde_json::from_value::<memory_context::MemoryContextRequest>(serde_json::json!({
            "prompt": "hi",
            "session_id": "session-a",
            "memory_scope": &scope,
        }))
        .unwrap();
    assert!(memory_context::build_context(&mut store, matching).is_ok());
}

#[test]
fn context_preserves_search_identity_on_direct_empty_and_budget_early_returns() {
    let (_d, mut store) = setup_store();
    publish_concept(
        &mut store,
        "Context Identity Token",
        "direct identity fixture",
    );
    let scope = MemoryScope::harness("context-identity").unwrap();

    let empty_request =
        serde_json::from_value::<memory_context::MemoryContextRequest>(serde_json::json!({
            "prompt": "Context Identity Token",
            "allowlist": [],
            "memory_scope": &scope,
        }))
        .unwrap();
    let empty = memory_context::build_context(&mut store, empty_request).unwrap();
    assert_neutral(&empty);
    assert_context_search_identity(&empty, "context-identity");

    let budget_request =
        serde_json::from_value::<memory_context::MemoryContextRequest>(serde_json::json!({
            "prompt": "Context Identity Token",
            "budget": 0,
            "memory_scope": &scope,
        }))
        .unwrap();
    let budget = memory_context::build_context(&mut store, budget_request).unwrap();
    assert_neutral(&budget);
    assert_context_search_identity(&budget, "context-identity");

    let direct = memory_context::build_context(
        &mut store,
        scoped_context_request("Context Identity Token", &scope),
    )
    .unwrap();
    assert!(!direct.items.is_empty());
    assert_context_search_identity(&direct, "context-identity");

    let no_search =
        memory_context::build_context(&mut store, scoped_context_request("hi", &scope)).unwrap();
    let wire = serde_json::to_value(no_search).unwrap();
    assert!(wire["decision_id"].is_null());
    assert!(wire["rank_state_epoch"].is_null());
    assert!(wire["memory_scope"].is_null());
}

#[test]
fn context_scoped_due_uses_direct_ids_and_does_not_fall_back_to_legacy() {
    let (_d, mut store) = setup_store();
    let seed = publish_concept(&mut store, "Context Scoped Due Seed", "direct due seed");
    let graph = publish_concept(&mut store, "Context Scoped Due Graph", "graph-only due");
    link_concepts(&mut store, &seed, &graph);
    let scope = MemoryScope::harness("context-scoped-due").unwrap();
    set_context_scoped_review(&store, &seed, &scope, "2021-01-01T00:00:00Z");
    set_context_scoped_review(&store, &graph, &scope, "2020-01-01T00:00:00Z");
    let request = scoped_context_request("Context Scoped Due Seed", &scope);

    let response = memory_context::build_context(&mut store, request.clone()).unwrap();
    assert_eq!(response.due.len(), 1);
    assert_eq!(response.due[0].knowledge_id, seed.as_str());

    store.connection().execute(
        "DELETE FROM canonical_memory_review_state_v2 WHERE scope_type='harness' AND scope_id=?1",
        [scope.scope_id.as_str()],
    ).unwrap();
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_state(
            knowledge_id,due_at,importance,created_at,updated_at
         ) VALUES (?1,'2020-01-01T00:00:00Z',0.8,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            [seed.as_str()],
        )
        .unwrap();
    let no_fallback = memory_context::build_context(&mut store, request).unwrap();
    assert!(
        no_fallback.due.is_empty(),
        "scoped context must not read legacy due"
    );

    let legacy =
        memory_context::build_context(&mut store, context_request("Context Scoped Due Seed"))
            .unwrap();
    assert!(legacy
        .due
        .iter()
        .any(|item| item.knowledge_id == seed.as_str()));
}

#[test]
fn context_never_uses_minimum_budget_to_render_short_direct_hits() {
    let (_d, mut store) = setup_store();
    let id = KnowledgeId::from_value("kno_p4".to_string()).unwrap();
    let revision = publish_concept_revision(&mut store, &id, "P4", "", None, "short-p4");
    attach_evidence(&store, &id, &revision, "supports", "strict-budget-a");
    attach_evidence(&store, &id, &revision, "supports", "strict-budget-b");
    gswiki_engine::integrity::rebuild(&store).unwrap();
    let scope = MemoryScope::harness("context-strict-budget").unwrap();

    for budget in [0, 1] {
        let request =
            serde_json::from_value::<memory_context::MemoryContextRequest>(serde_json::json!({
                "prompt": "P4",
                "agent_id": "quiet",
                "budget": budget,
                "memory_scope": &scope,
            }))
            .unwrap();
        let response = memory_context::build_context(&mut store, request).unwrap();
        assert_neutral(&response);
        assert!(response.injection.chars().count() <= budget);
        assert_context_search_identity(&response, "context-strict-budget");
    }

    let boundary =
        serde_json::from_value::<memory_context::MemoryContextRequest>(serde_json::json!({
            "prompt": "P4",
            "agent_id": "quiet",
            "budget": 79,
            "memory_scope": &scope,
        }))
        .unwrap();
    let response = memory_context::build_context(&mut store, boundary).unwrap();
    assert!(
        response.should_inject,
        "the short fixture fits exactly within 79 chars"
    );
    assert!(response.injection.chars().count() <= 79);
    assert_context_search_identity(&response, "context-strict-budget");

    let positive =
        serde_json::from_value::<memory_context::MemoryContextRequest>(serde_json::json!({
            "prompt": "P4",
            "agent_id": "quiet",
            "budget": 500,
            "memory_scope": &scope,
        }))
        .unwrap();
    let response = memory_context::build_context(&mut store, positive).unwrap();
    assert!(!response.items.is_empty());
    assert!(!response.injection.is_empty());
    assert!(response.injection.chars().count() <= 500);
}
