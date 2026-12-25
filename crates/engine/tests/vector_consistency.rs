//! RED contract tests for vector-generation invalidation and fresh-generation search.
//! Each test uses a temporary real SQLite store and only existing public engine APIs;
//! direct SQL is limited to explicit corruption and generation-state fixtures.
//! C3 gap: atomic staging-publication faults are not injectable through the current API;
//! the live-upsert cases below are mixed-model pollution fixtures, not crash simulations.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, ContentHash, KnowledgeId, QuerySpec,
    RevisionId, ValidInterval,
};
use gswiki_engine::{
    model::Embedder, vector::VectorIndex, CandidateArtifactManifest, CandidateBatch,
    CanonicalEngine, CommandControl, EngineError, MemoryScope, SearchOutcome, SearchService, Store,
};

const CHILD_ROOT: &str = "GSWIKI_VECTOR_CONSISTENCY_ROOT";
const CHILD_MODE: &str = "GSWIKI_VECTOR_CONSISTENCY_MODE";
const QUERY: &str = "UNMATCHED_SEMANTIC_QUERY_TOKEN";

struct ControlledEmbedder {
    model: String,
    query_vector: Vec<f32>,
    default_vector: Vec<f32>,
    document_vectors: HashMap<String, Vec<f32>>,
    fail_queries: AtomicBool,
    query_calls: AtomicUsize,
}

impl ControlledEmbedder {
    fn new(model: &str, query_vector: Vec<f32>, default_vector: Vec<f32>) -> Self {
        Self {
            model: model.into(),
            query_vector,
            default_vector,
            document_vectors: HashMap::new(),
            fail_queries: AtomicBool::new(false),
            query_calls: AtomicUsize::new(0),
        }
    }

    fn with_document(mut self, marker: &str, vector: Vec<f32>) -> Self {
        self.document_vectors.insert(marker.into(), vector);
        self
    }

    fn set_query_failure(&self, fail: bool) {
        self.fail_queries.store(fail, Ordering::SeqCst);
    }

    fn query_calls(&self) -> usize {
        self.query_calls.load(Ordering::SeqCst)
    }
}

impl Embedder for ControlledEmbedder {
    fn embed(&self, texts: &[String]) -> gswiki_engine::Result<Vec<Vec<f32>>> {
        Ok(texts
            .iter()
            .map(|text| {
                self.document_vectors
                    .iter()
                    .find(|(marker, _)| text.contains(marker.as_str()))
                    .map(|(_, vector)| vector.clone())
                    .unwrap_or_else(|| self.default_vector.clone())
            })
            .collect())
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.query_vector.len()
    }

    fn embed_one(&self, _text: &str) -> gswiki_engine::Result<Vec<f32>> {
        self.query_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_queries.load(Ordering::SeqCst) {
            return Err(EngineError::InvalidState(
                "controlled embedder query failure".into(),
            ));
        }
        Ok(self.query_vector.clone())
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
                    "{marker} semantic vector fixture with enough prose and no lexical query token."
                )),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("vector-consistency", "publish assertion", id.as_str()),
        )
        .unwrap();
    id
}

fn revise_assertion(store: &mut Store, id: &KnowledgeId, marker: &str) {
    let expected = head_revision(store, id);
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some(format!(
                    "{marker} revised semantic fixture with different current head content."
                )),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            Some(expected),
            CommandControl::new("vector-consistency", "revise assertion", marker),
        )
        .unwrap();
}

fn publish_concept(store: &mut Store, name: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: format!("{name} has enough summary prose for vector indexing."),
            },
            None,
            CommandControl::new("vector-consistency", "publish concept", id.as_str()),
        )
        .unwrap();
    id
}

fn head_revision(store: &Store, id: &KnowledgeId) -> RevisionId {
    let revision: String = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    RevisionId::from_value(revision).unwrap()
}

fn search(store: &mut Store, embedder: &dyn Embedder, text: &str, limit: u32) -> SearchOutcome {
    SearchService::new(store)
        .with_embedder(embedder)
        .search(QuerySpec::for_text(text, limit))
        .unwrap()
}

