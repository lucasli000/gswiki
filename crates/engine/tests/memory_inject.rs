#![allow(clippy::unwrap_used)]

// [修改内容→影响范围→验证方式]
// 将 Inject 外层缓存反例改为每请求实时计算与持久审计；仅影响本集成测试，
// 通过 cargo test -p gswiki-engine --test memory_inject 验证 C0 RED 与既有反例。

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, RevisionId, ValidInterval,
};
use gswiki_engine::{
    memory_inject::{inject, inject_compute_with_embedder, inject_with_embedder, InjectRequest},
    memory_kind,
    model::Embedder,
    retire_recall,
    vector::VectorIndex,
    CanonicalEngine, CommandControl, MemoryScope, Store,
};

static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct StaticEmbedder {
    model: &'static str,
    dim: usize,
}

// Process-wide ranker state is restored on both success and panic. TEST_LOCK serializes
// every test in this binary, so no other local test can observe a temporary value.
struct RankerEnvGuard {
    previous: Option<std::ffi::OsString>,
}

impl RankerEnvGuard {
    fn new(value: &str) -> Self {
        let previous = std::env::var_os("GSWIKI_RANKER");
        std::env::set_var("GSWIKI_RANKER", value);
        Self { previous }
    }

    fn set(&self, value: &str) {
        std::env::set_var("GSWIKI_RANKER", value);
    }
}

impl Drop for RankerEnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("GSWIKI_RANKER", value),
            None => std::env::remove_var("GSWIKI_RANKER"),
        }
    }
}

fn unscoped_request(prompt: &str) -> InjectRequest {
    InjectRequest {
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

fn run_and_audit_counts(store: &Store) -> (i64, i64) {
    store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM canonical_search_run),
                    (SELECT COUNT(*) FROM audit_operations)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

fn count_decisions(store: &Store) -> i64 {
    store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_recall_decision",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn publish_concept(store: &mut Store, name: &str, summary: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: summary.into(),
            },
            None,
            CommandControl::new("inject-scope-test", "publish concept", id.as_str()),
        )
        .unwrap();
    id
}

fn publish_scoped_assertion(store: &mut Store, text: &str) -> KnowledgeId {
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
            CommandControl::new("inject-scope-test", "publish assertion", id.as_str()),
        )
        .unwrap();
    id
}

fn scoped_request(prompt: &str, scope: &MemoryScope) -> InjectRequest {
    serde_json::from_value(serde_json::json!({
        "prompt": prompt,
        "memory_scope": &scope,
    }))
    .unwrap()
}

fn link_concepts(store: &mut Store, source: &KnowledgeId, target: &KnowledgeId) -> KnowledgeId {
    use gswiki_domain::{ParticipantTarget, RelationPayload, RoleParticipant};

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
                "inject-scope-test",
                "link concepts",
                &format!("link:{}:{}", source.as_str(), target.as_str()),
            ),
        )
        .unwrap();
    relation_id
}

fn revise_relation(
    store: &mut Store,
    relation_id: &KnowledgeId,
    source: &KnowledgeId,
    target: &KnowledgeId,
) {
    use gswiki_domain::{ParticipantTarget, RelationPayload, RoleParticipant};

    let head: String = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [relation_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let expected = RevisionId::from_value(head).unwrap();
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
            Some(expected),
            CommandControl::new(
                "inject-scope-test",
                "revise relation",
                &format!("revise:{}:{}", relation_id.as_str(), target.as_str()),
            ),
        )
        .unwrap();
}

fn set_scoped_review(
    store: &Store,
    id: &KnowledgeId,
    scope: &MemoryScope,
    due_at: &str,
    importance: f64,
    status: &str,
) {
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_review_state_v2(
            knowledge_id,scope_type,scope_id,due_at,importance,review_status,created_at,updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')
         ON CONFLICT(knowledge_id,scope_type,scope_id) DO UPDATE SET
            due_at=excluded.due_at,importance=excluded.importance,
            review_status=excluded.review_status",
            rusqlite::params![
                id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id,
                due_at,
                importance,
                status
            ],
        )
        .unwrap();
}

