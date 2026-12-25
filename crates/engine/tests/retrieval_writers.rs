//! [修改内容→影响范围→验证方式]
//! C0 缓存一致性：行为预检与持久 G 分离；正写 G 由真实子进程 writer 验证。
//! 每个用例创建并销毁临时库与连接；Activation 环境变量由 guard 恢复，子进程随调用退出。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ObjectLifecycle,
    ParticipantTarget, QuerySpec, RelationPayload, RevisionId, RoleParticipant, ValidInterval,
};
use gswiki_engine::memory_inject::{inject, InjectRequest};
use gswiki_engine::memory_kind::{self, MemoryKind};
use gswiki_engine::usage::{record_retrieval, usage_for};
use gswiki_engine::{
    capture, consolidate, domain, import_legacy, integrity, list_captures, list_documents,
    load_document, load_object_view, load_signal, memory_kind::get_kind, rebuild_dimensions,
    rebuild_document_projection, rebuild_domains, rebuild_signals, record_access, record_applied,
    record_exposed, record_opened, resolve_identity, restore_recall, restore_review, retire_recall,
    retire_review, review_memory_with_meta_outcome, CanonicalEngine, CommandControl,
    CommandReceipt, MemoryAccessEvent, MemoryEventWrite, MemoryScope, MemoryService, OutboxWorker,
    PruneMode, ReviewMemoryMeta, ReviewProjectionStatus, ReviewStatus, SearchOutcome,
    SearchService, Store, MAX_ATTEMPTS,
};
use rusqlite::{params, Connection};

const T1: &str = "2026-01-01T00:00:00Z";
const T2: &str = "2026-01-02T00:00:00Z";
const T3: &str = "2026-01-03T00:00:00Z";
const CHILD_ROOT: &str = "C0_RETRIEVAL_WRITER_ROOT";
const CHILD_CASE: &str = "C0_RETRIEVAL_WRITER_CASE";
const CHILD_TEST: &str = "retrieval_writer_child_process";

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn test_lock() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

struct RankerEnvGuard {
    previous: Option<OsString>,
}

impl RankerEnvGuard {
    fn activation() -> Self {
        let previous = std::env::var_os("GSWIKI_RANKER");
        std::env::set_var("GSWIKI_RANKER", "activation");
        Self { previous }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterCase {
    Publish,
    Revise,
    CanonicalMerge,
    ConsolidateMerge,
    Prune,
    SplitPrepare,
    SplitFinalize,
    OutboxReplay,
    SearchRebuild,
    DocumentRebuild,
    LegacyAccess,
    AccessStat,
    Opened,
    Applied,
    Review,
    RetireReview,
    RestoreReview,
    RetireRecall,
    RestoreRecall,
    MemoryKind,
    Integrity,
    Signal,
    Domain,
    RelationDimension,
}

impl WriterCase {
    fn slug(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Revise => "revise",
            Self::CanonicalMerge => "canonical_merge",
            Self::ConsolidateMerge => "consolidate_merge",
            Self::Prune => "prune",
            Self::SplitPrepare => "split_prepare",
            Self::SplitFinalize => "split_finalize",
            Self::OutboxReplay => "outbox_replay",
            Self::SearchRebuild => "search_rebuild",
            Self::DocumentRebuild => "document_rebuild",
            Self::LegacyAccess => "legacy_access",
            Self::AccessStat => "access_stat",
            Self::Opened => "opened",
            Self::Applied => "applied",
            Self::Review => "review",
            Self::RetireReview => "retire_review",
            Self::RestoreReview => "restore_review",
            Self::RetireRecall => "retire_recall",
            Self::RestoreRecall => "restore_recall",
            Self::MemoryKind => "memory_kind",
            Self::Integrity => "integrity",
            Self::Signal => "signal",
            Self::Domain => "domain",
            Self::RelationDimension => "relation_dimension",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "publish" => Self::Publish,
            "revise" => Self::Revise,
            "canonical_merge" => Self::CanonicalMerge,
            "consolidate_merge" => Self::ConsolidateMerge,
            "prune" => Self::Prune,
            "split_prepare" => Self::SplitPrepare,
            "split_finalize" => Self::SplitFinalize,
            "outbox_replay" => Self::OutboxReplay,
            "search_rebuild" => Self::SearchRebuild,
            "document_rebuild" => Self::DocumentRebuild,
            "legacy_access" => Self::LegacyAccess,
            "access_stat" => Self::AccessStat,
            "opened" => Self::Opened,
            "applied" => Self::Applied,
            "review" => Self::Review,
            "retire_review" => Self::RetireReview,
            "restore_review" => Self::RestoreReview,
            "retire_recall" => Self::RetireRecall,
            "restore_recall" => Self::RestoreRecall,
            "memory_kind" => Self::MemoryKind,
            "integrity" => Self::Integrity,
            "signal" => Self::Signal,
            "domain" => Self::Domain,
            "relation_dimension" => Self::RelationDimension,
            other => panic!("unknown child writer case {other}"),
        }
    }
}

fn object_id(case: WriterCase, suffix: &str) -> KnowledgeId {
    KnowledgeId::from_value(format!("kno_c0_{}_{suffix}", case.slug()))
        .expect("synthetic knowledge id")
}

struct DualStore {
    directory: tempfile::TempDir,
    writer: Store,
    reader: Store,
}

fn dual_store() -> DualStore {
    let directory = tempfile::tempdir().expect("temporary store");
    let writer = Store::open(directory.path()).expect("writer connection");
    // Explicit schema fixture: G exists and starts at zero. No COALESCE or missing-row
    // fallback is allowed to masquerade as a committed generation.
    let transaction = writer
        .connection()
        .unchecked_transaction()
        .expect("G transaction");
    transaction
        .execute(
            "INSERT INTO canonical_search_meta(key,value) VALUES('retrieval_generation','0')
             ON CONFLICT(key) DO NOTHING",
            [],
        )
        .expect("ensure explicit G=0 row");
    transaction.commit().expect("commit explicit G=0 row");
    let reader = Store::open(directory.path()).expect("independent reader connection");
    assert_eq!(
        generation(&reader),
        0,
        "G=0 must persist across connections"
    );
    DualStore {
        directory,
        writer,
        reader,
    }
}

fn generation(store: &Store) -> u64 {
    let value: String = store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key='retrieval_generation'",
            [],
            |row| row.get(0),
        )
        .expect("explicit retrieval_generation row must exist");
    value.parse().expect("numeric retrieval_generation")
}

