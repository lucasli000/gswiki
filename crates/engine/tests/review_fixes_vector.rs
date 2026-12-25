//! Regression tests for review findings #2 and #3:
//! same-model backfill must restore `vector_state='ready'` once active coverage is complete,
//! and staged activation must agree with unit liveness instead of rolling back forever.
#![allow(clippy::unwrap_used)]

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, ContentHash, KnowledgeId, RevisionId,
    ValidInterval,
};
use gswiki_engine::{
    model::Embedder, retrieval_generation, vector::VectorIndex, CanonicalEngine, CommandControl,
    Store,
};

struct FixtureEmbedder {
    model: String,
    vector: Vec<f32>,
}

impl FixtureEmbedder {
    fn new(model: &str, vector: &[f32]) -> Self {
        Self {
            model: model.into(),
            vector: vector.to_vec(),
        }
    }
}

impl Embedder for FixtureEmbedder {
    fn embed(&self, texts: &[String]) -> gswiki_engine::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|_| self.vector.clone()).collect())
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.vector.len()
    }

    fn embed_one(&self, _text: &str) -> gswiki_engine::Result<Vec<f32>> {
        Ok(self.vector.clone())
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
                    "{marker} vector review fixture with enough prose for semantic indexing."
                )),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("review-vector", "publish assertion", id.as_str()),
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
                    "{marker} revised claim text with enough prose for semantic indexing."
                )),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            Some(expected),
            CommandControl::new("review-vector", "revise assertion", marker),
        )
        .unwrap();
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

fn run_backfill_until_done(
    index: &VectorIndex<'_>,
    embedder: &dyn Embedder,
    chunk: usize,
) -> Vec<u64> {
    let mut remaining_seen = Vec::new();
    for _ in 0..20 {
        let progress = index.backfill(embedder, chunk).unwrap();
        remaining_seen.push(progress.remaining);
        if progress.remaining == 0 {
            return remaining_seen;
        }
    }
    panic!("backfill did not converge to remaining==0: {remaining_seen:?}");
}

#[test]
fn same_model_clear_and_stale_backfill_restores_ready_and_search() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let target = publish_assertion(&mut store, "CLEAR_RESTORE_TARGET");
    let _other = publish_assertion(&mut store, "CLEAR_RESTORE_OTHER");
    let embedder = FixtureEmbedder::new("shared-model", &[1.0, 0.0]);
    let index = VectorIndex::new(&store);
    index.refresh_with(&embedder).unwrap();
    assert_eq!(meta(&store, "vector_state").as_deref(), Some("ready"));

    // Same sequence as HTTP clear_vectors: wipe active rows, keep model/dim, mark stale.
    store
        .connection()
        .execute("DELETE FROM canonical_search_vector", [])
        .unwrap();
    gswiki_engine::vector::mark_stale(&store).unwrap();
    assert_eq!(
        meta(&store, "vector_model").as_deref(),
        Some("shared-model")
    );
    assert_eq!(meta(&store, "vector_state").as_deref(), Some("stale"));

    let first = index.backfill(&embedder, 1).unwrap();
    assert_eq!(first.embedded, 1);
    assert_eq!(first.remaining, 1);
    assert_eq!(
        meta(&store, "vector_state").as_deref(),
        Some("stale"),
        "partial same-model coverage must not be marked ready early"
    );

    run_backfill_until_done(&index, &embedder, 1);
    assert_eq!(
        meta(&store, "vector_model").as_deref(),
        Some("shared-model")
    );
    assert_eq!(meta(&store, "vector_dim").as_deref(), Some("2"));
    assert_eq!(meta(&store, "vector_state").as_deref(), Some("ready"));

    let candidates = index.search(&[1.0, 0.0], 10).unwrap();
    assert!(
        candidates
            .iter()
            .any(|candidate| candidate.knowledge_id == target),
        "semantic vector search must hit target after recovery: {candidates:?}"
    );
    assert!(
        gswiki_engine::vector::state(&store, Some(("shared-model".into(), 2)))
            .unwrap()
            .usable
    );
}

