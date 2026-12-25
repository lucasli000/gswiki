//! [修改内容→影响范围→验证方式]
//! 覆盖向量 staging 中断、原子激活回滚、同计数重嵌与 stale unit。
//! 仅使用临时 SQLite 库、触发器和受控 embedder；通过定向 cargo test 验证故障语义。
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, ContentHash, KnowledgeId, QuerySpec,
    ValidInterval,
};
use gswiki_engine::{
    model::Embedder, pack_f32, record_index_identity, retrieval_generation, vector::VectorIndex,
    CanonicalEngine, CommandControl, EngineError, SearchService, Store,
};

struct FixtureEmbedder {
    model: String,
    vector: Vec<f32>,
    documents: HashMap<String, Vec<f32>>,
    successful_calls: Option<usize>,
    reported_dim: Option<usize>,
    wrong_first_query_dim: bool,
    non_finite_first_query: bool,
    query_calls: AtomicUsize,
    calls: AtomicUsize,
}

impl FixtureEmbedder {
    fn new(model: &str, vector: &[f32]) -> Self {
        Self {
            model: model.into(),
            vector: vector.to_vec(),
            documents: HashMap::new(),
            successful_calls: None,
            reported_dim: None,
            wrong_first_query_dim: false,
            non_finite_first_query: false,
            query_calls: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
        }
    }

    fn failing_after(mut self, successful_calls: usize) -> Self {
        self.successful_calls = Some(successful_calls);
        self
    }

    fn with_reported_dim(mut self, dim: usize) -> Self {
        self.reported_dim = Some(dim);
        self
    }

    fn with_wrong_first_query_dim(mut self) -> Self {
        self.wrong_first_query_dim = true;
        self
    }

    fn with_non_finite_first_query(mut self) -> Self {
        self.non_finite_first_query = true;
        self
    }

    fn query_calls(&self) -> usize {
        self.query_calls.load(Ordering::SeqCst)
    }
}

impl Embedder for FixtureEmbedder {
    fn embed(&self, texts: &[String]) -> gswiki_engine::Result<Vec<Vec<f32>>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if self
            .successful_calls
            .is_some_and(|successful_calls| call >= successful_calls)
        {
            return Err(EngineError::InvalidState(
                "controlled document embedding failure".into(),
            ));
        }
        Ok(texts
            .iter()
            .map(|text| {
                self.documents
                    .iter()
                    .find(|(marker, _)| text.contains(marker.as_str()))
                    .map(|(_, vector)| vector.clone())
                    .unwrap_or_else(|| self.vector.clone())
            })
            .collect())
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.reported_dim.unwrap_or(self.vector.len())
    }

    fn embed_one(&self, _text: &str) -> gswiki_engine::Result<Vec<f32>> {
        let call = self.query_calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 && self.wrong_first_query_dim {
            Ok(vec![0.0; self.dim() + 1])
        } else if call == 0 && self.non_finite_first_query {
            let mut query = self.vector.clone();
            query[0] = f32::NAN;
            Ok(query)
        } else {
            Ok(self.vector.clone())
        }
    }
}

fn publish_assertion(store: &mut Store, marker: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some(format!(
                    "{marker} atomic vector fixture with enough prose for semantic indexing."
                )),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("vector-atomicity", "publish assertion", marker),
        )
        .unwrap();
    id
}

#[derive(Debug, PartialEq)]
struct VectorRow {
    knowledge_id: String,
    revision_id: String,
    model: String,
    dim: i64,
    embedding: Vec<u8>,
    content_hash: String,
}

fn vector_rows(store: &Store) -> Vec<VectorRow> {
    let mut statement = store
        .connection()
        .prepare(
            "SELECT knowledge_id,revision_id,model,dim,embedding,content_hash
             FROM canonical_search_vector ORDER BY knowledge_id",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok(VectorRow {
                knowledge_id: row.get(0)?,
                revision_id: row.get(1)?,
                model: row.get(2)?,
                dim: row.get(3)?,
                embedding: row.get(4)?,
                content_hash: row.get(5)?,
            })
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

fn meta(store: &Store, key: &str) -> Option<String> {
    store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .ok()
}