fn assert_generation_increment(reader: &Store, before: u64, writer: &str) {
    let after = generation(reader);
    assert_eq!(
        after,
        before + 1,
        "{writer} child must commit retrieval_generation with its result projection"
    );
}

fn assert_generation_unchanged(reader: &Store, before: u64, writer: &str) {
    let after = generation(reader);
    assert_eq!(
        after, before,
        "{writer} must not advance retrieval_generation"
    );
}

fn control(key: &str) -> CommandControl {
    CommandControl::new("c0-writer-tests", "synthetic retrieval change", key)
}

fn concept(name: &str, summary: &str) -> CanonicalPayload {
    CanonicalPayload::Concept {
        name: name.into(),
        aliases: vec![],
        summary: summary.into(),
    }
}

fn publish_concept_at(
    store: &mut Store,
    id: &KnowledgeId,
    name: &str,
    summary: &str,
    key: &str,
) -> CommandReceipt {
    CanonicalEngine::new(store)
        .publish(id.clone(), concept(name, summary), None, control(key))
        .expect("publish concept")
}

fn publish_concept(store: &mut Store, name: &str, summary: &str, key: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    publish_concept_at(store, &id, name, summary, key);
    id
}

fn fixture_concept(
    store: &mut Store,
    case: WriterCase,
    suffix: &str,
    name: &str,
    summary: &str,
) -> KnowledgeId {
    let id = object_id(case, suffix);
    publish_concept_at(
        store,
        &id,
        name,
        summary,
        &format!("{}-{suffix}-fixture", case.slug()),
    );
    id
}

fn publish_claim_at(store: &mut Store, id: &KnowledgeId, text: &str, key: &str) {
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
            control(key),
        )
        .expect("publish claim");
}

fn publish_relation_at(
    store: &mut Store,
    id: &KnowledgeId,
    subject: &KnowledgeId,
    object: &KnowledgeId,
    key: &str,
) {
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
                            role_id: "subject".into(),
                            ordinal: 0,
                            target: ParticipantTarget::Knowledge {
                                id: subject.clone(),
                                basis_revision: None,
                            },
                        },
                        RoleParticipant {
                            role_id: "object".into(),
                            ordinal: 1,
                            target: ParticipantTarget::Knowledge {
                                id: object.clone(),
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
            control(key),
        )
        .expect("publish relation");
}

fn head(store: &Store, id: &KnowledgeId) -> RevisionId {
    load_object_view(store, id)
        .expect("load object")
        .head_revision
        .expect("active head revision")
}

fn search(store: &mut Store, text: &str) -> SearchOutcome {
    SearchService::new(store)
        .search(QuerySpec::for_text(text, 10))
        .expect("search")
}

fn scoped_search(store: &mut Store, text: &str, scope: &MemoryScope) -> SearchOutcome {
    SearchService::new(store)
        .with_memory_scope(scope.clone())
        .expect("scope")
        .search(QuerySpec::for_text(text, 10))
        .expect("scoped search")
}

fn result_ids(outcome: &SearchOutcome) -> Vec<String> {
    outcome
        .slice
        .items
        .iter()
        .map(|item| item.knowledge_id.as_str().to_owned())
        .collect()
}

fn review_meta(event_id: &str, occurred_at: &str) -> ReviewMemoryMeta {
    ReviewMemoryMeta {
        event_id: Some(event_id.into()),
        occurred_at: Some(occurred_at.into()),
        scope: None,
        decision_id: None,
    }
}

fn access_event(
    event_id: &str,
    outcome: &SearchOutcome,
    scope: &MemoryScope,
    with_decision: bool,
) -> MemoryAccessEvent {
    let item = outcome.slice.items.first().expect("search item");
    MemoryAccessEvent {
        event_id: event_id.into(),
        knowledge_id: item.knowledge_id.clone(),
        revision_id: item.revision_id.clone(),
        occurred_at: Some(T1.into()),
        scope: scope.clone(),
        decision_id: with_decision.then(|| outcome.decision_id.clone().expect("decision id")),
    }
}

fn inject_request(prompt: &str) -> InjectRequest {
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

fn import_chunk(store: &mut Store, id: &str, file: &str, content: &str) {
    let source_directory = tempfile::tempdir().expect("legacy source directory");
    let source_path = source_directory.path().join("legacy-input.db");
    let source = Connection::open(&source_path).expect("legacy source");
    source
        .execute_batch(
            "CREATE TABLE knodes(
                id TEXT,node_type TEXT,name TEXT,content TEXT,hall TEXT,tags TEXT,
                is_a TEXT,part_of TEXT,instance_of TEXT,complexity_tier TEXT,
                skill_required TEXT,authority TEXT,confidence REAL,source_file TEXT,
                provenance TEXT,created_at TEXT,last_validated TEXT,version INTEGER,
                deleted_at TEXT
             );
             CREATE TABLE chunks(
                id TEXT,file TEXT,chunk_idx INTEGER,content TEXT,tags TEXT,
                updated_at TEXT,materiality TEXT,stability REAL,access_count INTEGER
             );",
        )
        .expect("legacy schema");
    source
        .execute(
            "INSERT INTO chunks(
                id,file,chunk_idx,content,tags,updated_at,materiality,stability,access_count
             ) VALUES (?1,?2,0,?3,'c0',?4,'synthetic',0.5,0)",
            params![id, file, content, T1],
        )
        .expect("legacy chunk");
    drop(source);
    import_legacy(store, &source_path).expect("public legacy import");
}

fn row_count(store: &Store, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    store
        .connection()
        .query_row(&sql, [], |row| row.get(0))
        .expect("row count")
}

fn setup_domain_fixture(store: &mut Store) {
    let id = fixture_concept(
        store,
        WriterCase::Domain,
        "main",
        "C0 Domain",
        "domain body",
    );
    import_chunk(
        store,
        "c0-domain-chunk",
        "risk-control/c0-domain.md",
        "# C0 Domain\n\nRisk domain body.",
    );
    // Only the unavailable single-chunk link is SQL fixture data. Public rebuilds
    // remain the writers under both behavior and generation tests.
    store
        .connection()
        .execute(
            "INSERT INTO canonical_legacy_link(
                importer,external_id,link_kind,knowledge_id,revision_id,
                source_content_hash,evidence_id,promoted_at
             ) VALUES ('memory_db_v1','chunks:c0-domain-chunk','node',?1,?2,?3,?4,?5)",
            params![
                id.as_str(),
                head(store, &id).as_str(),
                "c0-source-hash",
                "c0-domain-evidence",
                T1
            ],
        )
        .expect("legacy link fixture");
    rebuild_document_projection(store).expect("document fixture");
}