fn set_legacy_review(store: &Store, id: &KnowledgeId, due_at: &str, importance: f64) {
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_state(
            knowledge_id,due_at,importance,created_at,updated_at
         ) VALUES (?1,?2,?3,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')
         ON CONFLICT(knowledge_id) DO UPDATE SET
            due_at=excluded.due_at,importance=excluded.importance",
            rusqlite::params![id.as_str(), due_at, importance],
        )
        .unwrap();
}

fn assert_search_identity(result: &gswiki_engine::memory_inject::InjectResult, scope_id: &str) {
    let wire = serde_json::to_value(result).unwrap();
    assert!(wire["decision_id"].is_string(), "missing decision: {wire}");
    assert!(wire["rank_state_epoch"].is_u64(), "missing epoch: {wire}");
    assert_eq!(wire["memory_scope"]["scope_id"], scope_id);
}

impl Embedder for StaticEmbedder {
    fn embed(&self, texts: &[String]) -> gswiki_engine::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|_| vec![1.0; self.dim]).collect())
    }

    fn model(&self) -> &str {
        self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }
}

#[test]
fn repeated_empty_results_are_recomputed_with_new_runs_and_audits() {
    // This is intentionally a standalone test binary: the injection cache and write
    // generation are process-global, so parallel unit tests can invalidate or evict entries.
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = KnowledgeId::new();
    CanonicalEngine::new(&mut store)
        .publish(
            id.clone(),
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some("用户偏好 输出规范：结论先行。".into()),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("inject-cache-test", "publish fixture", id.as_str()),
        )
        .unwrap();
    let request = InjectRequest {
        session_id: None,
        prompt: "用户偏好 输出规范".into(),
        max_chars: None,
        memory_limit: None,
        due_limit: None,
        allowlist: Some(vec![]),
        exclude: None,
        memory_scope: None,
    };

    let first = inject(&mut store, request.clone()).unwrap();
    assert!(!first.should_inject);
    let counts_after_first = run_and_audit_counts(&store);
    let second = inject(&mut store, request).unwrap();
    assert!(!second.should_inject);
    assert!(second.injection.is_empty());
    assert!(second.hits.is_empty());
    assert_eq!(second.decision_id, first.decision_id);
    assert_eq!(
        run_and_audit_counts(&store),
        (counts_after_first.0 + 1, counts_after_first.1 + 1),
        "an outer negative-result hit must not suppress this request's run or audit"
    );
}

#[test]
fn identical_request_observes_a_due_row_becoming_due_without_sleep() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_concept(&mut store, "Live Due Boundary", "live due fixture");
    let future = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    set_legacy_review(&store, &id, &future, 1.0);
    let request = unscoped_request("Live Due Boundary");

    let before = inject(&mut store, request.clone()).unwrap();
    assert!(before
        .hits
        .iter()
        .any(|hit| hit.knowledge_id == id.as_str()));
    assert!(before.due.is_empty(), "test premise: row is not due yet");
    let counts_after_first = run_and_audit_counts(&store);
    store
        .connection()
        .execute(
            "UPDATE canonical_memory_state SET due_at=?1 WHERE knowledge_id=?2",
            rusqlite::params![chrono::Utc::now().to_rfc3339(), id.as_str()],
        )
        .unwrap();

    let after = inject(&mut store, request).unwrap();
    assert!(
        after
            .due
            .iter()
            .any(|item| item.knowledge_id == id.as_str()),
        "the next request must re-evaluate due_at instead of freezing the old outer result"
    );
    assert_eq!(after.decision_id, before.decision_id);
    assert_eq!(
        run_and_audit_counts(&store),
        (counts_after_first.0 + 1, counts_after_first.1 + 1)
    );
}

#[test]
fn identical_request_re_reads_the_ranker_environment() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let ranker = RankerEnvGuard::new("rrf");
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_concept(
        &mut store,
        "Live Ranker Token",
        "ranker environment fixture",
    );
    let request = unscoped_request("Live Ranker Token");

    let rrf = inject(&mut store, request.clone()).unwrap();
    assert!(!rrf.hits.is_empty(), "test premise: direct hit");
    let counts_after_first = run_and_audit_counts(&store);
    ranker.set("fusion");
    let fusion = inject(&mut store, request).unwrap();
    assert_ne!(
        fusion.decision_id, rrf.decision_id,
        "GSWIKI_RANKER participates in Search request identity and cannot be cached over"
    );
    assert_eq!(
        run_and_audit_counts(&store),
        (counts_after_first.0 + 1, counts_after_first.1 + 1)
    );
}