fn search_spec(
    store: &mut Store,
    embedder: &dyn Embedder,
    scope: Option<MemoryScope>,
    spec: QuerySpec,
) -> SearchOutcome {
    let service = SearchService::new(store).with_embedder(embedder);
    let mut service = match scope {
        Some(scope) => service.with_memory_scope(scope).unwrap(),
        None => service,
    };
    service.search(spec).unwrap()
}

fn vector_candidate_ids(store: &Store, outcome: &SearchOutcome) -> Vec<String> {
    let artifacts = store.artifact_store().unwrap();
    let manifest: CandidateArtifactManifest =
        serde_json::from_slice(&artifacts.get(&outcome.candidate_root).unwrap()).unwrap();
    let mut ids = Vec::new();
    for chunk in manifest.chunks {
        let batch = CandidateBatch::decode(&artifacts.get(&chunk).unwrap()).unwrap();
        ids.extend(
            batch
                .records
                .into_iter()
                .filter(|record| record.route == "vector")
                .map(|record| record.knowledge_id.as_str().to_owned()),
        );
    }
    ids
}

fn vector_candidate_models(store: &Store, outcome: &SearchOutcome) -> Vec<String> {
    vector_candidate_ids(store, outcome)
        .into_iter()
        .map(|id| {
            store
                .connection()
                .query_row(
                    "SELECT model FROM canonical_search_vector WHERE knowledge_id=?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        })
        .collect()
}

fn assert_vector_hit(store: &Store, outcome: &SearchOutcome, id: &KnowledgeId) {
    assert!(
        vector_candidate_ids(store, outcome).contains(&id.as_str().to_owned()),
        "expected an actual vector CandidateRecord for {id:?}"
    );
    let item = outcome
        .slice
        .items
        .iter()
        .find(|item| item.knowledge_id == *id)
        .unwrap_or_else(|| panic!("vector candidate {id:?} missing from result slice"));
    assert!(
        item.match_routes.iter().any(|route| route == "vector"),
        "fused item must retain its vector route: {item:?}"
    );
}

fn reembed_all(store: &Store, embedder: &dyn Embedder) {
    let index = VectorIndex::new(store);
    let active_model: Option<String> = store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key='vector_model'",
            [],
            |row| row.get(0),
        )
        .ok();
    if active_model
        .as_deref()
        .is_some_and(|active_model| active_model != embedder.model())
    {
        index.refresh_with(embedder).unwrap();
        return;
    }
    // Same-model force reembedding intentionally uses the compatible low-level
    // active writer; cross-model changes above must build a complete stage.
    index.rebuild_units().unwrap();
    let units = index.collect_units().unwrap();
    let texts: Vec<String> = units.iter().map(|unit| unit.text.clone()).collect();
    let embeddings = embedder.embed(&texts).unwrap();
    assert_eq!(units.len(), embeddings.len());
    for (unit, embedding) in units.iter().zip(embeddings) {
        index
            .upsert_embedding(
                &unit.knowledge_id,
                &unit.revision_id,
                &embedding,
                &ContentHash::from_bytes(unit.text.as_bytes()),
                embedder.model(),
            )
            .unwrap();
    }
    gswiki_engine::record_index_identity(
        store,
        embedder.model(),
        embedder.dim(),
        units.len() as u64,
    )
    .unwrap();
}

fn generation(store: &Store) -> u64 {
    let value: i64 = store
        .connection()
        .query_row(
            "SELECT COALESCE((
                 SELECT CAST(value AS INTEGER) FROM canonical_search_meta
                 WHERE key='retrieval_generation'
             ),0)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    u64::try_from(value).unwrap()
}

const ADVANCE_GENERATION_SQL: &str = "INSERT INTO canonical_search_meta(key,value)
     VALUES('retrieval_generation','1')
     ON CONFLICT(key) DO UPDATE SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT)";

fn inject_generation_advance(store: &Store) {
    // Explicit reader-fixture state injection: vector-writer invalidation is tested
    // separately, so these fresh-search cases must not depend on that writer being fixed.
    let before = generation(store);
    store
        .connection()
        .execute(ADVANCE_GENERATION_SQL, [])
        .unwrap();
    assert_eq!(generation(store), before + 1);
}

fn run_child(test_name: &str, root: &Path, mode: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD_ROOT, root)
        .env(CHILD_MODE, mode)
        .status()
        .unwrap();
    assert!(status.success(), "vector writer child failed: {status}");
}