#[test]
fn interrupted_cross_model_staging_never_exposes_partial_generation() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "STAGING_ALPHA");
    publish_assertion(&mut store, "STAGING_BETA");
    let index = VectorIndex::new(&store);
    let model_a = FixtureEmbedder::new("model-a", &[1.0, 0.0]);
    index.refresh_with(&model_a).unwrap();
    let active_before = vector_rows(&store);
    let generation_before = retrieval_generation(store.connection()).unwrap();

    let model_b = FixtureEmbedder::new("model-b", &[0.0, 1.0]).failing_after(1);
    let staged = index.backfill(&model_b, 1).unwrap();
    assert_eq!(staged.embedded, 1, "one new-model row must be staged");
    assert_eq!(staged.remaining, 1);
    assert_eq!(vector_rows(&store), active_before);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before,
        "non-visible staging must not invalidate the active generation"
    );

    assert!(index.backfill(&model_b, 1).is_err());
    assert_eq!(vector_rows(&store), active_before);
    assert_eq!(meta(&store, "vector_model").as_deref(), Some("model-a"));
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before
    );

    let recovered = FixtureEmbedder::new("model-b", &[0.0, 1.0]);
    let activated = index.backfill(&recovered, 1).unwrap();
    assert_eq!(activated.remaining, 0);
    assert!(vector_rows(&store).iter().all(|row| row.model == "model-b"));
    assert_eq!(meta(&store, "vector_model").as_deref(), Some("model-b"));
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before + 1,
        "only atomic activation changes the visible generation"
    );
}

#[test]
fn activation_fault_rolls_back_vectors_identity_and_generation_together() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "ACTIVATION_ALPHA");
    publish_assertion(&mut store, "ACTIVATION_BETA");
    let index = VectorIndex::new(&store);
    index
        .refresh_with(&FixtureEmbedder::new("model-a", &[1.0, 0.0]))
        .unwrap();
    let model_b = FixtureEmbedder::new("model-b", &[0.0, 1.0]);
    assert_eq!(index.backfill(&model_b, 1).unwrap().embedded, 1);
    let active_before = vector_rows(&store);
    let generation_before = retrieval_generation(store.connection()).unwrap();

    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_model_b_activation
             BEFORE INSERT ON canonical_search_vector
             WHEN NEW.model='model-b'
             BEGIN SELECT RAISE(ABORT,'controlled activation fault'); END;",
        )
        .unwrap();
    assert!(index.backfill(&model_b, 1).is_err());
    assert_eq!(vector_rows(&store), active_before);
    assert_eq!(meta(&store, "vector_model").as_deref(), Some("model-a"));
    assert_eq!(meta(&store, "vector_state").as_deref(), Some("ready"));
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before,
        "a failed activation must roll back G with the active rows"
    );

    store
        .connection()
        .execute_batch("DROP TRIGGER fail_model_b_activation")
        .unwrap();
    assert_eq!(index.backfill(&model_b, 1).unwrap().remaining, 0);
    assert!(vector_rows(&store).iter().all(|row| row.model == "model-b"));
}

#[test]
fn same_count_reembedding_updates_contents_and_generation_but_noop_does_not() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "REEMBED_ONE");
    publish_assertion(&mut store, "REEMBED_TWO");
    let index = VectorIndex::new(&store);
    let embedder = FixtureEmbedder::new("shared-model", &[1.0, 0.0]);
    index.refresh_with(&embedder).unwrap();
    let before_rows = vector_rows(&store);
    let generation_before = retrieval_generation(store.connection()).unwrap();

    let units = index.collect_units().unwrap();
    for unit in &units {
        index
            .upsert_embedding(
                &unit.knowledge_id,
                &unit.revision_id,
                &[0.0, 1.0],
                &ContentHash::from_bytes(unit.text.as_bytes()),
                embedder.model(),
            )
            .unwrap();
    }
    let after_rows = vector_rows(&store);
    assert_eq!(after_rows.len(), before_rows.len());
    assert!(after_rows
        .iter()
        .all(|row| row.embedding == pack_f32(&[0.0, 1.0])));
    assert_ne!(after_rows, before_rows);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before + units.len() as u64
    );

    let generation_after = retrieval_generation(store.connection()).unwrap();
    let last = units.last().unwrap();
    index
        .upsert_embedding(
            &last.knowledge_id,
            &last.revision_id,
            &[0.0, 1.0],
            &ContentHash::from_bytes(last.text.as_bytes()),
            embedder.model(),
        )
        .unwrap();
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_after,
        "identical embedding content is a no-op, not a new version"
    );
}

#[test]
fn vector_with_stale_current_unit_hash_is_not_searchable() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut store, "STALE_CURRENT_UNIT");
    let index = VectorIndex::new(&store);
    index
        .refresh_with(&FixtureEmbedder::new("model-a", &[1.0, 0.0]))
        .unwrap();
    store
        .connection()
        .execute(
            "UPDATE canonical_vector_unit SET content_hash='stale-current-unit'
             WHERE knowledge_id=?1",
            [id.as_str()],
        )
        .unwrap();

    let candidates = index.search(&[1.0, 0.0], 10).unwrap();
    assert!(candidates.is_empty(), "stale unit leaked: {candidates:?}");
}

