//! [修改内容→影响范围→验证方式]
//! 验收 outbox/search/document 的索引、进度与 G 原子提交，以及 fresh/cursor 快照边界。
//! 每个用例销毁临时 SQLite 库与连接；trigger、WAL writer 和 Embedder 均为测试侧故障注入。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, ContentHash, KnowledgeId, QuerySpec,
    RevisionId, ValidInterval,
};
use gswiki_engine::PruneMode;
use gswiki_engine::{
    advance_retrieval_generation, model::Embedder, record_index_identity, retrieval_generation,
    vector::VectorIndex, CanonicalEngine, CommandControl, EngineError, MemoryScope, OutboxWorker,
    SearchOutcome, SearchService, Store, MAX_ATTEMPTS,
};
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

static TEST_LOCK: Mutex<()> = Mutex::new(());

struct RankerGuard {
    previous: Option<std::ffi::OsString>,
}

impl RankerGuard {
    fn fusion() -> Self {
        let previous = std::env::var_os("GSWIKI_RANKER");
        std::env::set_var("GSWIKI_RANKER", "fusion");
        Self { previous }
    }
}

impl Drop for RankerGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("GSWIKI_RANKER", value),
            None => std::env::remove_var("GSWIKI_RANKER"),
        }
    }
}

fn test_lock() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

struct TestStore {
    _directory: tempfile::TempDir,
    store: Store,
}

impl Deref for TestStore {
    type Target = Store;

    fn deref(&self) -> &Self::Target {
        &self.store
    }
}

impl DerefMut for TestStore {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.store
    }
}

fn store() -> TestStore {
    let directory = tempfile::tempdir().expect("temporary store");
    let store = Store::open(directory.path()).expect("open store");
    TestStore {
        _directory: directory,
        store,
    }
}

fn rooted_store() -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().expect("temporary store");
    let store = Store::open(directory.path()).expect("open store");
    (directory, store)
}

fn publish_claim(store: &mut Store, marker: &str, body: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some(format!("{marker} {body}")),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("retrieval-atomicity-test", "publish claim", marker),
        )
        .expect("publish claim");
    id
}

fn search(store: &mut Store, text: &str) -> SearchOutcome {
    SearchService::new(store)
        .search(QuerySpec::for_text(text, 10))
        .expect("search")
}

fn generation(store: &Store) -> u64 {
    retrieval_generation(store.connection()).expect("generation")
}

fn meta(store: &Store, key: &str) -> Option<String> {
    store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .expect("metadata")
}

fn count(store: &Store, sql: &str) -> i64 {
    store
        .connection()
        .query_row(sql, [], |row| row.get(0))
        .expect("count")
}

#[derive(Debug, PartialEq)]
struct ProjectionState {
    generation: u64,
    documents: i64,
    fts: i64,
    processed: i64,
    watermark: Option<i64>,
    index_commit: Option<String>,
    index_version: Option<String>,
}

fn projection_state(store: &Store) -> ProjectionState {
    ProjectionState {
        generation: generation(store),
        documents: count(store, "SELECT COUNT(*) FROM canonical_search_document"),
        fts: count(store, "SELECT COUNT(*) FROM canonical_search_fts"),
        processed: count(
            store,
            "SELECT COUNT(*) FROM outbox WHERE processed_at IS NOT NULL",
        ),
        watermark: store
            .connection()
            .query_row(
                "SELECT derived_from_commit FROM projection_state WHERE projection='search_index'",
                [],
                |row| row.get(0),
            )
            .optional()
            .expect("watermark"),
        index_commit: meta(store, "index_commit"),
        index_version: meta(store, "index_version"),
    }
}

fn audit_counts(store: &Store) -> (i64, i64, i64, i64) {
    (
        count(store, "SELECT COUNT(*) FROM canonical_search_chain"),
        count(store, "SELECT COUNT(*) FROM canonical_recall_decision"),
        count(store, "SELECT COUNT(*) FROM canonical_search_run"),
        count(store, "SELECT COUNT(*) FROM audit_operations"),
    )
}