#[test]
fn non_staging_backfill_without_model_meta_writes_identity_when_complete() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let id = publish_assertion(&mut store, "MISSING_MODEL_META");
    let embedder = FixtureEmbedder::new("fresh-model", &[0.0, 1.0]);
    let index = VectorIndex::new(&store);
    index.rebuild_units().unwrap();
    assert_eq!(meta(&store, "vector_model"), None);
    assert_eq!(meta(&store, "vector_dim"), None);

    let progress = index.backfill(&embedder, 10).unwrap();
    assert_eq!(progress.embedded, 1);
    assert_eq!(progress.remaining, 0);
    assert_eq!(meta(&store, "vector_model").as_deref(), Some("fresh-model"));
    assert_eq!(meta(&store, "vector_dim").as_deref(), Some("2"));
    assert_eq!(meta(&store, "vector_state").as_deref(), Some("ready"));
    assert!(index
        .search_for_provider(&[0.0, 1.0], 10, "fresh-model", 2)
        .unwrap()
        .iter()
        .any(|candidate| candidate.knowledge_id == id));

    // Second call is a pure no-op and must not advance G again.
    let generation = retrieval_generation(store.connection()).unwrap();
    let noop = index.backfill(&embedder, 10).unwrap();
    assert_eq!(noop.embedded, 0);
    assert_eq!(noop.remaining, 0);
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation,
        "already-ready no-op backfill must not advance retrieval generation"
    );
}

#[test]
fn non_staging_backfill_with_stale_state_and_full_vectors_restores_ready() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let _id = publish_assertion(&mut store, "MISSING_STATE_META");
    let embedder = FixtureEmbedder::new("state-model", &[1.0, 0.0]);
    let index = VectorIndex::new(&store);
    index.refresh_with(&embedder).unwrap();

    store
        .connection()
        .execute(
            "DELETE FROM canonical_search_meta WHERE key='vector_state'",
            [],
        )
        .unwrap();
    assert_eq!(meta(&store, "vector_state"), None);
    let generation = retrieval_generation(store.connection()).unwrap();

    let progress = index.backfill(&embedder, 10).unwrap();
    assert_eq!(progress.embedded, 0);
    assert_eq!(progress.remaining, 0);
    assert_eq!(meta(&store, "vector_state").as_deref(), Some("ready"));
    assert_eq!(
        retrieval_generation(store.connection()).unwrap(),
        generation + 1,
        "restoring stale/missing ready identity must advance G once"
    );
}

#[test]
fn staging_backfill_converges_after_publish_and_merge_without_rebuild() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let revised = publish_assertion(&mut store, "STAGE_REVISE_ME");
    let merged_away = publish_assertion(&mut store, "STAGE_MERGE_ME");
    let survivor = publish_assertion(&mut store, "STAGE_SURVIVOR");
    let _untouched = publish_assertion(&mut store, "STAGE_UNTOUCHED");
    let model_a = FixtureEmbedder::new("model-a", &[1.0, 0.0]);
    let model_b = FixtureEmbedder::new("model-b", &[0.0, 1.0]);
    VectorIndex::new(&store).refresh_with(&model_a).unwrap();
    VectorIndex::new(&store).rebuild_units().unwrap();

    let staged = VectorIndex::new(&store).backfill(&model_b, 1).unwrap();
    assert_eq!(staged.embedded, 1);
    assert!(staged.remaining > 0);

    // Between two rebuild_units calls: advance one head revision and merge away another object.
    revise_assertion(&mut store, &revised, "STAGE_REVISED_HEAD");
    let merged_head = head_revision(&store, &merged_away);
    let mut merge_control =
        CommandControl::new("review-vector", "merge duplicate assertion", "merge-away-1");
    merge_control.confirmed_same_meaning = true;
    CanonicalEngine::new(&mut store)
        .merge(
            survivor.clone(),
            merged_away.clone(),
            merged_head,
            merge_control,
        )
        .unwrap();

    // Old unit rows still reference pre-publish revision / merged object.
    let stale_units: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_vector_unit u
             LEFT JOIN knowledge_object ko ON ko.knowledge_id=u.knowledge_id
             WHERE ko.state<>'active' OR ko.head_revision<>u.revision_id",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        stale_units, 2,
        "premise: two unit rows are no longer active head"
    );

    run_backfill_until_done(&VectorIndex::new(&store), &model_b, 2);

    assert_eq!(meta(&store, "vector_model").as_deref(), Some("model-b"));
    assert_eq!(meta(&store, "vector_state").as_deref(), Some("ready"));
    let mismatched_active: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_search_vector v
             JOIN knowledge_object ko ON ko.knowledge_id=v.knowledge_id
             WHERE ko.state<>'active' OR ko.head_revision<>v.revision_id",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        mismatched_active, 0,
        "activated active vectors must only reference current active head revisions"
    );
    let active_count: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM canonical_search_vector", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(
        active_count > 0,
        "active vector generation must not be empty"
    );
    assert!(!store
        .connection()
        .prepare("SELECT 1 FROM canonical_search_vector WHERE knowledge_id=?1")
        .unwrap()
        .exists([merged_away.as_str()])
        .unwrap());

    let candidates = VectorIndex::new(&store).search(&[0.0, 1.0], 10).unwrap();
    assert!(
        !candidates.is_empty(),
        "vector search must work after activation"
    );
    assert!(candidates.iter().all(|candidate| {
        candidate.knowledge_id != merged_away
            && candidate.revision_id == head_revision(&store, &candidate.knowledge_id)
    }));
}