fn child_store_and_embedder() -> (Store, ControlledEmbedder) {
    let root = std::env::var_os(CHILD_ROOT).unwrap();
    (
        Store::open(Path::new(&root)).unwrap(),
        ControlledEmbedder::new("shared-model", vec![1.0, 0.0], vec![1.0, 0.0]),
    )
}

#[test]
fn cross_process_backfill_turns_same_embedder_negative_chain_into_vector_hit() {
    const NAME: &str = "cross_process_backfill_turns_same_embedder_negative_chain_into_vector_hit";
    if std::env::var_os(CHILD_MODE).as_deref() == Some(std::ffi::OsStr::new("backfill")) {
        let (store, embedder) = child_store_and_embedder();
        let index = VectorIndex::new(&store);
        index.rebuild_units().unwrap();
        let progress = index.backfill(&embedder, 10).unwrap();
        assert_eq!(progress.embedded, 1);
        gswiki_engine::record_index_identity(&store, embedder.model(), embedder.dim(), 1).unwrap();
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let mut reader = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut reader, "CROSS_PROCESS_BACKFILL");
    let embedder = ControlledEmbedder::new("shared-model", vec![1.0, 0.0], vec![1.0, 0.0]);
    let negative = search(&mut reader, &embedder, QUERY, 10);
    assert!(vector_candidate_ids(&reader, &negative).is_empty());

    run_child(NAME, directory.path(), "backfill");

    let positive = search(&mut reader, &embedder, QUERY, 10);
    assert_vector_hit(&reader, &positive, &id);
}

#[test]
fn cross_process_refresh_turns_same_embedder_negative_chain_into_vector_hit() {
    const NAME: &str = "cross_process_refresh_turns_same_embedder_negative_chain_into_vector_hit";
    if std::env::var_os(CHILD_MODE).as_deref() == Some(std::ffi::OsStr::new("refresh")) {
        let (store, embedder) = child_store_and_embedder();
        assert_eq!(VectorIndex::new(&store).refresh_with(&embedder).unwrap(), 1);
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let mut reader = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut reader, "CROSS_PROCESS_REFRESH");
    let embedder = ControlledEmbedder::new("shared-model", vec![1.0, 0.0], vec![1.0, 0.0]);
    let negative = search(&mut reader, &embedder, QUERY, 10);
    assert!(vector_candidate_ids(&reader, &negative).is_empty());

    run_child(NAME, directory.path(), "refresh");

    let positive = search(&mut reader, &embedder, QUERY, 10);
    assert_vector_hit(&reader, &positive, &id);
}

#[test]
fn same_model_same_count_reembedding_cannot_reuse_old_positive_chain() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let alpha = publish_assertion(&mut store, "REEMBED_ALPHA");
    let beta = publish_assertion(&mut store, "REEMBED_BETA");
    let generation_a = ControlledEmbedder::new("shared-model", vec![1.0, 0.0], vec![0.0, 1.0])
        .with_document("REEMBED_ALPHA", vec![1.0, 0.0])
        .with_document("REEMBED_BETA", vec![0.0, 1.0]);
    reembed_all(&store, &generation_a);
    let before = search(&mut store, &generation_a, QUERY, 10);
    assert_vector_hit(&store, &before, &alpha);
    assert!(!vector_candidate_ids(&store, &before).contains(&beta.as_str().to_owned()));

    let generation_b = ControlledEmbedder::new("shared-model", vec![1.0, 0.0], vec![0.0, 1.0])
        .with_document("REEMBED_ALPHA", vec![0.0, 1.0])
        .with_document("REEMBED_BETA", vec![1.0, 0.0]);
    reembed_all(&store, &generation_b);
    assert_eq!(
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM canonical_search_vector", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        2,
        "premise: reembedding changed contents, not vector count"
    );

    let after = search(&mut store, &generation_b, QUERY, 10);
    assert_vector_hit(&store, &after, &beta);
    assert!(
        !vector_candidate_ids(&store, &after).contains(&alpha.as_str().to_owned()),
        "old positive vector chain must not survive changed embeddings"
    );
}