fn setup_writer_case(case: WriterCase, store: &mut Store) {
    let scope = MemoryScope::harness("c0-harness").unwrap();
    match case {
        WriterCase::Publish => {
            search(store, "C0 Publish Unique Recall");
        }
        WriterCase::Revise => {
            fixture_concept(
                store,
                case,
                "main",
                "C0 Revise Unique Body",
                "before revision body",
            );
            search(store, "C0 Revise Unique Body");
        }
        WriterCase::CanonicalMerge => {
            fixture_concept(store, case, "survivor", "C0 Merge Survivor", "survivor");
            fixture_concept(store, case, "merged", "C0 Merge Duplicate", "duplicate");
            search(store, "C0 Merge Duplicate");
        }
        WriterCase::ConsolidateMerge => {
            fixture_concept(
                store,
                case,
                "survivor",
                "C0 Consolidate Survivor",
                "survivor",
            );
            fixture_concept(
                store,
                case,
                "merged",
                "C0 Consolidate Duplicate",
                "duplicate",
            );
        }
        WriterCase::Prune => {
            fixture_concept(store, case, "main", "C0 Prune Unique Recall", "prunable");
            search(store, "C0 Prune Unique Recall");
        }
        WriterCase::SplitPrepare => {
            fixture_concept(store, case, "original", "C0 Split Original", "original");
        }
        WriterCase::SplitFinalize => {
            let original = fixture_concept(
                store,
                case,
                "original",
                "C0 Split Final Original",
                "original",
            );
            let expected = head(store, &original);
            CanonicalEngine::new(store)
                .split_prepare(
                    original,
                    vec![
                        concept("C0 Split Final A", "a"),
                        concept("C0 Split Final B", "b"),
                    ],
                    expected,
                    control("split-final-prepare-fixture"),
                )
                .expect("split prepare fixture");
        }
        WriterCase::OutboxReplay => {
            fixture_concept(
                store,
                case,
                "main",
                "C0 Outbox Unique Recall",
                "outbox body",
            );
        }
        WriterCase::SearchRebuild => {
            fixture_concept(
                store,
                case,
                "main",
                "C0 Rebuild Unique Recall",
                "rebuilt body",
            );
        }
        WriterCase::DocumentRebuild => import_chunk(
            store,
            "c0-document-chunk",
            "risk-control/c0-document.md",
            "# C0 Document\n\nCross connection document body.",
        ),
        WriterCase::LegacyAccess => {
            fixture_concept(store, case, "main", "C0 Legacy Access Due", "due body");
        }
        WriterCase::AccessStat => {
            fixture_concept(
                store,
                case,
                "a",
                "C0ACTIVATION shared",
                "identical activation body",
            );
            fixture_concept(
                store,
                case,
                "b",
                "C0ACTIVATION shared",
                "identical activation body",
            );
            search(store, "C0ACTIVATION");
        }
        WriterCase::Opened => {
            fixture_concept(store, case, "main", "C0 Opened", "opened body");
        }
        WriterCase::Applied => {
            fixture_concept(store, case, "main", "C0 Applied Unique", "applied body");
            let outcome = search(store, "C0 Applied Unique");
            record_exposed(store, &outcome, &scope, Some(T1)).expect("exposure fixture");
        }
        WriterCase::Review => {
            fixture_concept(store, case, "main", "C0 Review Effective", "review body");
        }
        WriterCase::RetireReview => {
            let id = fixture_concept(store, case, "main", "C0 Retire Review", "retire review");
            review_memory_with_meta_outcome(
                store,
                &id,
                5,
                "c0-harness",
                None,
                &review_meta("c0-retire-review-base", T1),
            )
            .expect("review fixture");
        }
        WriterCase::RestoreReview => {
            let id = fixture_concept(store, case, "main", "C0 Restore Review", "restore review");
            review_memory_with_meta_outcome(
                store,
                &id,
                5,
                "c0-harness",
                None,
                &review_meta("c0-restore-review-base", T1),
            )
            .expect("review fixture");
            retire_review(store, &id, &scope, "c0-restore-review-retire", Some(T2))
                .expect("retired fixture");
        }
        WriterCase::RetireRecall => {
            fixture_concept(
                store,
                case,
                "main",
                "C0 Recall Retire Unique",
                "recall body",
            );
            scoped_search(store, "C0 Recall Retire Unique", &scope);
        }
        WriterCase::RestoreRecall => {
            let id = fixture_concept(
                store,
                case,
                "main",
                "C0 Recall Restore Unique",
                "recall body",
            );
            retire_recall(store, &id, &scope, "c0-recall-restore-retire", Some(T1))
                .expect("retired fixture");
            scoped_search(store, "C0 Recall Restore Unique", &scope);
        }
        WriterCase::MemoryKind => {
            let id = fixture_concept(
                store,
                case,
                "main",
                "C0 Memory Kind Unique",
                "memory kind body visible across connections",
            );
            memory_kind::mark_kind(
                store,
                id.as_str(),
                MemoryKind::Semantic,
                Some("fact"),
                None,
                0.8,
            )
            .expect("semantic fixture");
            inject(store, inject_request("C0 Memory Kind Unique"))
                .expect("semantic inject fixture");
        }
        WriterCase::Integrity => {
            publish_claim_at(
                store,
                &object_id(case, "main"),
                "C0 integrity unique claim body",
                "integrity-fixture",
            );
        }
        WriterCase::Signal => {
            fixture_concept(store, case, "main", "C0 Signal Unique", "signal body");
        }
        WriterCase::Domain => setup_domain_fixture(store),
        WriterCase::RelationDimension => {
            let subject = fixture_concept(store, case, "subject", "C0 Relation Subject", "subject");
            let object = fixture_concept(store, case, "object", "C0 Relation Object", "object");
            publish_relation_at(
                store,
                &object_id(case, "relation"),
                &subject,
                &object,
                "relation-fixture",
            );
        }
    }
}