fn fail_generation(store: &Store) {
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_retrieval_generation
             BEFORE UPDATE ON canonical_search_meta
             WHEN NEW.key='retrieval_generation' AND NEW.value<>OLD.value
             BEGIN SELECT RAISE(ABORT,'injected generation failure'); END;",
        )
        .expect("generation trigger");
}

fn fail_processed(store: &Store) {
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_outbox_processed
             BEFORE UPDATE ON outbox
             WHEN OLD.processed_at IS NULL AND NEW.processed_at IS NOT NULL
             BEGIN SELECT RAISE(ABORT,'injected processed failure'); END;",
        )
        .expect("processed trigger");
}

fn force_full_rebuild(store: &Store) {
    store
        .connection()
        .execute(
            "INSERT INTO canonical_search_meta(key,value) VALUES('index_version','test-force-rebuild')
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .expect("force full rebuild fixture");
}

fn insert_legacy_chunk(store: &Store, external_id: &str, file: &str, content: &str) {
    store
        .connection()
        .execute(
            "INSERT INTO legacy_records(
                importer,external_id,legacy_kind,raw_json,content_hash,normalization_status,updated_at
             ) VALUES('memory_db_v1',?1,'claim',?2,?3,'normalized','2026-01-01T00:00:00Z')",
            params![
                external_id,
                serde_json::json!({"file":file,"chunk_idx":0,"content":content}).to_string(),
                format!("hash-{external_id}")
            ],
        )
        .expect("legacy chunk fixture");
}

fn link_legacy_chunk(store: &Store, external_id: &str, id: &KnowledgeId) {
    let revision: String = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .expect("head revision");
    store
        .connection()
        .execute(
            "INSERT INTO canonical_legacy_link(
                importer,external_id,link_kind,knowledge_id,revision_id,
                source_content_hash,evidence_id,promoted_at
             ) VALUES('memory_db_v1',?1,'node',?2,?3,?4,?5,'2026-01-01T00:00:00Z')",
            params![
                external_id,
                id.as_str(),
                revision,
                "source-hash",
                "evidence-c2"
            ],
        )
        .expect("legacy link fixture");
}

fn decision_chain(store: &Store, outcome: &SearchOutcome) -> Value {
    let json: String = store
        .connection()
        .query_row(
            "SELECT chain_json FROM canonical_recall_decision WHERE decision_id=?1",
            [outcome.decision_id.as_ref().unwrap().as_str()],
            |row| row.get(0),
        )
        .expect("decision chain");
    serde_json::from_str(&json).expect("chain json")
}

#[test]
fn outbox_processed_failure_rolls_back_every_projection_marker() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let mut store = store();
    publish_claim(&mut store, "C2_PROCESSED_ROLLBACK", "index must roll back");
    let before = projection_state(&store);
    fail_processed(&store);

    let stats = OutboxWorker::new(&store)
        .process_pending()
        .expect("failure is recorded");
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.processed, 0);
    assert_eq!(projection_state(&store), before);
}

#[test]
fn outbox_generation_failure_rolls_back_and_never_publishes_a_healthy_negative_chain() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let mut store = store();
    let initial = search(&mut store, "C2_GENERATION_ROLLBACK");
    assert!(initial.slice.items.is_empty());
    publish_claim(&mut store, "C2_GENERATION_ROLLBACK", "visible after retry");
    let before = projection_state(&store);
    let audits_before = audit_counts(&store);
    fail_generation(&store);

    let failed =
        SearchService::new(&mut store).search(QuerySpec::for_text("C2_GENERATION_ROLLBACK", 10));
    assert!(
        failed.is_err(),
        "writer failure must not return a healthy cached negative"
    );
    assert_eq!(projection_state(&store), before);
    assert_eq!(audit_counts(&store), audits_before);

    store
        .connection()
        .execute("DROP TRIGGER fail_retrieval_generation", [])
        .unwrap();
    store
        .connection()
        .execute(
            "UPDATE outbox SET next_retry_at=NULL WHERE processed_at IS NULL",
            [],
        )
        .unwrap();
    let recovered = search(&mut store, "C2_GENERATION_ROLLBACK");
    assert_eq!(recovered.slice.items.len(), 1);
    assert_eq!(generation(&store), before.generation + 1);
    assert!(audit_counts(&store).0 > audits_before.0);
}