#[test]
fn activating_another_embedder_cannot_search_mixed_model_rows() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let _first = publish_assertion(&mut store, "ACTIVATE_FIRST");
    let _second = publish_assertion(&mut store, "ACTIVATE_SECOND");
    let model_a = ControlledEmbedder::new("model-a", vec![1.0, 0.0], vec![1.0, 0.0]);
    let model_b = ControlledEmbedder::new("model-b", vec![1.0, 0.0], vec![1.0, 0.0]);
    reembed_all(&store, &model_a);

    reembed_all(&store, &model_b);

    let outcome = search(&mut store, &model_b, QUERY, 10);
    let models = vector_candidate_models(&store, &outcome);
    assert!(
        models.iter().any(|model| model == "model-b"),
        "premise: the active model-b candidate set must be non-empty: {models:?}"
    );
    assert!(
        models.iter().all(|model| model == "model-b"),
        "activating model-b must not expose old model-a vectors: {models:?}"
    );
}

#[test]
fn stale_revision_vector_does_not_match_current_head() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut store, "STALE_REVISION_BEFORE");
    let embedder = ControlledEmbedder::new("model-a", vec![1.0, 0.0], vec![1.0, 0.0]);
    reembed_all(&store, &embedder);
    revise_assertion(&mut store, &id, "STALE_REVISION_AFTER");
    VectorIndex::new(&store).rebuild_units().unwrap();
    let current = head_revision(&store, &id);

    let candidates = VectorIndex::new(&store).search(&[1.0, 0.0], 10).unwrap();
    assert!(
        candidates
            .iter()
            .all(|candidate| candidate.knowledge_id != id || candidate.revision_id == current),
        "stale vector revision must not match current head {current:?}: {candidates:?}"
    );
}

#[test]
fn stale_content_hash_vector_does_not_match_current_unit() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut store, "STALE_CONTENT_HASH");
    let embedder = ControlledEmbedder::new("model-a", vec![1.0, 0.0], vec![1.0, 0.0]);
    reembed_all(&store, &embedder);
    let revision = head_revision(&store, &id);
    VectorIndex::new(&store)
        .upsert_embedding(
            &id,
            &revision,
            &[1.0, 0.0],
            &ContentHash::from_bytes(b"stale-content"),
            "model-a",
        )
        .unwrap();
    let (vector_hash, unit_hash): (String, String) = store
        .connection()
        .query_row(
            "SELECT v.content_hash,u.content_hash FROM canonical_search_vector v
             JOIN canonical_vector_unit u USING(knowledge_id) WHERE v.knowledge_id=?1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_ne!(vector_hash, unit_hash, "premise: stale content hash");

    let candidates = VectorIndex::new(&store).search(&[1.0, 0.0], 10).unwrap();
    assert!(
        candidates
            .iter()
            .all(|candidate| candidate.knowledge_id != id),
        "vector whose content_hash differs from current unit must not match: {candidates:?}"
    );
}

#[test]
fn embedder_failure_negative_chain_is_not_persistent_and_recovery_recomputes() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut store, "FLAKY_EMBEDDER");
    let embedder = ControlledEmbedder::new("model-a", vec![1.0, 0.0], vec![1.0, 0.0]);
    reembed_all(&store, &embedder);

    embedder.set_query_failure(true);
    let failed = search(&mut store, &embedder, QUERY, 10);
    assert!(vector_candidate_ids(&store, &failed).is_empty());
    assert_eq!(embedder.query_calls(), 1);
    embedder.set_query_failure(false);

    let recovered = search(&mut store, &embedder, QUERY, 10);
    assert_eq!(
        embedder.query_calls(),
        2,
        "recovery must retry the provider instead of replaying a healthy negative chain"
    );
    assert_vector_hit(&store, &recovered, &id);
}

#[test]
fn explicit_clear_and_generation_advance_invalidates_old_positive_chain() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let _id = publish_assertion(&mut store, "CLEAR_VECTORS");
    let embedder = ControlledEmbedder::new("model-a", vec![1.0, 0.0], vec![1.0, 0.0]);
    reembed_all(&store, &embedder);
    let positive = search(&mut store, &embedder, QUERY, 10);
    assert!(!vector_candidate_ids(&store, &positive).is_empty());

    // No public vector-clear lifecycle API exists. Inject the complete state change:
    // deleting vectors without advancing G in the same transaction would be an invalid fixture.
    let before = generation(&store);
    let transaction = store.connection().unchecked_transaction().unwrap();
    transaction
        .execute("DELETE FROM canonical_search_vector", [])
        .unwrap();
    transaction.execute(ADVANCE_GENERATION_SQL, []).unwrap();
    transaction.commit().unwrap();
    assert_eq!(generation(&store), before + 1);
    let cleared = search(&mut store, &embedder, QUERY, 10);
    assert!(
        vector_candidate_ids(&store, &cleared).is_empty(),
        "clear plus generation advance must invalidate the old positive chain"
    );
}