fn run_writer(case: WriterCase, store: &mut Store) {
    let scope = MemoryScope::harness("c0-harness").unwrap();
    match case {
        WriterCase::Publish => {
            publish_concept_at(
                store,
                &object_id(case, "main"),
                "C0 Publish Unique Recall",
                "newly published body visible through the other connection",
                "target-publish",
            );
        }
        WriterCase::Revise => {
            let id = object_id(case, "main");
            let expected = head(store, &id);
            CanonicalEngine::new(store)
                .publish(
                    id,
                    concept("C0 Revise Unique Body", "after revision body"),
                    Some(expected),
                    control("target-revise"),
                )
                .expect("revise");
        }
        WriterCase::CanonicalMerge => {
            let survivor = object_id(case, "survivor");
            let merged = object_id(case, "merged");
            let expected = head(store, &merged);
            let mut merge_control = control("target-canonical-merge");
            merge_control.confirmed_same_meaning = true;
            CanonicalEngine::new(store)
                .merge(survivor, merged, expected, merge_control)
                .expect("canonical merge");
        }
        WriterCase::ConsolidateMerge => {
            consolidate::merge_objects(
                store,
                &object_id(case, "survivor"),
                &object_id(case, "merged"),
                "synthetic duplicate",
            )
            .expect("consolidate merge");
        }
        WriterCase::Prune => {
            let id = object_id(case, "main");
            let expected = head(store, &id);
            CanonicalEngine::new(store)
                .prune(id, expected, PruneMode::Retracted, control("target-prune"))
                .expect("prune");
        }
        WriterCase::SplitPrepare => {
            let original = object_id(case, "original");
            let expected = head(store, &original);
            CanonicalEngine::new(store)
                .split_prepare(
                    original,
                    vec![
                        concept("C0 Split Child A", "child a"),
                        concept("C0 Split Child B", "child b"),
                    ],
                    expected,
                    control("target-split-prepare"),
                )
                .expect("split prepare");
        }
        WriterCase::SplitFinalize => {
            let original = object_id(case, "original");
            let expected = head(store, &original);
            CanonicalEngine::new(store)
                .split_finalize(original, expected, control("target-split-finalize"))
                .expect("split finalize");
        }
        WriterCase::OutboxReplay => {
            let stats = OutboxWorker::new(store)
                .process_pending()
                .expect("outbox replay");
            assert_eq!(stats.processed, 1);
        }
        WriterCase::SearchRebuild => {
            SearchService::new(store)
                .rebuild_index()
                .expect("search rebuild");
        }
        WriterCase::DocumentRebuild => {
            assert_eq!(
                rebuild_document_projection(store)
                    .expect("document rebuild")
                    .documents,
                1
            );
        }
        WriterCase::LegacyAccess => {
            assert_eq!(
                record_access(store, &[object_id(case, "main")], "c0-harness")
                    .expect("record access"),
                1
            );
        }
        WriterCase::AccessStat => {
            assert_eq!(
                record_retrieval(store, &[object_id(case, "b").as_str().to_owned()])
                    .expect("usage write"),
                1
            );
        }
        WriterCase::Opened => {
            let id = object_id(case, "main");
            let event = MemoryAccessEvent {
                event_id: "c0-opened-effective".into(),
                revision_id: head(store, &id),
                knowledge_id: id,
                occurred_at: Some(T1.into()),
                scope,
                decision_id: None,
            };
            assert_eq!(
                record_opened(store, &event).expect("opened"),
                MemoryEventWrite::Inserted
            );
        }
        WriterCase::Applied => {
            let outcome = search(store, "C0 Applied Unique");
            let event = access_event("c0-applied-effective", &outcome, &scope, true);
            assert_eq!(
                record_applied(store, &event).expect("applied"),
                MemoryEventWrite::Inserted
            );
        }
        WriterCase::Review => {
            let outcome = review_memory_with_meta_outcome(
                store,
                &object_id(case, "main"),
                5,
                "c0-harness",
                Some(0.9),
                &review_meta("c0-review-effective", T1),
            )
            .expect("review");
            assert_eq!(outcome.legacy_outcome, ReviewProjectionStatus::Applied);
            assert_eq!(outcome.scoped_outcome, ReviewProjectionStatus::Applied);
        }
        WriterCase::RetireReview => {
            retire_review(
                store,
                &object_id(case, "main"),
                &scope,
                "c0-retire-review-effective",
                Some(T2),
            )
            .expect("retire review");
        }
        WriterCase::RestoreReview => {
            restore_review(
                store,
                &object_id(case, "main"),
                &scope,
                "c0-restore-review-effective",
                Some(T3),
            )
            .expect("restore review");
        }
        WriterCase::RetireRecall => {
            retire_recall(
                store,
                &object_id(case, "main"),
                &scope,
                "c0-recall-retire-effective",
                Some(T1),
            )
            .expect("retire recall");
        }
        WriterCase::RestoreRecall => {
            restore_recall(
                store,
                &object_id(case, "main"),
                &scope,
                "c0-recall-restore-effective",
                Some(T2),
            )
            .expect("restore recall");
        }
        WriterCase::MemoryKind => {
            memory_kind::mark_kind(
                store,
                object_id(case, "main").as_str(),
                MemoryKind::Episodic,
                Some("decision"),
                Some("c0-session"),
                0.9,
            )
            .expect("episodic write");
        }
        WriterCase::Integrity => {
            assert_eq!(
                integrity::rebuild(store).expect("integrity rebuild").claims,
                1
            );
        }
        WriterCase::Signal => {
            assert_eq!(rebuild_signals(store).expect("signal rebuild").signals, 1);
        }
        WriterCase::Domain => {
            assert_eq!(rebuild_domains(store).expect("domain rebuild").assigned, 1);
        }
        WriterCase::RelationDimension => {
            assert_eq!(rebuild_dimensions(store).expect("relation rebuild"), 1);
        }
    }
}

fn assert_behavior_before(case: WriterCase, store: &mut Store) {
    let scope = MemoryScope::harness("c0-harness").unwrap();
    match case {
        WriterCase::Publish => assert!(search(store, "C0 Publish Unique Recall")
            .slice
            .items
            .is_empty()),
        WriterCase::Revise => {
            assert_eq!(
                search(store, "C0 Revise Unique Body").slice.items[0].summary,
                "before revision body"
            );
        }
        WriterCase::Prune => {
            assert!(result_ids(&search(store, "C0 Prune Unique Recall"))
                .contains(&object_id(case, "main").as_str().to_owned()));
        }
        WriterCase::LegacyAccess => {
            assert!(!MemoryService::new(store)
                .due(50)
                .expect("initial due")
                .iter()
                .any(|item| item.knowledge_id == object_id(case, "main")));
        }
        WriterCase::AccessStat => {
            let initial = search(store, "C0ACTIVATION");
            assert_eq!(result_ids(&initial)[0], object_id(case, "a").as_str());
        }
        WriterCase::RetireRecall => {
            assert!(
                result_ids(&scoped_search(store, "C0 Recall Retire Unique", &scope))
                    .contains(&object_id(case, "main").as_str().to_owned())
            );
        }
        WriterCase::RestoreRecall => {
            assert!(
                !result_ids(&scoped_search(store, "C0 Recall Restore Unique", &scope))
                    .contains(&object_id(case, "main").as_str().to_owned())
            );
        }
        WriterCase::MemoryKind => {
            let initial =
                inject(store, inject_request("C0 Memory Kind Unique")).expect("initial inject");
            assert_eq!(
                initial
                    .hits
                    .iter()
                    .find(|hit| hit.knowledge_id == object_id(case, "main").as_str())
                    .expect("semantic hit")
                    .memory_kind
                    .as_deref(),
                Some("semantic")
            );
        }
        _ => {}
    }
}

