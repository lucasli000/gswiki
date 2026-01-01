//! [修改内容→影响范围→验证方式]
//! 记忆上下文集成测试：多 Agent + 信任 + 设备社交全流程。
#![allow(clippy::unwrap_used)]
#![allow(clippy::expect_used)]
//! 影响范围：测试，不改产品代码。
//! 验证方式：真实 DB 上的端到端验证。

use gswiki_engine::{agent_brain, memory_context, memory_kind, Store};

fn setup_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    (dir, store)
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