#[test]
fn identical_request_re_reads_memory_kind_decoration() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_concept(&mut store, "Live Kind Token", "memory kind fixture");
    let request = unscoped_request("Live Kind Token");
    let before = inject(&mut store, request.clone()).unwrap();
    assert!(!before.hits.is_empty(), "test premise: direct hit");
    assert_eq!(before.hits[0].memory_kind, None);
    let counts_after_first = run_and_audit_counts(&store);
    memory_kind::ensure_table(&store).unwrap();
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_kind(
                knowledge_id,memory_kind,source_kind,session_id,occurred_at,confidence
             ) VALUES (?1,'procedural','gotcha',NULL,'2026-01-01T00:00:00Z',1.0)",
            [id.as_str()],
        )
        .unwrap();

    let after = inject(&mut store, request).unwrap();
    assert_eq!(after.decision_id, before.decision_id);
    assert_eq!(
        after.hits[0].memory_kind.as_deref(),
        Some("procedural"),
        "memory kind decoration is request-time behavior, not a reusable outer result"
    );
    assert_eq!(
        run_and_audit_counts(&store),
        (counts_after_first.0 + 1, counts_after_first.1 + 1)
    );
}

#[test]
fn chain_hits_reapply_allowlist_exclude_and_budget() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let first = publish_concept(&mut store, "Live Filter Alpha", "first filter fixture");
    let second = publish_concept(&mut store, "Live Filter Beta", "second filter fixture");
    let mut base = unscoped_request("Live Filter");
    base.memory_limit = Some(5);
    base.max_chars = Some(2_000);

    let full = inject(&mut store, base.clone()).unwrap();
    assert_eq!(full.hits.len(), 2, "test premise: both direct hits");
    let counts_after_first = run_and_audit_counts(&store);
    let mut allowed = base.clone();
    allowed.allowlist = Some(vec![second.as_str().to_owned()]);
    let allowed = inject(&mut store, allowed).unwrap();
    assert_eq!(allowed.hits.len(), 1);
    assert_eq!(allowed.hits[0].knowledge_id, second.as_str());

    let mut excluded = base.clone();
    excluded.exclude = Some(vec![second.as_str().to_owned()]);
    let excluded = inject(&mut store, excluded).unwrap();
    assert_eq!(excluded.hits.len(), 1);
    assert_eq!(excluded.hits[0].knowledge_id, first.as_str());

    let mut budgeted = base;
    budgeted.max_chars = Some(1);
    let budgeted = inject(&mut store, budgeted).unwrap();
    assert!(!budgeted.should_inject);
    assert!(budgeted.injection.is_empty());
    assert!(budgeted.rendered_ids.is_empty());
    for outcome in [&allowed, &excluded, &budgeted] {
        assert_eq!(
            outcome.decision_id, full.decision_id,
            "Search chain must hit"
        );
    }
    assert_eq!(
        run_and_audit_counts(&store),
        (counts_after_first.0 + 3, counts_after_first.1 + 3)
    );
}

#[test]
fn audit_failure_retry_never_returns_an_unbacked_cached_decision() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_concept(&mut store, "Audit Retry Token", "audit retry fixture");
    let request = unscoped_request("Audit Retry Token");
    let counts_before = run_and_audit_counts(&store);
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_inject_audit BEFORE INSERT ON audit_operations
             BEGIN SELECT RAISE(ABORT,'forced inject audit failure'); END;",
        )
        .unwrap();

    let error = inject(&mut store, request.clone()).unwrap_err();
    assert!(error.to_string().contains("forced inject audit failure"));
    assert_eq!(run_and_audit_counts(&store), counts_before);
    assert_eq!(
        count_decisions(&store),
        0,
        "the failed audit transaction must roll back its decision"
    );
    store
        .connection()
        .execute_batch("DROP TRIGGER fail_inject_audit;")
        .unwrap();

    let retried = inject(&mut store, request).unwrap();
    let decision_id = retried.decision_id.as_ref().unwrap();
    let backing: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_recall_decision WHERE decision_id=?1",
            [decision_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        backing, 1,
        "a retry must execute and persist instead of returning the failed attempt's outer cache"
    );
    assert_eq!(
        run_and_audit_counts(&store),
        (counts_before.0 + 1, counts_before.1 + 1)
    );
}