fn assert_behavior_after(case: WriterCase, store: &mut Store) {
    let scope = MemoryScope::harness("c0-harness").unwrap();
    let main = object_id(case, "main");
    match case {
        WriterCase::Publish => {
            let outcome = search(store, "C0 Publish Unique Recall");
            assert!(result_ids(&outcome).contains(&main.as_str().to_owned()));
            assert_eq!(
                outcome.slice.items[0].summary,
                "newly published body visible through the other connection"
            );
        }
        WriterCase::Revise => {
            let outcome = search(store, "C0 Revise Unique Body");
            let item = outcome
                .slice
                .items
                .iter()
                .find(|item| item.knowledge_id == main)
                .expect("revised item");
            assert_eq!(item.summary, "after revision body");
        }
        WriterCase::CanonicalMerge => {
            let merged = object_id(case, "merged");
            assert_eq!(
                resolve_identity(store, merged.as_str()).expect("redirect"),
                (object_id(case, "survivor").as_str().to_owned(), true)
            );
            assert!(!result_ids(&search(store, "C0 Merge Duplicate"))
                .contains(&merged.as_str().to_owned()));
        }
        WriterCase::ConsolidateMerge => {
            assert_eq!(
                resolve_identity(store, object_id(case, "merged").as_str()).expect("redirect"),
                (object_id(case, "survivor").as_str().to_owned(), true)
            );
        }
        WriterCase::Prune => {
            assert_eq!(
                load_object_view(store, &main).expect("tombstone").state,
                ObjectLifecycle::Retracted
            );
            assert!(!result_ids(&search(store, "C0 Prune Unique Recall"))
                .contains(&main.as_str().to_owned()));
        }
        WriterCase::SplitPrepare => {
            let original = object_id(case, "original");
            assert_eq!(
                load_object_view(store, &original).expect("original").state,
                ObjectLifecycle::Draining
            );
            let children: Vec<String> = store
                .connection()
                .prepare("SELECT child_id FROM split_map WHERE original_id=?1 ORDER BY child_id")
                .expect("split query")
                .query_map([original.as_str()], |row| row.get(0))
                .expect("split rows")
                .collect::<std::result::Result<Vec<_>, _>>()
                .expect("split child ids");
            assert_eq!(children.len(), 2);
            for child in children {
                let child = KnowledgeId::from_value(child).unwrap();
                assert_eq!(
                    load_object_view(store, &child).expect("child").state,
                    ObjectLifecycle::Active
                );
            }
        }
        WriterCase::SplitFinalize => {
            assert_eq!(
                load_object_view(store, &object_id(case, "original"))
                    .expect("original")
                    .state,
                ObjectLifecycle::Split
            );
        }
        WriterCase::OutboxReplay => {
            let health = OutboxWorker::new(store).health().expect("health");
            assert_eq!(health.pending, 0);
            assert_eq!(health.watermark, health.canonical_commit);
            assert!(result_ids(&search(store, "C0 Outbox Unique Recall"))
                .contains(&main.as_str().to_owned()));
        }
        WriterCase::SearchRebuild => {
            let outcome = search(store, "C0 Rebuild Unique Recall");
            let item = outcome
                .slice
                .items
                .iter()
                .find(|item| item.knowledge_id == main)
                .expect("rebuilt item");
            assert_eq!(item.summary, "rebuilt body");
            assert_eq!(outcome.staleness.pending_events, 0);
        }
        WriterCase::DocumentRebuild => {
            let documents = list_documents(store, 10).expect("documents");
            assert_eq!(documents.len(), 1);
            let detail = load_document(store, &documents[0].document_id).expect("document detail");
            assert!(detail
                .sections
                .iter()
                .any(|section| section.content.contains("Cross connection document body.")));
        }
        WriterCase::LegacyAccess => {
            assert!(MemoryService::new(store)
                .due(50)
                .expect("due after access")
                .iter()
                .any(|item| item.knowledge_id == main));
        }
        WriterCase::AccessStat => {
            let reordered = search(store, "C0ACTIVATION");
            assert_eq!(
                result_ids(&reordered)[0],
                object_id(case, "b").as_str(),
                "fresh Activation ranking must use committed usage"
            );
        }
        WriterCase::Opened => {
            let state = MemoryService::new(store)
                .access_state(&main, &scope)
                .expect("access state")
                .expect("projected access");
            assert_eq!(state.opened_count, 1);
        }
        WriterCase::Applied => {
            let state = MemoryService::new(store)
                .access_state(&main, &scope)
                .expect("access state")
                .expect("projected access");
            assert_eq!(state.applied_count, 1);
        }
        WriterCase::Review => {
            let state = MemoryService::new(store)
                .scoped_state(&main, &scope)
                .expect("review state")
                .expect("projected review");
            assert_eq!(state.state.review_count, 1);
            assert_eq!(state.state.importance, 0.9);
        }
        WriterCase::RetireReview => {
            assert_eq!(
                MemoryService::new(store)
                    .scoped_state(&main, &scope)
                    .expect("review state")
                    .expect("projected review")
                    .review_status,
                ReviewStatus::Retired
            );
        }
        WriterCase::RestoreReview => {
            assert_eq!(
                MemoryService::new(store)
                    .scoped_state(&main, &scope)
                    .expect("review state")
                    .expect("projected review")
                    .review_status,
                ReviewStatus::Scheduled
            );
        }
        WriterCase::RetireRecall => {
            assert!(
                !result_ids(&scoped_search(store, "C0 Recall Retire Unique", &scope))
                    .contains(&main.as_str().to_owned())
            );
        }
        WriterCase::RestoreRecall => {
            assert!(
                result_ids(&scoped_search(store, "C0 Recall Restore Unique", &scope))
                    .contains(&main.as_str().to_owned())
            );
        }
        WriterCase::MemoryKind => {
            assert_eq!(
                get_kind(store, main.as_str()).unwrap(),
                Some(MemoryKind::Episodic)
            );
            let after = inject(store, inject_request("C0 Memory Kind Unique"))
                .expect("inject after kind write");
            assert_eq!(
                after
                    .hits
                    .iter()
                    .find(|hit| hit.knowledge_id == main.as_str())
                    .expect("episodic hit")
                    .memory_kind
                    .as_deref(),
                Some("episodic")
            );
            let events = memory_kind::recent_episodic(store, Some("c0-session"), 10, 3650)
                .expect("episodic events");
            assert!(events.iter().any(|event| {
                event.knowledge_id == main.as_str()
                    && event.content.contains("C0 Memory Kind Unique")
            }));
        }
        WriterCase::Integrity => {
            let projected = integrity::integrity_for(store, main.as_str())
                .expect("integrity read")
                .expect("integrity projection");
            assert_eq!(projected.grounding, "unsupported");
            let outcome = search(store, "C0 integrity unique");
            let item = outcome
                .slice
                .items
                .iter()
                .find(|item| item.knowledge_id == main)
                .expect("trust item");
            assert_eq!(item.grounding.as_deref(), Some("unsupported"));
            assert_eq!(item.usability, Some(projected.usability));
        }
        WriterCase::Signal => {
            let signal = load_signal(store, main.as_str())
                .expect("signal read")
                .expect("signal projection");
            assert_eq!(signal.authority, "stated");
            assert_eq!(signal.revision_id, head(store, &main).as_str());
        }
        WriterCase::Domain => {
            assert_eq!(
                domain::domain_of(store, main.as_str()).expect("domain projection"),
                vec!["risk-control"]
            );
        }
        WriterCase::RelationDimension => {
            let projected =
                gswiki_engine::dimensions_for(store, object_id(case, "relation").as_str())
                    .expect("dimension read")
                    .expect("dimension projection");
            assert_eq!(projected.predicate, "depends_on");
            assert_eq!(
                projected.subject_id.as_deref(),
                Some(object_id(case, "subject").as_str())
            );
            assert_eq!(
                projected.object_id.as_deref(),
                Some(object_id(case, "object").as_str())
            );
        }
    }
}