#[test]
fn full_rebuild_processed_failure_rolls_back_index_backlog_watermark_and_generation() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let mut store = store();
    publish_claim(&mut store, "C2_FULL_PROCESSED", "full rebuild rollback");
    force_full_rebuild(&store);
    let before = projection_state(&store);
    fail_processed(&store);

    assert!(SearchService::new(&mut store).rebuild_index().is_err());
    assert_eq!(projection_state(&store), before);
}

#[test]
fn full_rebuild_generation_failure_rolls_back_index_backlog_watermark_and_generation() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let mut store = store();
    publish_claim(&mut store, "C2_FULL_GENERATION", "full rebuild rollback");
    force_full_rebuild(&store);
    let before = projection_state(&store);
    fail_generation(&store);

    assert!(SearchService::new(&mut store).rebuild_index().is_err());
    assert_eq!(projection_state(&store), before);
}

#[test]
fn failure_arm_metadata_second_write_rolls_back_failure_and_watermark() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let mut store = store();
    publish_claim(&mut store, "C2_FAILURE_META", "initial committed index");
    OutboxWorker::new(&store).process_pending().unwrap();
    let commit = OutboxWorker::new(&store).health().unwrap().canonical_commit;
    store
        .connection()
        .execute(
            "INSERT INTO outbox(event_id,event_kind,payload_json,commit_seq)
             VALUES('c2-failure-meta','canonical.unknown','{}',?1)",
            [commit as i64],
        )
        .unwrap();
    let before = projection_state(&store);
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_failure_arm_index_commit
             BEFORE UPDATE ON canonical_search_meta
             WHEN NEW.key='index_commit'
             BEGIN SELECT RAISE(ABORT,'injected failure-arm metadata failure'); END;",
        )
        .unwrap();

    assert!(OutboxWorker::new(&store).process_pending().is_err());
    assert_eq!(projection_state(&store), before);
    let failure: (i64, Option<String>) = store
        .connection()
        .query_row(
            "SELECT attempts,last_error FROM outbox WHERE event_id='c2-failure-meta'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(failure, (0, None));

    store
        .connection()
        .execute("DROP TRIGGER fail_failure_arm_index_commit", [])
        .unwrap();
    let retry = OutboxWorker::new(&store).process_pending().unwrap();
    assert_eq!(retry.failed, 1);
    assert_eq!(generation(&store), before.generation);
    assert_eq!(retry.watermark, commit - 1);
}

#[test]
fn document_generation_failure_rolls_back_existing_projection() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let (_directory, mut store) = rooted_store();
    insert_legacy_chunk(
        &store,
        "chunks:c2-doc-a",
        "c2/a.md",
        "# A\n\nOriginal document body.",
    );
    gswiki_engine::rebuild_document_projection(&mut store).unwrap();
    insert_legacy_chunk(
        &store,
        "chunks:c2-doc-b",
        "c2/b.md",
        "# B\n\nMust not partially appear.",
    );
    let before = generation(&store);
    let documents_before = count(&store, "SELECT COUNT(*) FROM canonical_document");
    let sections_before = count(&store, "SELECT COUNT(*) FROM canonical_document_section");
    fail_generation(&store);

    assert!(gswiki_engine::rebuild_document_projection(&mut store).is_err());
    assert_eq!(generation(&store), before);
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM canonical_document"),
        documents_before
    );
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM canonical_document_section"),
        sections_before
    );
}

#[test]
fn malformed_outbox_retry_and_dead_never_advance_generation() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let store = store();
    store
        .connection()
        .execute(
            "INSERT INTO outbox(event_id,event_kind,payload_json)
             VALUES('c2-malformed','canonical.publish','not-json')",
            [],
        )
        .unwrap();
    let before = generation(&store);
    let worker = OutboxWorker::new(&store);
    for attempt in 0..MAX_ATTEMPTS {
        store
            .connection()
            .execute(
                "UPDATE outbox SET next_retry_at=NULL WHERE event_id='c2-malformed'",
                [],
            )
            .unwrap();
        let stats = worker.process_pending().unwrap();
        assert_eq!(stats.failed, 1);
        assert_eq!(generation(&store), before, "failed attempt {attempt}");
    }
    assert_eq!(worker.health().unwrap().dead, 1);
    assert_eq!(generation(&store), before);
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM canonical_search_document"),
        0
    );
}