#[test]
fn a_negative_cache_entry_does_not_hide_another_embedders_direct_hit() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = KnowledgeId::new();
    CanonicalEngine::new(&mut store)
        .publish(
            id.clone(),
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some(
                    "语义缓存目标是一段足够长的正文，用于向量召回并且不包含查询词。".into(),
                ),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("embedder-cache-test", "publish fixture", id.as_str()),
        )
        .unwrap();
    let embedder_a = StaticEmbedder {
        model: "model-a",
        dim: 2,
    };
    let embedder_b = StaticEmbedder {
        model: "model-b",
        dim: 2,
    };
    VectorIndex::new(&store).refresh_with(&embedder_b).unwrap();
    let request = InjectRequest {
        session_id: None,
        prompt: "cacheprobe".into(),
        max_chars: None,
        memory_limit: None,
        due_limit: None,
        allowlist: None,
        exclude: None,
        memory_scope: None,
    };

    let negative = inject_with_embedder(&mut store, request.clone(), Some(&embedder_a)).unwrap();
    assert!(
        !negative.should_inject,
        "model A has no usable vector index"
    );
    let positive = inject_with_embedder(&mut store, request, Some(&embedder_b)).unwrap();
    assert!(
        positive.should_inject,
        "model A's negative cache entry must not hide model B's direct vector hit"
    );
    assert!(positive
        .hits
        .iter()
        .any(|hit| hit.knowledge_id == id.as_str()));
}

#[test]
fn scoped_injection_isolates_retirement_and_never_resurrects_process_cache_entries() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut writer = Store::open(directory.path()).unwrap();
    let retired = publish_concept(
        &mut writer,
        "Scoped Inject Shared Alpha",
        "scoped injection shared fixture alpha",
    );
    let kept = publish_concept(
        &mut writer,
        "Scoped Inject Shared Beta",
        "scoped injection shared fixture beta",
    );
    let scope_a = MemoryScope::harness("inject-scope-a").unwrap();
    let scope_b = MemoryScope::harness("inject-scope-b").unwrap();
    retire_recall(&writer, &retired, &scope_a, "inject-retire-a", None).unwrap();

    let request_a = scoped_request("Scoped Inject Shared", &scope_a);
    let result_a = inject(&mut writer, request_a).unwrap();
    assert!(result_a
        .hits
        .iter()
        .any(|hit| hit.knowledge_id == kept.as_str()));
    assert!(result_a
        .hits
        .iter()
        .all(|hit| hit.knowledge_id != retired.as_str()));
    assert_search_identity(&result_a, "inject-scope-a");

    let request_b = scoped_request("Scoped Inject Shared", &scope_b);
    let before = inject(&mut writer, request_b.clone()).unwrap();
    assert!(before
        .hits
        .iter()
        .any(|hit| hit.knowledge_id == retired.as_str()));
    retire_recall(&writer, &retired, &scope_b, "inject-retire-b", None).unwrap();

    let mut reader = Store::open(directory.path()).unwrap();
    let after = inject(&mut reader, request_b).unwrap();
    assert!(
        after
            .hits
            .iter()
            .all(|hit| hit.knowledge_id != retired.as_str()),
        "a cross-connection scoped request must not revive the pre-retirement cache: {:?}",
        after.hits
    );
    assert!(after
        .hits
        .iter()
        .any(|hit| hit.knowledge_id == kept.as_str()));

    let unscoped = inject(
        &mut reader,
        InjectRequest {
            session_id: None,
            prompt: "Scoped Inject Shared".into(),
            max_chars: None,
            memory_limit: None,
            due_limit: None,
            allowlist: None,
            exclude: None,
            memory_scope: None,
        },
    )
    .unwrap();
    assert!(
        unscoped
            .hits
            .iter()
            .any(|hit| hit.knowledge_id == retired.as_str()),
        "legacy unscoped retrieval must keep its old neutral-missing-scope behavior"
    );
}