fn behavior_case(case: WriterCase) {
    let _guard = test_lock();
    let _ranker = (case == WriterCase::AccessStat).then(RankerEnvGuard::activation);
    let mut stores = dual_store();
    setup_writer_case(case, &mut stores.writer);
    assert_behavior_before(case, &mut stores.reader);
    run_writer(case, &mut stores.writer);
    assert_behavior_after(case, &mut stores.reader);
}

fn run_child_writer(case: WriterCase, root: &Path) {
    let output = Command::new(std::env::current_exe().expect("current test executable"))
        .args([
            "--exact",
            CHILD_TEST,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ROOT, root)
        .env(CHILD_CASE, case.slug())
        .output()
        .expect("spawn writer child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let transcript = format!("{stdout}{stderr}");
    assert!(output.status.success(), "writer child failed: {transcript}");
    let marker = format!("C0_CHILD_WRITER_EXECUTED case={} pid=", case.slug());
    let line = transcript
        .lines()
        .find(|line| line.contains(&marker))
        .unwrap_or_else(|| panic!("missing child execution marker: {transcript}"));
    let pid: u32 = line
        .rsplit("pid=")
        .next()
        .and_then(|value| value.trim().parse().ok())
        .expect("child pid");
    assert_ne!(
        pid,
        std::process::id(),
        "writer must run in a real child process"
    );
    eprintln!("{line}");
}

fn generation_case(case: WriterCase) {
    let _guard = test_lock();
    let _ranker = (case == WriterCase::AccessStat).then(RankerEnvGuard::activation);
    let mut stores = dual_store();
    setup_writer_case(case, &mut stores.writer);
    let before = generation(&stores.reader);
    run_child_writer(case, stores.directory.path());
    assert_generation_increment(&stores.reader, before, case.slug());
}

#[test]
#[ignore = "spawned only by generation_case with an explicit temporary root and writer case"]
fn retrieval_writer_child_process() {
    let root = PathBuf::from(std::env::var_os(CHILD_ROOT).expect("child root"));
    let case = WriterCase::parse(std::env::var(CHILD_CASE).expect("child case").as_str());
    let mut store = Store::open(root).expect("child store");
    run_writer(case, &mut store);
    println!(
        "C0_CHILD_WRITER_EXECUTED case={} pid={}",
        case.slug(),
        std::process::id()
    );
}

macro_rules! writer_contract {
    ($behavior:ident, $generation:ident, $case:ident) => {
        #[test]
        fn $behavior() {
            behavior_case(WriterCase::$case);
        }

        #[test]
        fn $generation() {
            generation_case(WriterCase::$case);
        }
    };
}

writer_contract!(
    behavior_publish,
    generation_publish_uses_real_child,
    Publish
);
writer_contract!(behavior_revise, generation_revise_uses_real_child, Revise);
writer_contract!(
    behavior_canonical_merge,
    generation_canonical_merge_uses_real_child,
    CanonicalMerge
);
writer_contract!(
    behavior_consolidate_merge,
    generation_consolidate_merge_uses_real_child,
    ConsolidateMerge
);
writer_contract!(behavior_prune, generation_prune_uses_real_child, Prune);
writer_contract!(
    behavior_split_prepare,
    generation_split_prepare_uses_real_child,
    SplitPrepare
);
writer_contract!(
    behavior_split_finalize,
    generation_split_finalize_uses_real_child,
    SplitFinalize
);
writer_contract!(
    behavior_outbox_replay,
    generation_outbox_replay_uses_real_child,
    OutboxReplay
);
writer_contract!(
    behavior_search_rebuild,
    generation_search_rebuild_uses_real_child,
    SearchRebuild
);
writer_contract!(
    behavior_document_rebuild,
    generation_document_rebuild_uses_real_child,
    DocumentRebuild
);
writer_contract!(
    behavior_legacy_access,
    generation_legacy_access_uses_real_child,
    LegacyAccess
);
writer_contract!(
    behavior_access_stat,
    generation_access_stat_uses_real_child,
    AccessStat
);
writer_contract!(behavior_opened, generation_opened_uses_real_child, Opened);
writer_contract!(
    behavior_applied,
    generation_applied_uses_real_child,
    Applied
);
writer_contract!(behavior_review, generation_review_uses_real_child, Review);
writer_contract!(
    behavior_retire_review,
    generation_retire_review_uses_real_child,
    RetireReview
);
writer_contract!(
    behavior_restore_review,
    generation_restore_review_uses_real_child,
    RestoreReview
);
writer_contract!(
    behavior_retire_recall,
    generation_retire_recall_uses_real_child,
    RetireRecall
);
writer_contract!(
    behavior_restore_recall,
    generation_restore_recall_uses_real_child,
    RestoreRecall
);
writer_contract!(
    behavior_memory_kind,
    generation_memory_kind_uses_real_child,
    MemoryKind
);
writer_contract!(
    behavior_integrity,
    generation_integrity_uses_real_child,
    Integrity
);
writer_contract!(behavior_signal, generation_signal_uses_real_child, Signal);
writer_contract!(behavior_domain, generation_domain_uses_real_child, Domain);
writer_contract!(
    behavior_relation_dimension,
    generation_relation_dimension_uses_real_child,
    RelationDimension
);

#[test]
fn duplicate_opened_and_applied_do_not_advance_generation() {
    let _guard = test_lock();
    let mut stores = dual_store();
    publish_concept(
        &mut stores.writer,
        "C0 Duplicate Access",
        "duplicate access",
        "duplicate-access",
    );
    let outcome = search(&mut stores.reader, "C0 Duplicate Access");
    let scope = MemoryScope::harness("c0-harness").unwrap();
    record_exposed(&stores.writer, &outcome, &scope, Some(T1)).expect("exposure fixture");
    let opened = access_event("c0-opened-duplicate", &outcome, &scope, false);
    let applied = access_event("c0-applied-duplicate", &outcome, &scope, true);
    record_opened(&stores.writer, &opened).expect("opened fixture");
    record_applied(&stores.writer, &applied).expect("applied fixture");
    let before = generation(&stores.reader);

    assert_eq!(
        record_opened(&stores.writer, &opened).unwrap(),
        MemoryEventWrite::Duplicate
    );
    assert_eq!(
        record_applied(&stores.writer, &applied).unwrap(),
        MemoryEventWrite::Duplicate
    );
    assert_generation_unchanged(&stores.reader, before, "duplicate opened/applied");
}

#[test]
fn duplicate_and_stale_review_do_not_advance_generation() {
    let _guard = test_lock();
    let mut stores = dual_store();
    let id = publish_concept(
        &mut stores.writer,
        "C0 Review Negative",
        "review negative",
        "review-negative",
    );
    let effective = review_meta("c0-review-negative-effective", T2);
    review_memory_with_meta_outcome(&mut stores.writer, &id, 5, "c0-harness", None, &effective)
        .expect("review fixture");
    let before = generation(&stores.reader);

    let duplicate =
        review_memory_with_meta_outcome(&mut stores.writer, &id, 5, "c0-harness", None, &effective)
            .expect("duplicate review");
    assert_eq!(duplicate.legacy_outcome, ReviewProjectionStatus::NoOp);
    assert_eq!(duplicate.scoped_outcome, ReviewProjectionStatus::NoOp);
    let stale = review_memory_with_meta_outcome(
        &mut stores.writer,
        &id,
        4,
        "c0-harness",
        None,
        &review_meta("c0-review-stale", T1),
    )
    .expect("stale review");
    assert_eq!(stale.legacy_outcome, ReviewProjectionStatus::Stale);
    assert_eq!(stale.scoped_outcome, ReviewProjectionStatus::Stale);
    assert_generation_unchanged(&stores.reader, before, "duplicate/stale review");
    assert_eq!(stale.scoped.state.review_count, 1);
}

#[test]
fn duplicate_stale_and_noop_review_retirement_do_not_advance_generation() {
    let _guard = test_lock();
    let mut stores = dual_store();
    let id = publish_concept(
        &mut stores.writer,
        "C0 Review Retirement Negative",
        "negative",
        "review-retirement-negative",
    );
    let scope = MemoryScope::harness("c0-harness").unwrap();
    review_memory_with_meta_outcome(
        &mut stores.writer,
        &id,
        5,
        "c0-harness",
        None,
        &review_meta("c0-review-retirement-negative-base", T1),
    )
    .expect("review fixture");
    retire_review(
        &mut stores.writer,
        &id,
        &scope,
        "c0-review-retire-duplicate",
        Some(T2),
    )
    .expect("retired fixture");
    let retired_generation = generation(&stores.reader);

    retire_review(
        &mut stores.writer,
        &id,
        &scope,
        "c0-review-retire-duplicate",
        Some(T2),
    )
    .expect("duplicate retire");
    retire_review(
        &mut stores.writer,
        &id,
        &scope,
        "c0-review-retire-noop",
        Some(T2),
    )
    .expect("no-op retire");
    assert_generation_unchanged(
        &stores.reader,
        retired_generation,
        "duplicate/no-op retire_review",
    );

    restore_review(
        &mut stores.writer,
        &id,
        &scope,
        "c0-review-restore-duplicate",
        Some(T3),
    )
    .expect("restored fixture");
    let restored_generation = generation(&stores.reader);
    restore_review(
        &mut stores.writer,
        &id,
        &scope,
        "c0-review-restore-duplicate",
        Some(T3),
    )
    .expect("duplicate restore");
    restore_review(
        &mut stores.writer,
        &id,
        &scope,
        "c0-review-restore-noop",
        Some(T3),
    )
    .expect("no-op restore");
    retire_review(
        &mut stores.writer,
        &id,
        &scope,
        "c0-review-retire-stale",
        Some(T2),
    )
    .expect("stale retire");

    assert_generation_unchanged(
        &stores.reader,
        restored_generation,
        "duplicate/no-op restore_review and stale retire_review",
    );
    let projection: String = stores
        .reader
        .connection()
        .query_row(
            "SELECT json_extract(payload_json,'$.scoped_projection')
             FROM canonical_memory_event_log WHERE event_id='c0-review-retire-stale'",
            [],
            |row| row.get(0),
        )
        .expect("stale projection");
    assert_eq!(projection, "stale");
}

#[test]
fn duplicate_and_noop_recall_transitions_do_not_advance_generation() {
    let _guard = test_lock();
    let mut stores = dual_store();
    let id = publish_concept(
        &mut stores.writer,
        "C0 Recall Negative",
        "recall negative",
        "recall-negative",
    );
    let scope = MemoryScope::harness("c0-harness").unwrap();
    retire_recall(
        &stores.writer,
        &id,
        &scope,
        "c0-recall-retire-duplicate",
        Some(T1),
    )
    .expect("retired fixture");
    let retired_generation = generation(&stores.reader);

    retire_recall(
        &stores.writer,
        &id,
        &scope,
        "c0-recall-retire-duplicate",
        Some(T1),
    )
    .expect("duplicate retire");
    retire_recall(
        &stores.writer,
        &id,
        &scope,
        "c0-recall-retire-noop",
        Some(T1),
    )
    .expect("no-op retire");
    assert_generation_unchanged(
        &stores.reader,
        retired_generation,
        "duplicate/no-op retire_recall",
    );

    restore_recall(
        &stores.writer,
        &id,
        &scope,
        "c0-recall-restore-duplicate",
        Some(T2),
    )
    .expect("restored fixture");
    let restored_generation = generation(&stores.reader);
    restore_recall(
        &stores.writer,
        &id,
        &scope,
        "c0-recall-restore-duplicate",
        Some(T2),
    )
    .expect("duplicate restore");
    restore_recall(
        &stores.writer,
        &id,
        &scope,
        "c0-recall-restore-noop",
        Some(T2),
    )
    .expect("no-op restore");
    assert_generation_unchanged(
        &stores.reader,
        restored_generation,
        "duplicate/no-op restore_recall",
    );
}

#[test]
fn exposed_replay_does_not_advance_generation_or_seed_activation_order() {
    let _guard = test_lock();
    let _ranker = RankerEnvGuard::activation();
    let mut stores = dual_store();
    let a = publish_concept(
        &mut stores.writer,
        "C0EXPOSED shared",
        "identical exposed body",
        "exposed-a",
    );
    let b = publish_concept(
        &mut stores.writer,
        "C0EXPOSED shared",
        "identical exposed body",
        "exposed-b",
    );
    let outcome = search(&mut stores.reader, "C0EXPOSED");
    let initial_ids = result_ids(&outcome);
    let scope = MemoryScope::harness("c0-harness").unwrap();
    let before = generation(&stores.reader);

    assert!(
        record_exposed(&stores.writer, &outcome, &scope, Some(T1)).expect("first exposure") > 0
    );
    assert_generation_unchanged(&stores.reader, before, "first record_exposed");
    assert_eq!(
        record_exposed(&stores.writer, &outcome, &scope, Some(T1)).expect("replay exposure"),
        0
    );
    assert_generation_unchanged(&stores.reader, before, "replay record_exposed");

    assert_eq!(
        result_ids(&search(&mut stores.reader, "C0EXPOSED")),
        initial_ids
    );
    for id in [a, b] {
        let state = MemoryService::new(&stores.reader)
            .access_state(&id, &scope)
            .expect("access state")
            .expect("exposure projection");
        assert_eq!(state.exposed_count, 1);
        assert!(usage_for(&stores.reader, id.as_str())
            .expect("usage")
            .is_none());
    }
}

#[test]
fn pending_capture_is_visible_without_advancing_generation() {
    let _guard = test_lock();
    let mut stores = dual_store();
    let before = generation(&stores.reader);

    let result = capture::capture(
        &mut stores.writer,
        gswiki_engine::CaptureInput {
            harness_id: "c0-harness".into(),
            session_id: Some("c0-session".into()),
            kind: gswiki_engine::CaptureKind::Fact,
            content: "pending capture must remain outside canonical retrieval".into(),
            subject: Some("c0 pending".into()),
            tags: vec![],
            source_ref: None,
            confidence: Some(0.8),
        },
    )
    .expect("pending capture");

    assert_eq!(result.status, "pending");
    assert_generation_unchanged(&stores.reader, before, "pending capture");
    let pending = list_captures(&stores.reader, Some("c0-harness"), Some("pending"), 10)
        .expect("pending captures");
    assert_eq!(pending.len(), 1);
}

#[test]
fn decision_run_audit_and_chain_writes_do_not_advance_generation() {
    let _guard = test_lock();
    let mut stores = dual_store();
    publish_concept(
        &mut stores.writer,
        "C0 Audit Unique",
        "audit warm body and separate decision token C0DECISION",
        "audit-fixture",
    );
    search(&mut stores.writer, "C0 Audit Unique");
    let before = generation(&stores.reader);
    let counts_before: Vec<i64> = [
        "canonical_recall_decision",
        "canonical_search_run",
        "audit_operations",
        "canonical_search_chain",
    ]
    .iter()
    .map(|table| row_count(&stores.reader, table))
    .collect();

    let (outcome, audit) = SearchService::new(&mut stores.writer)
        .search_compute(QuerySpec::for_text("C0DECISION", 10))
        .expect("compute decision");
    SearchService::persist_audit(&stores.writer, audit).expect("persist decision audit");

    assert_generation_unchanged(
        &stores.reader,
        before,
        "decision/run/audit/chain persistence",
    );
    let counts_after: Vec<i64> = [
        "canonical_recall_decision",
        "canonical_search_run",
        "audit_operations",
        "canonical_search_chain",
    ]
    .iter()
    .map(|table| row_count(&stores.reader, table))
    .collect();
    assert!(counts_after
        .iter()
        .zip(counts_before)
        .all(|(after, before)| *after > before));
    assert!(outcome.decision_id.is_some());
}

#[test]
fn failed_outbox_retries_then_dead_letters_without_advancing_generation() {
    let _guard = test_lock();
    let stores = dual_store();
    stores
        .writer
        .connection()
        .execute(
            "INSERT INTO outbox(event_id,event_kind,payload_json)
             VALUES ('c0-unknown-event','canonical.unknown','{\"commit_seq\":1}')",
            [],
        )
        .expect("malformed outbox fixture");
    let worker = OutboxWorker::new(&stores.writer);
    let before = generation(&stores.reader);

    let first = worker.process_pending().expect("first failed attempt");
    assert_eq!(first.failed, 1);
    assert_eq!(first.pending, 1);
    assert_generation_unchanged(&stores.reader, before, "failed outbox retry");
    for _ in 1..MAX_ATTEMPTS {
        stores
            .writer
            .connection()
            .execute(
                "UPDATE outbox SET next_retry_at=NULL WHERE event_id='c0-unknown-event'",
                [],
            )
            .expect("open retry window fixture");
        worker.process_pending().expect("retry attempt");
    }

    let health = worker.health().expect("outbox health");
    assert_eq!(health.dead, 1);
    assert_eq!(health.pending, 0);
    assert_generation_unchanged(&stores.reader, before, "dead outbox event");
    assert_eq!(row_count(&stores.reader, "canonical_search_document"), 0);
}