#[test]
fn provider_query_cannot_cross_model_and_equal_scores_use_stable_id_order() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "PROVIDER_ALPHA");
    publish_assertion(&mut store, "PROVIDER_BETA");
    let index = VectorIndex::new(&store);
    index
        .refresh_with(&FixtureEmbedder::new("model-a", &[1.0, 0.0]))
        .unwrap();

    assert!(index
        .search_for_provider(&[1.0, 0.0], 10, "model-b", 2)
        .unwrap()
        .is_empty());
    let candidates = index
        .search_for_provider(&[1.0, 0.0], 10, "model-a", 2)
        .unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(
        candidates[0].knowledge_id < candidates[1].knowledge_id,
        "equal scores must use knowledge id as the deterministic tie breaker: {candidates:?}"
    );
}

#[test]
fn noop_refresh_and_empty_backfill_do_not_advance_generation() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "NOOP_REFRESH");
    let index = VectorIndex::new(&store);
    let embedder = FixtureEmbedder::new("model-a", &[1.0, 0.0]);
    index.refresh_with(&embedder).unwrap();
    let before = retrieval_generation(store.connection()).unwrap();

    assert_eq!(index.refresh_with(&embedder).unwrap(), 0);
    assert_eq!(retrieval_generation(store.connection()).unwrap(), before);
    let progress = index.backfill(&embedder, 10).unwrap();
    assert_eq!(progress.embedded, 0);
    assert_eq!(progress.remaining, 0);
    assert_eq!(retrieval_generation(store.connection()).unwrap(), before);
}

#[test]
fn empty_cross_model_backfill_does_not_activate_an_empty_stage() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "EMPTY_STAGE");
    let index = VectorIndex::new(&store);
    let unit = index.collect_units().unwrap().remove(0);
    index
        .upsert_embedding(
            &unit.knowledge_id,
            &unit.revision_id,
            &[1.0, 0.0],
            &ContentHash::from_bytes(unit.text.as_bytes()),
            "model-a",
        )
        .unwrap();
    // Legacy active identity without a unit projection is an explicit fixture,
    // not a state the validated public identity API is allowed to create.
    store
        .connection()
        .execute_batch(
            "INSERT INTO canonical_search_meta(key,value) VALUES
                ('vector_model','model-a'),('vector_dim','2'),
                ('vector_state','ready'),('vector_refreshed','1');",
        )
        .unwrap();
    let rows_before = vector_rows(&store);
    let generation_before = retrieval_generation(store.connection()).unwrap();

    let progress = index
        .backfill(&FixtureEmbedder::new("model-b", &[0.0, 1.0]), 10)
        .unwrap();
    assert_eq!(progress.embedded, 0);
    assert_eq!(progress.remaining, 0);
    assert_eq!(vector_rows(&store), rows_before);
    assert_eq!(meta(&store, "vector_model").as_deref(), Some("model-a"));
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before
    );
}

#[test]
fn provider_dimension_mismatch_does_not_write_or_advance_generation() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "WRONG_PROVIDER_DIM");
    let index = VectorIndex::new(&store);
    index.rebuild_units().unwrap();
    let generation_before = retrieval_generation(store.connection()).unwrap();
    let embedder = FixtureEmbedder::new("model-a", &[1.0, 0.0]).with_reported_dim(3);

    assert!(index.backfill(&embedder, 10).is_err());
    assert!(vector_rows(&store).is_empty());
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before
    );
}

#[test]
fn public_foreign_model_upsert_is_rejected_without_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "REJECT_FOREIGN_UPSERT");
    let index = VectorIndex::new(&store);
    index
        .refresh_with(&FixtureEmbedder::new("model-a", &[1.0, 0.0]))
        .unwrap();
    let unit = index.collect_units().unwrap().remove(0);
    let rows_before = vector_rows(&store);
    let generation_before = retrieval_generation(store.connection()).unwrap();

    let error = index
        .upsert_embedding(
            &unit.knowledge_id,
            &unit.revision_id,
            &[0.0, 1.0],
            &ContentHash::from_bytes(unit.text.as_bytes()),
            "model-b",
        )
        .unwrap_err();
    assert!(error.to_string().contains("active vector model"));
    assert_eq!(vector_rows(&store), rows_before);
    assert_eq!(meta(&store, "vector_model").as_deref(), Some("model-a"));
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before
    );
}