#[test]
fn scoped_empty_results_bypass_negative_cache_and_keep_search_identity() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_concept(
        &mut store,
        "Scoped Empty Cache Token",
        "direct search fixture",
    );
    let scope = MemoryScope::harness("inject-empty-cache").unwrap();
    let request = serde_json::from_value::<InjectRequest>(serde_json::json!({
        "prompt": "Scoped Empty Cache Token",
        "allowlist": [],
        "memory_scope": &scope,
    }))
    .unwrap();
    gswiki_engine::SearchService::new(&mut store)
        .rebuild_index()
        .unwrap();

    let (first, first_audit) =
        inject_compute_with_embedder(&mut store, request.clone(), None).unwrap();
    assert!(first.hits.is_empty());
    assert!(first_audit.is_some());
    assert_search_identity(&first, "inject-empty-cache");
    let first_wire = serde_json::to_value(&first).unwrap();
    assert_eq!(first_wire["rendered_ids"], serde_json::json!([]));

    let (second, second_audit) = inject_compute_with_embedder(&mut store, request, None).unwrap();
    assert!(
        second_audit.is_some(),
        "scoped empty results must execute Search again instead of reading process cache"
    );
    assert_eq!(
        serde_json::to_value(&first).unwrap()["decision_id"],
        serde_json::to_value(&second).unwrap()["decision_id"]
    );
}

#[test]
fn budget_early_exit_is_silent_but_retains_search_identity() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_concept(
        &mut store,
        "Scoped Tiny Budget Token",
        "完整正文不能只剩前缀空壳",
    );
    let scope = MemoryScope::harness("inject-tiny-budget").unwrap();
    let request = serde_json::from_value::<InjectRequest>(serde_json::json!({
        "prompt": "Scoped Tiny Budget Token",
        "max_chars": 1,
        "memory_scope": &scope,
    }))
    .unwrap();

    let result = inject(&mut store, request).unwrap();
    assert!(!result.should_inject);
    assert!(
        result.injection.is_empty(),
        "no prefix-only shell: {}",
        result.injection
    );
    assert!(serde_json::to_value(&result).unwrap()["rendered_ids"] == serde_json::json!([]));
    assert_search_identity(&result, "inject-tiny-budget");
}

#[test]
fn rendered_ids_track_only_complete_cjk_blocks_within_unicode_budget() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_scoped_assertion(&mut store, "中文预算共同检索 第一项 完整标题与完整摘要");
    publish_scoped_assertion(
        &mut store,
        "中文预算共同检索 第二项 另一段完整标题与完整摘要",
    );
    let scope = MemoryScope::harness("inject-cjk-budget").unwrap();
    let full_request = serde_json::from_value::<InjectRequest>(serde_json::json!({
        "prompt": "中文预算共同检索",
        "memory_limit": 2,
        "max_chars": 2000,
        "memory_scope": &scope,
    }))
    .unwrap();
    let full = inject(&mut store, full_request).unwrap();
    assert_eq!(
        full.hits.len(),
        2,
        "test premise: two direct hits: {:?}",
        full.hits
    );
    let second = &full.hits[1];
    let second_marker = format!("- [{}] **{}**", second.kind, second.title);
    let second_byte = full.injection.find(&second_marker).unwrap();
    let budget = full.injection[..second_byte].chars().count();
    let first_id = full.hits[0].knowledge_id.clone();
    let second_id = second.knowledge_id.clone();

    let truncated_request = serde_json::from_value::<InjectRequest>(serde_json::json!({
        "prompt": "中文预算共同检索",
        "memory_limit": 2,
        "max_chars": budget,
        "memory_scope": &scope,
    }))
    .unwrap();
    let truncated = inject(&mut store, truncated_request.clone()).unwrap();
    let wire = serde_json::to_value(&truncated).unwrap();
    assert_eq!(wire["rendered_ids"], serde_json::json!([first_id]));
    assert!(truncated.injection.contains(&first_id));
    assert!(!truncated.injection.contains(&second_id));
    assert!(truncated.injection.chars().count() <= budget);

    let repeated = inject(&mut store, truncated_request).unwrap();
    assert_eq!(
        truncated.injection.as_bytes(),
        repeated.injection.as_bytes()
    );
    assert!(!truncated.injection.contains("elapsed"));
    assert!(!truncated
        .injection
        .contains(wire["decision_id"].as_str().unwrap()));
}