#[test]
fn staging_activation_rejects_fully_outdated_unit_table() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let alpha = publish_assertion(&mut store, "ALL_STALE_ALPHA");
    let beta = publish_assertion(&mut store, "ALL_STALE_BETA");
    let model_a = FixtureEmbedder::new("model-a", &[1.0, 0.0]);
    let model_b = FixtureEmbedder::new("model-b", &[0.0, 1.0]);
    VectorIndex::new(&store).refresh_with(&model_a).unwrap();
    let active_before: Vec<(String, String)> = store
        .connection()
        .prepare(
            "SELECT knowledge_id,revision_id FROM canonical_search_vector ORDER BY knowledge_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();

    assert_eq!(
        VectorIndex::new(&store)
            .backfill(&model_b, 1)
            .unwrap()
            .embedded,
        1
    );
    revise_assertion(&mut store, &alpha, "ALL_STALE_ALPHA_REVISED");
    revise_assertion(&mut store, &beta, "ALL_STALE_BETA_REVISED");
    let total_units: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM canonical_vector_unit", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(total_units, 2, "unit table itself remains non-empty");

    let error = VectorIndex::new(&store).backfill(&model_b, 10).unwrap_err();
    assert!(
        error.to_string().contains("rebuild_units"),
        "expected explicit rebuild_units error, got: {error}"
    );
    assert_eq!(meta(&store, "vector_model").as_deref(), Some("model-a"));
    assert_eq!(meta(&store, "vector_state").as_deref(), Some("ready"));
    let active_after: Vec<(String, String)> = store
        .connection()
        .prepare(
            "SELECT knowledge_id,revision_id FROM canonical_search_vector ORDER BY knowledge_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        active_after, active_before,
        "failed activation must not publish an empty fake-ready set"
    );
}

#[test]
fn non_staging_backfill_with_only_stale_units_does_not_mark_fake_ready() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let alpha = publish_assertion(&mut store, "NON_STAGE_STALE_ALPHA");
    let embedder = FixtureEmbedder::new("model-a", &[1.0, 0.0]);
    VectorIndex::new(&store).rebuild_units().unwrap();
    // Insert a vector for the unit, then advance the object's head so the unit row is stale.
    let unit = VectorIndex::new(&store).collect_units().unwrap().remove(0);
    VectorIndex::new(&store)
        .upsert_embedding(
            &unit.knowledge_id,
            &unit.revision_id,
            &[1.0, 0.0],
            &ContentHash::from_bytes(unit.text.as_bytes()),
            "model-a",
        )
        .unwrap();
    revise_assertion(&mut store, &alpha, "NON_STAGE_STALE_ALPHA_REVISED");
    // Pin matching model/dim meta so requires_staging selects the non-staging path.
    store
        .connection()
        .execute_batch(
            "INSERT INTO canonical_search_meta(key,value) VALUES
                ('vector_model','model-a'),('vector_dim','2')
             ON CONFLICT(key) DO UPDATE SET value=excluded.value;",
        )
        .unwrap();

    let error = VectorIndex::new(&store)
        .backfill(&embedder, 10)
        .unwrap_err();
    assert!(
        error.to_string().contains("rebuild_units"),
        "expected rebuild_units error for stale unit subset, got: {error}"
    );
    assert_ne!(meta(&store, "vector_state").as_deref(), Some("ready"));
}