#[test]
fn same_commit_document_reprojection_produces_a_fresh_chain() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let (_directory, mut store) = rooted_store();
    let id = publish_claim(&mut store, "C2_REPROJECT", "raw source summary");
    let first = search(&mut store, "C2_REPROJECT");
    let commit_before = first.staleness.canonical_commit;
    let generation_before = generation(&store);
    insert_legacy_chunk(
        &store,
        "chunks:c2-reproject",
        "c2/reproject.md",
        "# Reprojected heading\n\nC2_REPROJECT rebuilt clean excerpt with enough prose.",
    );
    link_legacy_chunk(&store, "chunks:c2-reproject", &id);

    gswiki_engine::rebuild_document_projection(&mut store).unwrap();
    force_full_rebuild(&store);
    SearchService::new(&mut store).rebuild_index().unwrap();
    let fresh = search(&mut store, "C2_REPROJECT");

    assert_eq!(fresh.staleness.canonical_commit, commit_before);
    assert!(generation(&store) > generation_before);
    assert_ne!(fresh.decision_id, first.decision_id);
    assert!(fresh.slice.items[0]
        .summary
        .contains("rebuilt clean excerpt"));
    assert_ne!(
        decision_chain(&store, &fresh)["chain_key"],
        decision_chain(&store, &first)["chain_key"]
    );
}

#[test]
fn legacy_cursor_does_not_read_current_generation() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let mut store = store();
    publish_claim(&mut store, "C2_CURSOR_ALPHA", "first legacy item");
    publish_claim(&mut store, "C2_CURSOR_BETA", "second legacy item");
    OutboxWorker::new(&store).process_pending().unwrap();
    store
        .connection()
        .execute(
            "UPDATE canonical_search_meta SET value='0' WHERE key='retrieval_generation'",
            [],
        )
        .unwrap();
    let first = SearchService::new(&mut store)
        .search(QuerySpec::for_text("C2_CURSOR", 1))
        .unwrap();
    assert!(first.slice.next_cursor.is_some());
    store
        .connection()
        .execute(
            "UPDATE canonical_search_meta SET value='cursor-must-not-read-this' WHERE key='retrieval_generation'",
            [],
        )
        .unwrap();

    let mut page = QuerySpec::for_text("C2_CURSOR", 1);
    page.cursor = first.slice.next_cursor;
    let second = SearchService::new(&mut store).search(page).unwrap();
    assert_eq!(second.decision_id, first.decision_id);
    assert_eq!(second.slice.items.len(), 1);
}

#[test]
fn historical_snapshot_uses_latest_retained_chain_across_generations() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let mut store = store();
    publish_claim(&mut store, "C2_HISTORY_ALPHA", "first historical item");
    publish_claim(&mut store, "C2_HISTORY_BETA", "second historical item");
    let first = SearchService::new(&mut store)
        .search(QuerySpec::for_text("C2_HISTORY", 1))
        .unwrap();

    let transaction = store.connection().unchecked_transaction().unwrap();
    advance_retrieval_generation(&transaction).unwrap();
    transaction.commit().unwrap();
    let second = SearchService::new(&mut store)
        .search(QuerySpec::for_text("C2_HISTORY", 1))
        .unwrap();
    assert_eq!(second.snapshot_id, first.snapshot_id);
    assert_ne!(second.decision_id, first.decision_id);

    publish_claim(&mut store, "C2_HISTORY_LATE", "not in the old snapshot");
    OutboxWorker::new(&store).process_pending().unwrap();
    let mut retained_query = QuerySpec::for_text("C2_HISTORY", 1);
    retained_query.snapshot = gswiki_domain::SnapshotSelector::At(first.snapshot_id.clone());
    let retained = SearchService::new(&mut store)
        .search(retained_query)
        .unwrap();
    assert_eq!(retained.decision_id, second.decision_id);
    assert_eq!(retained.cache, "snapshot_chain");
    assert_eq!(retained.slice.items.len(), 1);

    let mut missing_query = QuerySpec::for_text("C2_HISTORY_DIFFERENT", 1);
    missing_query.snapshot = gswiki_domain::SnapshotSelector::At(first.snapshot_id);
    assert!(SearchService::new(&mut store)
        .search(missing_query)
        .is_err());
}