#[test]
fn scoped_graph_filters_retired_targets_and_relations_before_limit_with_stable_order() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let seed = publish_concept(&mut store, "Graph Limit Scoped Seed", "direct graph seed");
    let mut neighbours: Vec<KnowledgeId> = (0..5)
        .map(|index| {
            publish_concept(
                &mut store,
                &format!("Graph Limit Neighbour {index}"),
                "graph limit neighbour",
            )
        })
        .collect();
    neighbours.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    let mut relations = Vec::new();
    for neighbour in &neighbours {
        relations.push(link_concepts(&mut store, &seed, neighbour));
    }
    let scope = MemoryScope::harness("inject-graph-limit").unwrap();
    retire_recall(&store, &neighbours[0], &scope, "graph-retired-target", None).unwrap();
    retire_recall(
        &store,
        &relations[1],
        &scope,
        "graph-retired-relation",
        None,
    )
    .unwrap();
    let request = serde_json::from_value::<InjectRequest>(serde_json::json!({
        "prompt": "Graph Limit Scoped Seed",
        "memory_limit": 4,
        "max_chars": 2000,
        "memory_scope": &scope,
    }))
    .unwrap();

    let scoped = inject(&mut store, request.clone()).unwrap();
    let expected: Vec<String> = neighbours[2..]
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    let actual: Vec<String> = scoped
        .hits
        .iter()
        .filter(|hit| hit.from_graph)
        .map(|hit| hit.knowledge_id.clone())
        .collect();
    assert_eq!(
        scoped.graph_expanded, 3,
        "retired rows must not consume LIMIT"
    );
    assert_eq!(actual, expected, "graph hits must use knowledge_id order");
    let repeated = inject(&mut store, request).unwrap();
    assert_eq!(scoped.injection.as_bytes(), repeated.injection.as_bytes());

    let unscoped = inject(
        &mut store,
        InjectRequest {
            session_id: None,
            prompt: "Graph Limit Scoped Seed".into(),
            max_chars: Some(2000),
            memory_limit: Some(4),
            due_limit: None,
            allowlist: None,
            exclude: None,
            memory_scope: None,
        },
    )
    .unwrap();
    assert_eq!(unscoped.graph_expanded, 4);
    let legacy_expected: Vec<String> = neighbours[..3]
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    let legacy_actual: Vec<String> = unscoped
        .hits
        .iter()
        .filter(|hit| hit.from_graph)
        .map(|hit| hit.knowledge_id.clone())
        .collect();
    assert_eq!(
        legacy_actual, legacy_expected,
        "unscoped graph order must also be stable"
    );
}