#[test]
fn public_incomplete_identity_is_rejected_without_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "REJECT_PARTIAL_IDENTITY_ALPHA");
    publish_assertion(&mut store, "REJECT_PARTIAL_IDENTITY_BETA");
    let index = VectorIndex::new(&store);
    index.rebuild_units().unwrap();
    let unit = index.collect_units().unwrap().remove(0);
    index
        .upsert_embedding(
            &unit.knowledge_id,
            &unit.revision_id,
            &[1.0, 0.0],
            &ContentHash::from_bytes(unit.text.as_bytes()),
            "model-b",
        )
        .unwrap();
    let rows_before = vector_rows(&store);
    let generation_before = retrieval_generation(store.connection()).unwrap();

    assert!(record_index_identity(&store, "model-b", 2, 1).is_err());
    assert_eq!(vector_rows(&store), rows_before);
    assert_eq!(meta(&store, "vector_model"), None);
    assert_eq!(meta(&store, "vector_state"), None);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before
    );
}

#[test]
fn query_dimension_mismatch_is_an_error_without_writes() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "QUERY_DIM_ERROR");
    let index = VectorIndex::new(&store);
    index
        .refresh_with(&FixtureEmbedder::new("model-a", &[1.0, 0.0]))
        .unwrap();
    let rows_before = vector_rows(&store);
    let generation_before = retrieval_generation(store.connection()).unwrap();

    let error = index
        .search_for_provider(&[1.0], 10, "model-a", 2)
        .unwrap_err();
    assert!(error.to_string().contains("query dimension"));
    assert_eq!(vector_rows(&store), rows_before);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before
    );
}

#[test]
fn wrong_query_dimension_negative_chain_is_not_persistent_and_recovery_recomputes() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut store, "QUERY_DIM_RECOVERY");
    let index = VectorIndex::new(&store);
    let embedder = FixtureEmbedder::new("model-a", &[1.0, 0.0]).with_wrong_first_query_dim();
    index.refresh_with(&embedder).unwrap();

    let first = SearchService::new(&mut store)
        .with_embedder(&embedder)
        .search(QuerySpec::for_text("ZXQUNMATCHEDSEMANTIC", 10))
        .unwrap();
    assert_eq!(embedder.query_calls(), 1);
    assert!(first.slice.items.is_empty());
    let chains: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM canonical_search_chain", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(chains, 0, "degraded query must not persist a healthy chain");

    let recovered = SearchService::new(&mut store)
        .with_embedder(&embedder)
        .search(QuerySpec::for_text("ZXQUNMATCHEDSEMANTIC", 10))
        .unwrap();
    assert_eq!(embedder.query_calls(), 2);
    let item = recovered
        .slice
        .items
        .iter()
        .find(|item| item.knowledge_id == id)
        .unwrap();
    assert!(item.match_routes.iter().any(|route| route == "vector"));
}

#[test]
fn concurrent_unit_rebuild_cannot_mark_stale_staging_ready() {
    let directory = tempfile::tempdir().unwrap();
    let mut store_a = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store_a, "CONCURRENT_STAGE_ALPHA");
    publish_assertion(&mut store_a, "CONCURRENT_STAGE_BETA");
    publish_assertion(&mut store_a, "CONCURRENT_STAGE_GAMMA");
    let index_a = VectorIndex::new(&store_a);
    index_a
        .refresh_with(&FixtureEmbedder::new("model-a", &[1.0, 0.0]))
        .unwrap();
    let model_b = FixtureEmbedder::new("model-b", &[0.0, 1.0]);
    assert_eq!(index_a.backfill(&model_b, 2).unwrap().embedded, 2);
    let removed: String = store_a
        .connection()
        .query_row(
            "SELECT knowledge_id FROM temp.canonical_search_vector_staging
             ORDER BY knowledge_id LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();

    let store_b = Store::open(directory.path()).unwrap();
    store_b
        .connection()
        .execute(
            "UPDATE knowledge_object SET state='retracted' WHERE knowledge_id=?1",
            [&removed],
        )
        .unwrap();
    VectorIndex::new(&store_b).rebuild_units().unwrap();
    assert_eq!(meta(&store_a, "vector_model").as_deref(), Some("model-a"));
    let stale_staged: i64 = store_a
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM temp.canonical_search_vector_staging s
             LEFT JOIN canonical_vector_unit u USING(knowledge_id)
             WHERE u.knowledge_id IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        stale_staged, 1,
        "test premise: A retains an extra staged row"
    );
    let generation_before = retrieval_generation(store_a.connection()).unwrap();

    index_a.refresh_with(&model_b).unwrap();
    let rows = vector_rows(&store_a);
    assert_eq!(meta(&store_a, "vector_model").as_deref(), Some("model-b"));
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.model == "model-b"));
    assert!(rows.iter().all(|row| row.knowledge_id != removed));
    assert_eq!(
        retrieval_generation(store_a.connection()).unwrap(),
        generation_before + 1
    );
}