#[test]
fn historical_snapshot_rejects_new_request_after_same_commit_index_reprojection() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let mut store = store();
    publish_claim(&mut store, "C2_INDEX_GUARD", "visible in the old index");
    search(&mut store, "C2_INDEX_GUARD");
    publish_claim(
        &mut store,
        "C2_INDEX_GUARD_LATE",
        "visible only after replay",
    );

    // search_compute does not drain the outbox. It therefore creates S0=(C,I0)
    // while the second canonical commit is already durable but not yet indexed.
    let (base, audit) = SearchService::new(&mut store)
        .search_compute(QuerySpec::for_text("C2_INDEX_GUARD", 10))
        .unwrap();
    SearchService::persist_audit(&store, audit).unwrap();
    assert!(base.staleness.canonical_commit > base.staleness.index_commit);
    OutboxWorker::new(&store).process_pending().unwrap();
    let current = OutboxWorker::new(&store).health().unwrap();
    assert_eq!(current.canonical_commit, base.staleness.canonical_commit);
    assert!(current.watermark > base.staleness.index_commit);

    let mut new_request = QuerySpec::for_text("C2_INDEX_GUARD_NEW_REQUEST", 10);
    new_request.snapshot = gswiki_domain::SnapshotSelector::At(base.snapshot_id.clone());
    let audits_before = audit_counts(&store);
    assert!(matches!(
        SearchService::new(&mut store).search(new_request.clone()),
        Err(gswiki_engine::EngineError::NotFound(_))
    ));
    assert_eq!(audit_counts(&store), audits_before);

    let mut retained_request = QuerySpec::for_text("C2_INDEX_GUARD", 10);
    retained_request.snapshot = gswiki_domain::SnapshotSelector::At(base.snapshot_id.clone());
    let retained = SearchService::new(&mut store)
        .search(retained_request)
        .unwrap();
    assert_eq!(retained.decision_id, base.decision_id);
    assert_eq!(retained.cache, "snapshot_chain");

    new_request.snapshot = gswiki_domain::SnapshotSelector::Latest;
    let current = SearchService::new(&mut store).search(new_request).unwrap();
    assert_eq!(current.cache, "new_index");
    assert_ne!(current.snapshot_id, base.snapshot_id);
}

fn three_item_history(marker: &str) -> (TestStore, SearchOutcome, Vec<Vec<String>>) {
    let mut store = store();
    for suffix in ["A", "B", "C"] {
        publish_claim(&mut store, &format!("{marker}_{suffix}"), "paging fixture");
    }
    let first = SearchService::new(&mut store)
        .search(QuerySpec::for_text(marker, 1))
        .unwrap();
    let mut pages = vec![page_ids(&first)];
    let mut cursor = first.slice.next_cursor.clone();
    while let Some(encoded) = cursor {
        let mut query = QuerySpec::for_text(marker, 1);
        query.cursor = Some(encoded);
        let outcome = SearchService::new(&mut store).search(query).unwrap();
        pages.push(page_ids(&outcome));
        cursor = outcome.slice.next_cursor;
    }
    assert_eq!(pages.len(), 3);
    assert!(pages.iter().all(|page| page.len() == 1));
    (store, first, pages)
}

fn page_ids(outcome: &SearchOutcome) -> Vec<String> {
    outcome
        .slice
        .items
        .iter()
        .map(|item| item.knowledge_id.as_str().to_owned())
        .collect()
}