#[test]
fn scoped_due_filters_scheduled_hits_before_limit_and_never_falls_back_to_legacy() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let first = publish_concept(&mut store, "Scoped Due Shared First", "first direct due");
    let second = publish_concept(&mut store, "Scoped Due Shared Second", "second direct due");
    let unrelated = publish_concept(&mut store, "Unrelated Due Row", "must not consume limit");
    let scope = MemoryScope::harness("inject-scoped-due").unwrap();
    set_legacy_review(&store, &first, "2019-01-01T00:00:00Z", 1.0);
    set_scoped_review(
        &store,
        &unrelated,
        &scope,
        "2020-01-01T00:00:00Z",
        1.0,
        "scheduled",
    );
    set_scoped_review(
        &store,
        &first,
        &scope,
        "2021-01-01T00:00:00Z",
        0.9,
        "retired",
    );
    set_scoped_review(
        &store,
        &second,
        &scope,
        "2022-01-01T00:00:00Z",
        0.8,
        "scheduled",
    );
    let request = serde_json::from_value::<InjectRequest>(serde_json::json!({
        "prompt": "Scoped Due Shared",
        "memory_limit": 3,
        "due_limit": 1,
        "memory_scope": &scope,
    }))
    .unwrap();

    let scoped = inject(&mut store, request).unwrap();
    assert_eq!(scoped.due.len(), 1);
    assert_eq!(scoped.due[0].knowledge_id, second.as_str());

    let global = MemoryScope::global();
    let global_request = scoped_request("Scoped Due Shared", &global);
    let global = inject(&mut store, global_request).unwrap();
    assert!(
        global.due.is_empty(),
        "Some(global) must not borrow legacy or harness-scoped review rows"
    );

    let unscoped = inject(
        &mut store,
        InjectRequest {
            session_id: None,
            prompt: "Scoped Due Shared".into(),
            max_chars: None,
            memory_limit: Some(3),
            due_limit: Some(1),
            allowlist: None,
            exclude: None,
            memory_scope: None,
        },
    )
    .unwrap();
    assert_eq!(
        unscoped.due.len(),
        1,
        "legacy unscoped due behavior must remain"
    );
    assert_eq!(unscoped.due[0].knowledge_id, first.as_str());

    set_scoped_review(
        &store,
        &first,
        &scope,
        "2022-01-01T00:00:00Z",
        0.8,
        "scheduled",
    );
    let stable_request = serde_json::from_value::<InjectRequest>(serde_json::json!({
        "prompt": "Scoped Due Shared",
        "memory_limit": 3,
        "due_limit": 2,
        "memory_scope": &scope,
    }))
    .unwrap();
    let mut expected = vec![first.as_str().to_owned(), second.as_str().to_owned()];
    expected.sort();
    let stable = inject(&mut store, stable_request.clone()).unwrap();
    let actual: Vec<String> = stable
        .due
        .iter()
        .map(|item| item.knowledge_id.clone())
        .collect();
    assert_eq!(
        actual, expected,
        "due_at+importance ties must use knowledge_id"
    );
    let repeated = inject(&mut store, stable_request).unwrap();
    assert_eq!(stable.injection.as_bytes(), repeated.injection.as_bytes());
}

#[test]
fn cross_process_publish_invalidates_unscoped_negative_cache() {
    const CHILD: &str = "GSWIKI_INJECT_PUBLISH_CHILD";
    const ROOT: &str = "GSWIKI_INJECT_PUBLISH_ROOT";
    if std::env::var_os(CHILD).is_some() {
        let root = std::env::var_os(ROOT).unwrap();
        let mut publisher = Store::open(std::path::Path::new(&root)).unwrap();
        publish_concept(
            &mut publisher,
            "Cross Process Publish Token",
            "published by another process",
        );
        return;
    }

    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut reader = Store::open(directory.path()).unwrap();
    let request = InjectRequest {
        session_id: None,
        prompt: "Cross Process Publish Token".into(),
        max_chars: None,
        memory_limit: None,
        due_limit: None,
        allowlist: None,
        exclude: None,
        memory_scope: None,
    };
    let negative = inject(&mut reader, request.clone()).unwrap();
    assert!(!negative.should_inject);

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cross_process_publish_invalidates_unscoped_negative_cache",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env(ROOT, directory.path())
        .status()
        .unwrap();
    assert!(status.success());

    let positive = inject(&mut reader, request).unwrap();
    assert!(
        positive
            .hits
            .iter()
            .any(|hit| hit.title == "Cross Process Publish Token"),
        "another process's publish must invalidate the negative cache: {:?}",
        positive.hits
    );
}