#[test]
fn stale_vector_lifecycle_invalidates_old_positive_chain() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let _id = publish_assertion(&mut store, "STALE_VECTORS");
    let embedder = ControlledEmbedder::new("model-a", vec![1.0, 0.0], vec![1.0, 0.0]);
    reembed_all(&store, &embedder);
    let positive = search(&mut store, &embedder, QUERY, 10);
    assert!(!vector_candidate_ids(&store, &positive).is_empty());

    gswiki_engine::mark_stale(&store).unwrap();
    let stale = search(&mut store, &embedder, QUERY, 10);
    assert!(
        vector_candidate_ids(&store, &stale).is_empty(),
        "stale lifecycle must invalidate the old positive chain"
    );
    assert!(
        !gswiki_engine::state(&store, Some(("model-a".into(), 2)))
            .unwrap()
            .usable,
        "stale lifecycle must disable semantic retrieval even without a chain hit"
    );
}

#[test]
fn persistent_mixed_model_rows_cannot_pollute_active_generation() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let first = publish_assertion(&mut store, "POLLUTION_FIRST");
    let _second = publish_assertion(&mut store, "POLLUTION_SECOND");
    let model_a = ControlledEmbedder::new("model-a", vec![1.0, 0.0], vec![1.0, 0.0]);
    reembed_all(&store, &model_a);

    // Direct SQL deliberately corrupts one active row. The public writer rejects
    // this operation; this fixture verifies readers still contain legacy damage.
    store
        .connection()
        .execute(
            "UPDATE canonical_search_vector SET model='model-b' WHERE knowledge_id=?1",
            [first.as_str()],
        )
        .unwrap();
    drop(store);
    let mut reopened = Store::open(directory.path()).unwrap();

    let outcome = search(&mut reopened, &model_a, QUERY, 10);
    let models = vector_candidate_models(&reopened, &outcome);
    assert!(
        models.iter().any(|model| model == "model-a"),
        "premise: the active model-a candidate set must be non-empty: {models:?}"
    );
    assert!(
        models.iter().all(|model| model == "model-a"),
        "mixed model-b pollution must not enter active model-a results: {models:?}"
    );
}

fn fresh_search_after_vector_refresh_and_generation_advance(scope: Option<MemoryScope>) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    publish_concept(&mut store, "Pagination Alpha");
    publish_concept(&mut store, "Pagination Beta");
    publish_concept(&mut store, "Pagination Gamma");
    let embedder = ControlledEmbedder::new("shared-model", vec![1.0, 0.0], vec![1.0, 0.0]);
    let first = search_spec(
        &mut store,
        &embedder,
        scope.clone(),
        QuerySpec::for_text("Pagination", 1),
    );
    VectorIndex::new(&store).refresh_with(&embedder).unwrap();
    inject_generation_advance(&store);
    drop(store);
    let mut reopened = Store::open(directory.path()).unwrap();
    let fresh = search_spec(
        &mut reopened,
        &embedder,
        scope,
        QuerySpec::for_text("Pagination", 1),
    );
    assert_ne!(
        fresh.decision_id, first.decision_id,
        "fresh search must use the advanced retrieval generation"
    );
    assert_eq!(fresh.cache, "new_index");
    assert!(
        !vector_candidate_ids(&reopened, &fresh).is_empty(),
        "the fresh generation must observe refreshed vectors"
    );
}

#[test]
fn fresh_generation_changes_unscoped_decision_after_vector_refresh() {
    fresh_search_after_vector_refresh_and_generation_advance(None);
}

#[test]
fn fresh_generation_changes_global_scope_decision_after_vector_refresh() {
    fresh_search_after_vector_refresh_and_generation_advance(Some(MemoryScope::global()));
}