fn head_revision(store: &Store, id: &str) -> RevisionId {
    let revision: String = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    RevisionId::from_value(revision).unwrap()
}

fn assert_history_and_latest_have_consistent_shapes(
    store: &mut Store,
    marker: &str,
    base: &SearchOutcome,
    original_pages: &[Vec<String>],
) {
    let removed = original_pages[0][0].clone();
    let mut first_query = QuerySpec::for_text(marker, 1);
    first_query.snapshot = gswiki_domain::SnapshotSelector::At(base.snapshot_id.clone());
    let mut page = SearchService::new(store).search(first_query).unwrap();
    for (index, expected) in original_pages.iter().enumerate() {
        if index > 0 {
            let mut query = QuerySpec::for_text(marker, 1);
            query.cursor = page.slice.next_cursor.clone();
            page = SearchService::new(store).search(query).unwrap();
        }
        assert_eq!(page_ids(&page), *expected, "historical page {index}");
        assert_eq!(page.slice.coverage.returned, 1);
        assert_eq!(
            page.slice.coverage.omitted,
            (original_pages.len() - index - 1) as u64
        );
        assert_eq!(
            page.slice.coverage.complete,
            index + 1 == original_pages.len()
        );
        assert_eq!(page.decision_id, base.decision_id);
    }
    assert!(page.slice.next_cursor.is_none());

    let latest = SearchService::new(store)
        .search(QuerySpec::for_text(marker, 10))
        .unwrap();
    assert_ne!(latest.decision_id, base.decision_id);
    assert_eq!(latest.slice.items.len(), 2);
    assert!(!page_ids(&latest).contains(&removed));
    assert_eq!(latest.slice.coverage.returned, 2);
    assert_eq!(latest.slice.coverage.omitted, 0);
    assert!(latest.slice.coverage.complete);

    let mut old_second = QuerySpec::for_text(marker, 1);
    old_second.cursor = base.slice.next_cursor.clone();
    let old_second = SearchService::new(store).search(old_second).unwrap();
    assert_eq!(page_ids(&old_second), original_pages[1]);
    assert_eq!(old_second.decision_id, base.decision_id);
}

#[test]
fn prune_keeps_historical_pages_stable_and_latest_generates_a_new_decision() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let (mut store, base, original_pages) = three_item_history("C2_PRUNE_PAGES");
    let removed = KnowledgeId::from_value(original_pages[0][0].clone()).unwrap();
    let expected = head_revision(&store, &original_pages[0][0]);
    CanonicalEngine::new(&mut store)
        .prune(
            removed,
            expected,
            PruneMode::Retracted,
            CommandControl::new(
                "retrieval-atomicity-test",
                "prune paging fixture",
                "prune-pages",
            ),
        )
        .unwrap();
    OutboxWorker::new(&store).process_pending().unwrap();
    assert_history_and_latest_have_consistent_shapes(
        &mut store,
        "C2_PRUNE_PAGES",
        &base,
        &original_pages,
    );
}

#[test]
fn merge_keeps_historical_pages_stable_and_latest_generates_a_new_decision() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let (mut store, base, original_pages) = three_item_history("C2_MERGE_PAGES");
    let removed = KnowledgeId::from_value(original_pages[0][0].clone()).unwrap();
    let survivor = KnowledgeId::from_value(original_pages[1][0].clone()).unwrap();
    let expected = head_revision(&store, &original_pages[0][0]);
    let mut control = CommandControl::new(
        "retrieval-atomicity-test",
        "merge paging fixture",
        "merge-pages",
    );
    control.confirmed_same_meaning = true;
    CanonicalEngine::new(&mut store)
        .merge(survivor, removed, expected, control)
        .unwrap();
    OutboxWorker::new(&store).process_pending().unwrap();
    assert_history_and_latest_have_consistent_shapes(
        &mut store,
        "C2_MERGE_PAGES",
        &base,
        &original_pages,
    );
}

struct WalWriterEmbedder {
    root: PathBuf,
    target_id: KnowledgeId,
    wrote: AtomicBool,
}