#[test]
fn non_finite_document_embeddings_are_rejected_by_all_public_writers() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_assertion(&mut store, "NON_FINITE_DOCUMENT");
    let index = VectorIndex::new(&store);
    index.rebuild_units().unwrap();
    let generation_before = retrieval_generation(store.connection()).unwrap();
    for value in [f32::NAN, f32::INFINITY] {
        let embedder = FixtureEmbedder::new("model-a", &[value, 0.0]);
        assert!(index.backfill(&embedder, 10).is_err());
        assert!(vector_rows(&store).is_empty());
        assert_eq!(
            retrieval_generation(store.connection()).unwrap(),
            generation_before
        );
    }

    let unit = index.collect_units().unwrap().remove(0);
    assert!(index
        .upsert_embedding(
            &unit.knowledge_id,
            &unit.revision_id,
            &[f32::NEG_INFINITY, 0.0],
            &ContentHash::from_bytes(unit.text.as_bytes()),
            "model-a",
        )
        .is_err());
    assert!(vector_rows(&store).is_empty());
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before
    );
}

#[test]
fn non_finite_query_embedding_is_not_cached_as_healthy_negative() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut store, "NON_FINITE_QUERY");
    let index = VectorIndex::new(&store);
    let embedder = FixtureEmbedder::new("model-a", &[1.0, 0.0]).with_non_finite_first_query();
    index.refresh_with(&embedder).unwrap();

    let first = SearchService::new(&mut store)
        .with_embedder(&embedder)
        .search(QuerySpec::for_text("ZXQUNMATCHEDSEMANTIC", 10))
        .unwrap();
    assert!(first.slice.items.is_empty());
    let chains: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM canonical_search_chain", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(chains, 0);

    let recovered = SearchService::new(&mut store)
        .with_embedder(&embedder)
        .search(QuerySpec::for_text("ZXQUNMATCHEDSEMANTIC", 10))
        .unwrap();
    assert_eq!(embedder.query_calls(), 2);
    assert!(recovered
        .slice
        .items
        .iter()
        .find(|item| item.knowledge_id == id)
        .unwrap()
        .match_routes
        .iter()
        .any(|route| route == "vector"));
}

#[test]
fn active_blob_with_trailing_bytes_is_rejected_without_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut store, "CORRUPT_ACTIVE_BLOB");
    let index = VectorIndex::new(&store);
    index
        .refresh_with(&FixtureEmbedder::new("model-a", &[1.0, 0.0]))
        .unwrap();
    let mut corrupted = vector_rows(&store).remove(0).embedding;
    corrupted.extend_from_slice(&[1, 2, 3]);
    store
        .connection()
        .execute(
            "UPDATE canonical_search_vector SET embedding=?2 WHERE knowledge_id=?1",
            rusqlite::params![id.as_str(), corrupted],
        )
        .unwrap();
    let rows_before = vector_rows(&store);
    let generation_before = retrieval_generation(store.connection()).unwrap();

    let error = index
        .search_for_provider(&[1.0, 0.0], 10, "model-a", 2)
        .unwrap_err();
    assert!(error.to_string().contains("blob length"));
    assert!(record_index_identity(&store, "model-a", 2, 1).is_err());
    assert_eq!(vector_rows(&store), rows_before);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation_before
    );
}

#[test]
fn identity_and_stale_noops_do_not_use_refresh_count_as_generation() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let initial = retrieval_generation(store.connection()).unwrap();
    record_index_identity(&store, "model-a", 2, 0).unwrap();
    let ready = retrieval_generation(store.connection()).unwrap();
    assert_eq!(ready, initial + 1);

    record_index_identity(&store, "model-a", 2, 999).unwrap();
    assert_eq!(retrieval_generation(store.connection()).unwrap(), ready);
    assert_eq!(meta(&store, "vector_refreshed").as_deref(), Some("999"));

    gswiki_engine::mark_stale(&store).unwrap();
    let stale = retrieval_generation(store.connection()).unwrap();
    assert_eq!(stale, ready + 1);
    gswiki_engine::mark_stale(&store).unwrap();
    assert_eq!(retrieval_generation(store.connection()).unwrap(), stale);
}