#[test]
fn cross_process_vector_refresh_invalidates_same_embedder_negative_cache() {
    const CHILD: &str = "GSWIKI_INJECT_VECTOR_CHILD";
    const ROOT: &str = "GSWIKI_INJECT_VECTOR_ROOT";
    if std::env::var_os(CHILD).is_some() {
        let root = std::env::var_os(ROOT).unwrap();
        let publisher = Store::open(std::path::Path::new(&root)).unwrap();
        let embedder = StaticEmbedder {
            model: "shared-cross-process-model",
            dim: 2,
        };
        let inserted = VectorIndex::new(&publisher)
            .refresh_with(&embedder)
            .unwrap();
        assert_eq!(inserted, 1);
        return;
    }

    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut reader = Store::open(directory.path()).unwrap();
    let id = publish_scoped_assertion(
        &mut reader,
        "这是一段用于跨进程向量索引刷新验证的完整中文正文，不包含任何查询标识。",
    );
    let embedder = StaticEmbedder {
        model: "shared-cross-process-model",
        dim: 2,
    };
    let request = InjectRequest {
        session_id: None,
        prompt: "VectorRefreshUniqueToken".into(),
        max_chars: None,
        memory_limit: None,
        due_limit: None,
        allowlist: None,
        exclude: None,
        memory_scope: None,
    };
    let negative = inject_with_embedder(&mut reader, request.clone(), Some(&embedder)).unwrap();
    assert!(
        !negative.should_inject,
        "test premise: no persistent vectors exist yet: {:?}",
        negative.hits
    );

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cross_process_vector_refresh_invalidates_same_embedder_negative_cache",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env(ROOT, directory.path())
        .status()
        .unwrap();
    assert!(status.success());

    let positive = inject_with_embedder(&mut reader, request, Some(&embedder)).unwrap();
    assert!(
        positive.hits.iter().any(|hit| {
            hit.knowledge_id == id.as_str()
                && hit.match_routes.iter().any(|route| route == "vector")
        }),
        "the same embedder must see vectors refreshed by another process: {:?}",
        positive.hits
    );
}

#[test]
fn graph_requires_active_relation_head_before_scoped_retirement_filter() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let seed = publish_concept(&mut store, "Relation Head Scoped Seed", "direct seed");
    let stale = publish_concept(&mut store, "Relation Head Stale Target", "old revision");
    let retired_target = publish_concept(&mut store, "Relation Head Retired Target", "new head");
    let fallback_a = publish_concept(&mut store, "Relation Head Fallback A", "active a");
    let fallback_b = publish_concept(&mut store, "Relation Head Fallback B", "active b");
    let revised = link_concepts(&mut store, &seed, &stale);
    revise_relation(&mut store, &revised, &seed, &retired_target);
    link_concepts(&mut store, &seed, &fallback_a);
    link_concepts(&mut store, &seed, &fallback_b);
    let scope = MemoryScope::harness("inject-relation-head").unwrap();
    retire_recall(
        &store,
        &revised,
        &scope,
        "retire-current-relation-head",
        None,
    )
    .unwrap();
    let request = serde_json::from_value::<InjectRequest>(serde_json::json!({
        "prompt": "Relation Head Scoped Seed",
        "memory_limit": 3,
        "max_chars": 2000,
        "memory_scope": &scope,
    }))
    .unwrap();

    let scoped = inject(&mut store, request).unwrap();
    let scoped_ids: Vec<String> = scoped
        .hits
        .iter()
        .filter(|hit| hit.from_graph)
        .map(|hit| hit.knowledge_id.clone())
        .collect();
    let mut expected = vec![
        fallback_a.as_str().to_owned(),
        fallback_b.as_str().to_owned(),
    ];
    expected.sort();
    assert_eq!(
        scoped.graph_expanded, 2,
        "old and retired relations cannot consume LIMIT"
    );
    assert_eq!(scoped_ids, expected);
    assert!(!scoped_ids.contains(&stale.as_str().to_owned()));

    let unscoped = inject(
        &mut store,
        InjectRequest {
            session_id: None,
            prompt: "Relation Head Scoped Seed".into(),
            max_chars: Some(2000),
            // The direct seed plus all three valid neighbours must fit. With three slots,
            // random knowledge ids select only two neighbours and make this test flaky.
            memory_limit: Some(4),
            due_limit: None,
            allowlist: None,
            exclude: None,
            memory_scope: None,
        },
    )
    .unwrap();
    let unscoped_ids: Vec<String> = unscoped
        .hits
        .iter()
        .filter(|hit| hit.from_graph)
        .map(|hit| hit.knowledge_id.clone())
        .collect();
    assert!(
        !unscoped_ids.contains(&stale.as_str().to_owned()),
        "unscoped graph must also exclude stale relation revisions: {unscoped_ids:?}"
    );
    let mut expected_unscoped = vec![
        retired_target.as_str().to_owned(),
        fallback_a.as_str().to_owned(),
        fallback_b.as_str().to_owned(),
    ];
    expected_unscoped.sort();
    assert_eq!(unscoped_ids, expected_unscoped);
}