impl WalWriterEmbedder {
    fn write_new_generation(&self) {
        if self.wrote.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut writer = Store::open(&self.root).expect("independent WAL writer");
        publish_claim(&mut writer, "WRITER_AFTER_SNAPSHOT", "new canonical commit");
        OutboxWorker::new(&writer).process_pending().unwrap();
        let transaction = writer.connection().unchecked_transaction().unwrap();
        transaction
            .execute(
                "UPDATE canonical_search_document SET summary='after WAL snapshot summary' WHERE knowledge_id=?1",
                [self.target_id.as_str()],
            )
            .unwrap();
        advance_retrieval_generation(&transaction).unwrap();
        transaction.commit().unwrap();
    }
}

impl Embedder for WalWriterEmbedder {
    fn embed(&self, texts: &[String]) -> gswiki_engine::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|_| vec![1.0]).collect())
    }

    fn embed_one(&self, _text: &str) -> gswiki_engine::Result<Vec<f32>> {
        self.write_new_generation();
        Err(EngineError::InvalidState("degraded after WAL write".into()))
    }

    fn model(&self) -> &str {
        "wal-snapshot-model"
    }

    fn dim(&self) -> usize {
        1
    }
}

#[test]
fn fresh_compute_holds_one_wal_snapshot_and_next_fresh_observes_the_new_generation() {
    let _lock = test_lock();
    let _ranker = RankerGuard::fusion();
    let (directory, mut reader) = rooted_store();
    let id = publish_claim(
        &mut reader,
        "WAL_SNAPSHOT_TOKEN",
        "before WAL snapshot summary",
    );
    OutboxWorker::new(&reader).process_pending().unwrap();
    let vectors = VectorIndex::new(&reader);
    vectors.rebuild_units().unwrap();
    let unit = vectors
        .collect_units()
        .unwrap()
        .into_iter()
        .find(|unit| unit.knowledge_id == id)
        .unwrap();
    vectors
        .upsert_embedding(
            &id,
            &unit.revision_id,
            &[1.0],
            &ContentHash::from_bytes(unit.text.as_bytes()),
            "wal-snapshot-model",
        )
        .unwrap();
    record_index_identity(&reader, "wal-snapshot-model", 1, 1).unwrap();
    OutboxWorker::new(&reader).process_pending().unwrap();
    SearchService::new(&mut reader).rebuild_index().unwrap();
    reader
        .connection()
        .execute(
            "UPDATE canonical_search_meta SET value='7' WHERE key='retrieval_generation'",
            [],
        )
        .unwrap();
    let commit_before = OutboxWorker::new(&reader).health().unwrap();
    let embedder = WalWriterEmbedder {
        root: directory.path().to_path_buf(),
        target_id: id,
        wrote: AtomicBool::new(false),
    };

    let first = SearchService::new(&mut reader)
        .with_embedder(&embedder)
        .search(QuerySpec::for_text("WAL_SNAPSHOT_TOKEN", 10))
        .unwrap();
    assert!(embedder.wrote.load(Ordering::SeqCst));
    assert_eq!(
        first.staleness.canonical_commit,
        commit_before.canonical_commit
    );
    assert_eq!(first.staleness.index_commit, commit_before.watermark);
    assert_eq!(first.staleness.pending_events, 0);
    assert!(first.slice.items[0]
        .summary
        .contains("before WAL snapshot summary"));
    let first_chain = decision_chain(&reader, &first);
    assert!(first_chain["documents"][0]["summary"]
        .as_str()
        .unwrap()
        .contains("before WAL snapshot summary"));
    let expected_key = ContentHash::from_bytes(
        &serde_json::to_vec(&(
            first_chain["query_hash"].as_str().unwrap(),
            None::<MemoryScope>,
            7_u64,
        ))
        .unwrap(),
    );
    assert_eq!(first_chain["chain_key"], expected_key.to_string());

    let next = search(&mut reader, "WAL_SNAPSHOT_TOKEN");
    assert!(next.staleness.canonical_commit > first.staleness.canonical_commit);
    assert!(next.slice.items[0]
        .summary
        .contains("after WAL snapshot summary"));
    assert_ne!(next.decision_id, first.decision_id);
}
