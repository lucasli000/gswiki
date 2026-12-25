#![allow(clippy::unwrap_used, clippy::expect_used)]

use gswiki_domain::{
    ArtifactRef, CanonicalPayload, ContentHash, DecisionId, KnowledgeId, OperationId, QuerySpec,
    RevisionId,
};
use gswiki_engine::{
    append_memory_event, maintenance, rank_state_epoch, record_access, record_applied,
    record_exposed, record_opened, restore_review, retire_review, review_memory_with_meta,
    review_memory_with_meta_outcome, CanonicalEngine, CommandControl, FusedCandidate,
    MemoryAccessEvent, MemoryEventKind, MemoryEventWrite, MemoryScope, MemoryService,
    NewMemoryEvent, ReviewMemoryMeta, ReviewProjectionStatus, SearchOutcome, SearchService, Store,
};
use rusqlite::params;
use serde_json::json;
use std::sync::{Arc, Barrier};
use tempfile::tempdir;

const T1: &str = "2026-01-01T00:00:00Z";
const T2: &str = "2026-01-02T00:00:00+08:00";
const T3: &str = "2026-01-03T00:00:00Z";

fn store() -> (tempfile::TempDir, Store) {
    let directory = tempdir().expect("tempdir");
    let store = Store::open(directory.path()).expect("open store");
    (directory, store)
}

fn publish(store: &mut Store, name: &str, key: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: format!("{name} synthetic memory access summary"),
            },
            None,
            CommandControl::new("memory-access-test", "publish fixture", key),
        )
        .expect("publish");
    id
}

fn search(store: &mut Store, text: &str, limit: u32) -> SearchOutcome {
    SearchService::new(store)
        .search(QuerySpec::for_text(text, limit))
        .expect("search")
}

fn make_scope(label: &str) -> MemoryScope {
    MemoryScope::harness(label).expect("scope")
}

fn access_event(
    event_id: &str,
    outcome: &SearchOutcome,
    item_index: usize,
    scope: &MemoryScope,
    occurred_at: Option<&str>,
    with_decision: bool,
) -> MemoryAccessEvent {
    let item = &outcome.slice.items[item_index];
    MemoryAccessEvent {
        event_id: event_id.into(),
        knowledge_id: item.knowledge_id.clone(),
        revision_id: item.revision_id.clone(),
        occurred_at: occurred_at.map(str::to_owned),
        scope: scope.clone(),
        decision_id: with_decision.then(|| outcome.decision_id.clone().expect("decision")),
    }
}

fn raw_event(
    event_id: &str,
    kind: MemoryEventKind,
    outcome: &SearchOutcome,
    scope: &MemoryScope,
) -> NewMemoryEvent {
    let item = &outcome.slice.items[0];
    NewMemoryEvent {
        event_id: event_id.into(),
        event_kind: kind,
        knowledge_id: Some(item.knowledge_id.as_str().into()),
        revision_id: Some(item.revision_id.as_str().into()),
        capture_id: None,
        occurred_at: Some(T1.into()),
        scope: scope.clone(),
        decision_id: outcome.decision_id.as_ref().map(|id| id.as_str().into()),
        payload: json!({"source": "raw-test"}),
    }
}

fn exposed_event_id(
    operation_id: &OperationId,
    scope: &MemoryScope,
    knowledge_id: &KnowledgeId,
) -> String {
    let material = serde_json::to_vec(&(
        "exposed.v1",
        operation_id.as_str(),
        scope.scope_type.as_str(),
        scope.scope_id.as_str(),
        knowledge_id.as_str(),
    ))
    .expect("exposure identity");
    format!(
        "mev_exposed_{}",
        ContentHash::from_bytes(&material).hex_suffix()
    )
}

fn legacy_request_hash(event: &NewMemoryEvent) -> String {
    let identity = serde_json::to_vec(&(
        &event.event_id,
        event.event_kind.as_str(),
        &event.knowledge_id,
        &event.revision_id,
        &event.capture_id,
        &event.occurred_at,
        event.scope.scope_type.as_str(),
        &event.scope.scope_id,
        &event.decision_id,
        &event.payload,
    ))
    .expect("legacy request identity");
    ContentHash::from_bytes(&identity).as_str().into()
}

fn normalized_time(value: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(value)
        .expect("timestamp")
        .with_timezone(&chrono::Utc)
        .to_rfc3339()
}

fn alternate_fusion(store: &Store, outcome: &SearchOutcome) -> ArtifactRef {
    let artifacts = store.artifact_store().expect("artifacts");
    let mut fused: Vec<FusedCandidate> =
        serde_json::from_slice(&artifacts.get(&outcome.fusion_root).expect("fusion"))
            .expect("json");
    fused[0].score += 0.125;
    artifacts
        .put(
            &serde_json::to_vec(&fused).expect("encode fusion"),
            "application/vnd.gswiki.fused-candidates+json",
        )
        .expect("alternate fusion")
}

fn replace_cached_chain_fusion(store: &Store, outcome: &SearchOutcome) -> ArtifactRef {
    let alternate = alternate_fusion(store, outcome);
    let mut chain: serde_json::Value = store
        .connection()
        .query_row(
            "SELECT chain_json FROM canonical_search_chain WHERE snapshot_id=?1",
            [outcome.snapshot_id.as_str()],
            |row| row.get::<_, String>(0),
        )
        .map(|json| serde_json::from_str(&json).expect("chain json"))
        .expect("cached chain");
    chain["fusion_root"] = serde_json::to_value(&alternate).expect("fusion ref json");
    store
        .connection()
        .execute(
            "UPDATE canonical_search_chain SET chain_json=?1 WHERE snapshot_id=?2",
            params![
                serde_json::to_string(&chain).expect("chain json"),
                outcome.snapshot_id.as_str()
            ],
        )
        .expect("replace cached fusion");
    alternate
}

#[test]
fn cached_search_self_heals_persistent_decision_binding() {
    let (_directory, mut store) = store();
    publish(&mut store, "Binding Alpha", "binding-a");
    let first = search(&mut store, "Binding", 1);
    assert_eq!(
        store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_recall_decision",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("binding count"),
        1
    );
    store
        .connection()
        .execute("DELETE FROM canonical_recall_decision", [])
        .expect("delete binding");

    let cached = search(&mut store, "Binding", 1);
    assert_eq!(cached.cache, "snapshot_chain");
    assert_eq!(cached.decision_id, first.decision_id);
    let (chain_json, fusion_json): (String, String) = store
        .connection()
        .query_row(
            "SELECT chain_json,fusion_root_json FROM canonical_recall_decision WHERE decision_id=?1",
            [first.decision_id.expect("decision").as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("self healed binding");
    assert!(!chain_json.is_empty());
    assert_eq!(
        serde_json::from_str::<ArtifactRef>(&fusion_json)
            .expect("fusion ref")
            .hash,
        first.fusion_root.hash
    );
}

#[test]
fn decision_cursor_and_applied_survive_chain_cache_deletion() {
    let (_directory, mut store) = store();
    publish(&mut store, "Durable Alpha", "durable-a");
    publish(&mut store, "Durable Beta", "durable-b");
    let first = search(&mut store, "Durable", 1);
    let scope = make_scope("dsh");
    assert_eq!(
        record_exposed(&store, &first, &scope, Some(T1)).expect("exposed"),
        1
    );
    store
        .connection()
        .execute("DELETE FROM canonical_search_chain", [])
        .expect("delete short lived chain");

    let applied = access_event(
        "applied-after-cache-delete",
        &first,
        0,
        &scope,
        Some(T1),
        true,
    );
    assert_eq!(
        record_applied(&store, &applied).expect("artifact backed applied"),
        MemoryEventWrite::Inserted
    );
    let mut page_query = QuerySpec::for_text("Durable", 1);
    page_query.cursor = first.slice.next_cursor.clone();
    let second = SearchService::new(&mut store)
        .search(page_query)
        .expect("decision cursor without chain cache");
    assert_eq!(second.decision_id, first.decision_id);
    assert_eq!(second.slice.items.len(), 1);
    assert_ne!(
        second.slice.items[0].knowledge_id,
        first.slice.items[0].knowledge_id
    );
}

#[test]
fn different_fusion_roots_have_independent_decision_cursors() {
    let (_directory, mut store) = store();
    publish(&mut store, "Fusion Alpha", "fusion-a");
    publish(&mut store, "Fusion Beta", "fusion-b");
    let first_a = search(&mut store, "Fusion", 1);
    replace_cached_chain_fusion(&store, &first_a);
    let first_b = search(&mut store, "Fusion", 1);
    assert_ne!(first_a.decision_id, first_b.decision_id);
    assert_ne!(first_a.fusion_root.hash, first_b.fusion_root.hash);

    store
        .connection()
        .execute("DELETE FROM canonical_search_chain", [])
        .expect("delete chain cache");
    for first in [&first_a, &first_b] {
        let mut query = QuerySpec::for_text("Fusion", 1);
        query.cursor = first.slice.next_cursor.clone();
        let second = SearchService::new(&mut store)
            .search(query)
            .expect("independent decision cursor");
        assert_eq!(second.decision_id, first.decision_id);
        assert_eq!(second.slice.items.len(), 1);
        assert_ne!(
            second.slice.items[0].knowledge_id,
            first.slice.items[0].knowledge_id
        );
    }
}

#[test]
fn damaged_decision_binding_fails_closed_without_candidate_leakage() {
    let (_directory, mut store) = store();
    let leaked = publish(&mut store, "SensitiveQueryToken Alpha", "sensitive-a");
    publish(&mut store, "SensitiveQueryToken Beta", "sensitive-b");
    let first = search(&mut store, "SensitiveQueryToken", 1);
    let (_cached, audit) = SearchService::new(&mut store)
        .search_compute(QuerySpec::for_text("SensitiveQueryToken", 1))
        .expect("cached compute");
    let conflict_operation = audit.manifest.operation_id.clone();
    let alternate = alternate_fusion(&store, &first);
    store
        .connection()
        .execute(
            "UPDATE canonical_recall_decision SET fusion_root_json=?1 WHERE decision_id=?2",
            params![
                serde_json::to_string(&alternate).expect("alternate json"),
                first.decision_id.as_ref().expect("decision").as_str()
            ],
        )
        .expect("damage binding");
    let operations_before: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM audit_operations", [], |row| {
            row.get(0)
        })
        .expect("operation count");
    let error = SearchService::persist_audit(&store, audit).expect_err("conflict must fail");
    assert!(error.to_string().contains("DecisionConflict"));
    assert!(!error.to_string().contains("SensitiveQueryToken"));
    assert!(!error.to_string().contains(leaked.as_str()));
    let operations_after: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM audit_operations", [], |row| {
            row.get(0)
        })
        .expect("operation count");
    assert_eq!(operations_after, operations_before);
    let orphan_rows: (i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM audit_operations WHERE operation_id=?1),
                    (SELECT COUNT(*) FROM audit_artifacts WHERE operation_id=?1),
                    (SELECT COUNT(*) FROM canonical_search_run WHERE operation_id=?1)",
            [conflict_operation.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("no orphan operation rows");
    assert_eq!(orphan_rows, (0, 0, 0));

    let mut query = QuerySpec::for_text("SensitiveQueryToken", 1);
    query.cursor = first.slice.next_cursor.clone();
    let cursor_error = SearchService::new(&mut store)
        .search(query)
        .expect_err("damaged cursor must fail closed");
    assert!(cursor_error.to_string().contains("DecisionConflict"));
    assert!(!cursor_error.to_string().contains(leaked.as_str()));
}

#[test]
fn decision_and_applied_survive_real_gc() {
    let (_directory, mut store) = store();
    publish(&mut store, "Gc Alpha", "gc-a");
    publish(&mut store, "Gc Beta", "gc-b");
    let first = search(&mut store, "Gc", 1);
    let scope = make_scope("dsh");
    record_exposed(&store, &first, &scope, Some(T1)).expect("exposed");
    store
        .connection()
        .execute(
            "UPDATE audit_operations SET created_at='2000-01-01T00:00:00Z',
             updated_at='2000-01-01T00:00:00Z'",
            [],
        )
        .expect("age operations");

    let dry = maintenance::gc(&mut store, 1, true).expect("dry gc");
    assert!(dry.dry_run);
    let report = maintenance::gc(&mut store, 1, false).expect("real gc");
    assert!(report.audits_deleted >= 1);
    let remaining: (i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM audit_operations),
                    (SELECT COUNT(*) FROM canonical_search_run),
                    (SELECT COUNT(*) FROM canonical_recall_decision)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("post gc rows");
    assert_eq!(remaining, (0, 0, 1));
    store
        .artifact_store()
        .expect("artifacts")
        .get(&first.fusion_root)
        .expect("decision fusion survives GC");

    let applied = access_event("applied-after-gc", &first, 0, &scope, Some(T1), true);
    assert_eq!(
        record_applied(&store, &applied).expect("applied after GC"),
        MemoryEventWrite::Inserted
    );
    let mut page_query = QuerySpec::for_text("Gc", 1);
    page_query.cursor = first.slice.next_cursor.clone();
    let second = SearchService::new(&mut store)
        .search(page_query)
        .expect("decision cursor after GC");
    assert_eq!(second.decision_id, first.decision_id);
    assert_eq!(
        record_exposed(&store, &first, &scope, Some(T1)).expect("exposure replay after GC"),
        0
    );
    assert_eq!(
        record_applied(&store, &applied).expect("applied replay after GC"),
        MemoryEventWrite::Duplicate
    );
}

#[test]
fn exposed_replay_does_not_seed_sm2_or_advance_epoch() {
    let (_directory, mut store) = store();
    publish(&mut store, "Exposure Alpha", "exposure-a");
    let outcome = search(&mut store, "Exposure", 1);
    let scope = make_scope("dsh");
    assert_eq!(rank_state_epoch(&store).expect("initial epoch"), 0);
    assert_eq!(
        record_exposed(&store, &outcome, &scope, Some(T1)).expect("first exposed"),
        1
    );
    assert_eq!(
        record_exposed(&store, &outcome, &scope, Some(T1)).expect("replayed exposed"),
        0
    );
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
    let id = &outcome.slice.items[0].knowledge_id;
    let state = MemoryService::new(&store)
        .access_state(id, &scope)
        .expect("access state")
        .expect("row");
    assert_eq!(state.exposed_count, 1);
    assert_eq!(state.opened_count, 0);
    assert_eq!(state.applied_count, 0);
    assert_eq!(
        state.last_exposed_at.as_deref(),
        Some(normalized_time(T1).as_str())
    );
    assert_eq!(state.last_opened_at, None);
    assert_eq!(state.last_applied_at, None);
    assert!(MemoryService::new(&store)
        .state(id)
        .expect("legacy sm2")
        .is_none());
    assert!(MemoryService::new(&store)
        .scoped_state(id, &scope)
        .expect("scoped sm2")
        .is_none());
}

#[test]
fn exposed_requires_the_exact_operation_slice_and_fusion() {
    let (_directory, mut store) = store();
    publish(&mut store, "Slice Alpha", "slice-a");
    publish(&mut store, "Slice Beta", "slice-b");
    let first = search(&mut store, "Slice", 1);
    let mut page_query = QuerySpec::for_text("Slice", 1);
    page_query.cursor = first.slice.next_cursor.clone();
    let second = SearchService::new(&mut store)
        .search(page_query)
        .expect("second page");
    assert_eq!(first.decision_id, second.decision_id);
    let scope = make_scope("dsh");

    let mut wrong_page = first.clone();
    wrong_page.slice.items = second.slice.items.clone();
    assert!(record_exposed(&store, &wrong_page, &scope, Some(T1)).is_err());

    let second_item = &second.slice.items[0];
    let raw = NewMemoryEvent {
        event_id: exposed_event_id(&first.operation_id, &scope, &second_item.knowledge_id),
        event_kind: MemoryEventKind::Exposed,
        knowledge_id: Some(second_item.knowledge_id.as_str().into()),
        revision_id: Some(second_item.revision_id.as_str().into()),
        capture_id: None,
        occurred_at: Some(T1.into()),
        scope: scope.clone(),
        decision_id: first.decision_id.as_ref().map(|id| id.as_str().into()),
        payload: json!({
            "operation_id": first.operation_id.as_str(),
            "evidence": "operation_slice_v1"
        }),
    };
    assert!(append_memory_event(&store, &raw).is_err());

    let mut wrong_fusion = first.clone();
    wrong_fusion.fusion_root = alternate_fusion(&store, &first);
    assert!(record_exposed(&store, &wrong_fusion, &scope, Some(T1)).is_err());
    assert_eq!(
        record_exposed(&store, &first, &scope, Some(T1)).expect("exact exposure"),
        1
    );
    let events: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .expect("event count");
    assert_eq!(events, 1);
}

#[test]
fn decision_bearing_review_requires_matching_exposure() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Review Attribution", "review-attribution");
    let outcome = search(&mut store, "Review Attribution", 1);
    let scope = make_scope("dsh");
    let meta = ReviewMemoryMeta {
        event_id: Some("decision-review".into()),
        occurred_at: Some(T1.into()),
        scope: None,
        decision_id: outcome.decision_id.as_ref().map(|id| id.as_str().into()),
    };
    assert!(review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).is_err());
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
    record_exposed(&store, &outcome, &scope, Some(T1)).expect("exposed");
    review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).expect("attributed review");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 1);
}

#[test]
fn opened_and_applied_require_attribution_and_advance_epoch_exactly() {
    let (_directory, mut store) = store();
    publish(&mut store, "Attribution Alpha", "attribution-a");
    publish(&mut store, "Unrelated Beta", "unrelated-b");
    let outcome = search(&mut store, "Attribution", 1);
    let scope = make_scope("dsh");
    let missing = access_event("missing-exposed", &outcome, 0, &scope, Some(T1), true);
    assert!(record_applied(&store, &missing).is_err());
    assert_eq!(
        record_exposed(&store, &outcome, &scope, Some(T1)).expect("exposed"),
        1
    );
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);

    let opened = access_event("opened-1", &outcome, 0, &scope, Some(T1), true);
    assert_eq!(
        record_opened(&store, &opened).expect("opened"),
        MemoryEventWrite::Inserted
    );
    assert_eq!(
        record_opened(&store, &opened).expect("opened replay"),
        MemoryEventWrite::Duplicate
    );
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 1);
    let applied = access_event("applied-1", &outcome, 0, &scope, Some(T2), true);
    assert_eq!(
        record_applied(&store, &applied).expect("applied"),
        MemoryEventWrite::Inserted
    );
    assert_eq!(
        record_applied(&store, &applied).expect("applied replay"),
        MemoryEventWrite::Duplicate
    );
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 2);

    let other_scope = make_scope("other");
    for mut invalid in [
        access_event("wrong-scope", &outcome, 0, &other_scope, Some(T1), true),
        access_event("unknown-decision", &outcome, 0, &scope, Some(T1), true),
        access_event("wrong-revision", &outcome, 0, &scope, Some(T1), true),
        access_event("wrong-object", &outcome, 0, &scope, Some(T1), true),
    ] {
        match invalid.event_id.as_str() {
            "unknown-decision" => {
                invalid.decision_id = Some(DecisionId::from_value("dec_unknown").expect("id"));
            }
            "wrong-revision" => {
                invalid.revision_id = RevisionId::from_value("rev_wrong").expect("id");
            }
            "wrong-object" => {
                invalid.knowledge_id = KnowledgeId::from_value("kno_wrong").expect("id");
            }
            _ => {}
        }
        let error = record_applied(&store, &invalid).expect_err("invalid attribution");
        assert!(
            error.to_string().contains("not attributable"),
            "unexpected attribution error for {}: {error}",
            invalid.event_id
        );
        assert!(!error.to_string().contains("Attribution"));
        assert!(!error.to_string().contains("Unrelated"));
    }
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 2);

    let id_only = access_event("opened-by-id", &outcome, 0, &other_scope, None, false);
    assert_eq!(
        record_opened(&store, &id_only).expect("id only opened"),
        MemoryEventWrite::Inserted
    );
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 3);
}

#[test]
fn access_times_keep_latest_known_occurrence() {
    let (_directory, mut store) = store();
    publish(&mut store, "Timing Alpha", "timing-a");
    let outcome = search(&mut store, "Timing", 1);
    let scope = make_scope("dsh");
    record_exposed(&store, &outcome, &scope, Some(T1)).expect("exposed");
    for (id, occurred) in [
        ("opened-newest", Some(T3)),
        ("opened-older", Some(T1)),
        ("opened-unknown", None),
    ] {
        record_opened(
            &store,
            &access_event(id, &outcome, 0, &scope, occurred, true),
        )
        .expect("opened");
    }
    for (id, occurred) in [
        ("applied-offset-newest", Some(T2)),
        ("applied-older", Some(T1)),
        ("applied-unknown", None),
    ] {
        record_applied(
            &store,
            &access_event(id, &outcome, 0, &scope, occurred, true),
        )
        .expect("applied");
    }
    let state = MemoryService::new(&store)
        .access_state(&outcome.slice.items[0].knowledge_id, &scope)
        .expect("state")
        .expect("row");
    assert_eq!(state.opened_count, 3);
    assert_eq!(state.applied_count, 3);
    assert_eq!(
        state.last_opened_at.as_deref(),
        Some(normalized_time(T3).as_str())
    );
    assert_eq!(
        state.last_applied_at.as_deref(),
        Some(normalized_time(T2).as_str())
    );
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 6);
}

#[test]
fn raw_append_cannot_bypass_applied_attribution() {
    let (_directory, mut store) = store();
    publish(&mut store, "Raw Alpha", "raw-a");
    let outcome = search(&mut store, "Raw", 1);
    let scope = make_scope("dsh");
    let raw = raw_event("raw-applied", MemoryEventKind::Applied, &outcome, &scope);
    assert!(append_memory_event(&store, &raw).is_err());
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
    record_exposed(&store, &outcome, &scope, Some(T1)).expect("exposed");
    assert_eq!(
        append_memory_event(&store, &raw).expect("validated raw applied"),
        MemoryEventWrite::Inserted
    );
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 1);
}

#[test]
fn review_and_review_retirement_have_exact_epoch_transitions() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Review Epoch", "review-epoch");
    let scope = make_scope("dsh");
    let meta = ReviewMemoryMeta {
        event_id: Some("epoch-review".into()),
        occurred_at: Some(T1.into()),
        scope: None,
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).expect("review");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 1);
    review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).expect("replay");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 1);

    retire_review(&mut store, &id, &scope, "epoch-retire", Some(T2)).expect("retire");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 2);
    retire_review(&mut store, &id, &scope, "epoch-retire", Some(T2)).expect("replay");
    retire_review(&mut store, &id, &scope, "epoch-retire-noop", Some(T2)).expect("no-op");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 2);
    restore_review(&mut store, &id, &scope, "epoch-restore", Some(T3)).expect("restore");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 3);
    restore_review(&mut store, &id, &scope, "epoch-restore-noop", Some(T3)).expect("no-op");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 3);
}

#[test]
fn stale_review_axes_are_independent_and_preserve_state() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Stale Axes", "stale-axes");
    let scoped = make_scope("dsh");
    let review = |event_id: &str, occurred_at: &str| ReviewMemoryMeta {
        event_id: Some(event_id.into()),
        occurred_at: Some(occurred_at.into()),
        scope: None,
        decision_id: None,
    };
    review_memory_with_meta_outcome(&mut store, &id, 5, "dsh", None, &review("axis-initial", T1))
        .expect("initial review");
    retire_review(&mut store, &id, &scoped, "axis-retire-newer", Some(T3)).expect("retire");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 2);

    let scoped_stale = review_memory_with_meta_outcome(
        &mut store,
        &id,
        4,
        "dsh",
        None,
        &review("axis-scoped-stale", T2),
    )
    .expect("legacy remains fresh");
    assert_eq!(scoped_stale.scoped_outcome, ReviewProjectionStatus::Stale);
    assert_eq!(scoped_stale.legacy_outcome, ReviewProjectionStatus::Applied);
    assert_eq!(scoped_stale.scoped.state.review_count, 1);
    assert_eq!(scoped_stale.scoped.review_status.as_str(), "retired");
    assert_eq!(scoped_stale.legacy.review_count, 2);
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 3);

    let other = ReviewMemoryMeta {
        scope: Some(make_scope("other")),
        ..review("axis-legacy-stale", T1)
    };
    let legacy_stale = review_memory_with_meta_outcome(&mut store, &id, 5, "dsh", None, &other)
        .expect("new scope remains fresh");
    assert_eq!(legacy_stale.scoped_outcome, ReviewProjectionStatus::Applied);
    assert_eq!(legacy_stale.legacy_outcome, ReviewProjectionStatus::Stale);
    assert_eq!(legacy_stale.scoped.state.review_count, 1);
    assert_eq!(legacy_stale.legacy.review_count, 2);
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 4);
}

#[test]
fn fresh_noop_restore_watermark_rejects_late_retire() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Review Watermark", "review-watermark");
    let scope = make_scope("dsh");
    let meta = ReviewMemoryMeta {
        event_id: Some("watermark-review".into()),
        occurred_at: Some(T1.into()),
        scope: None,
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).expect("review");
    retire_review(&mut store, &id, &scope, "watermark-retire", Some(T2)).expect("retire");
    let restore_time = "2026-01-02T00:00:00.000000001+08:00";
    let restored = restore_review(
        &mut store,
        &id,
        &scope,
        "watermark-restore",
        Some(restore_time),
    )
    .expect("restore");
    let before: (String, String) = store
        .connection()
        .query_row(
            "SELECT last_event_id,updated_at FROM canonical_memory_review_state_v2
             WHERE knowledge_id=?1 AND scope_type='harness' AND scope_id='dsh'",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("watermark state");
    assert_eq!(before.0, "watermark-restore");
    assert_eq!(restored.review_status.as_str(), "scheduled");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 3);

    let noop = restore_review(&mut store, &id, &scope, "watermark-restore-noop", Some(T3))
        .expect("fresh same state restore");
    assert_eq!(noop.review_status.as_str(), "scheduled");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 3);
    let late = retire_review(
        &mut store,
        &id,
        &scope,
        "watermark-z-late-retire",
        Some(restore_time),
    )
    .expect("stale retirement is audit only");
    assert_eq!(late.review_status.as_str(), "scheduled");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 3);
    let after: (String, String) = store
        .connection()
        .query_row(
            "SELECT last_event_id,updated_at FROM canonical_memory_review_state_v2
             WHERE knowledge_id=?1 AND scope_type='harness' AND scope_id='dsh'",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("state after stale");
    assert_eq!(after, before);
    let payload: String = store
        .connection()
        .query_row(
            "SELECT payload_json FROM canonical_memory_event_log
             WHERE event_id='watermark-z-late-retire'",
            [],
            |row| row.get(0),
        )
        .expect("stale payload");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).expect("json")["scoped_projection"],
        "stale"
    );
}

#[test]
fn same_time_reverse_event_ids_are_both_effective() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Reverse Review Ids", "reverse-review-ids");
    for event_id in ["z-review", "a-review"] {
        let meta = ReviewMemoryMeta {
            event_id: Some(event_id.into()),
            occurred_at: Some(T1.into()),
            scope: None,
            decision_id: None,
        };
        let outcome = review_memory_with_meta_outcome(&mut store, &id, 5, "dsh", None, &meta)
            .expect("same instant review");
        assert_eq!(outcome.scoped_outcome, ReviewProjectionStatus::Applied);
        assert_eq!(outcome.legacy_outcome, ReviewProjectionStatus::Applied);
    }
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 2);
    let state = MemoryService::new(&store)
        .scoped_state(&id, &make_scope("dsh"))
        .expect("state")
        .expect("row");
    assert_eq!(state.state.review_count, 2);
}

#[test]
fn same_time_concurrent_reviews_are_both_effective() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    let mut store = Store::open(&root).expect("store");
    let id = publish(
        &mut store,
        "Concurrent Same Instant",
        "concurrent-same-instant",
    );
    drop(store);
    let barrier = Arc::new(Barrier::new(3));
    let workers: Vec<_> = ["z-concurrent", "a-concurrent"]
        .into_iter()
        .map(|event_id| {
            let root = root.clone();
            let id = id.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut store = Store::open(&root).expect("worker");
                let meta = ReviewMemoryMeta {
                    event_id: Some(event_id.into()),
                    occurred_at: Some(T1.into()),
                    scope: None,
                    decision_id: None,
                };
                barrier.wait();
                review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta)
                    .map_err(|error| error.to_string())
            })
        })
        .collect();
    barrier.wait();
    for worker in workers {
        worker.join().expect("join").expect("review");
    }
    let store = Store::open(&root).expect("verify");
    let state = MemoryService::new(&store)
        .scoped_state(&id, &make_scope("dsh"))
        .expect("state")
        .expect("row");
    assert_eq!(state.state.review_count, 2);
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 2);
}

#[test]
fn watermark_without_scoped_state_still_rejects_older_first_write() {
    let directory = tempdir().expect("tempdir");
    let mut store = Store::open(directory.path()).expect("store");
    let id = publish(&mut store, "Missing Scoped State", "missing-scoped-state");
    let scope = make_scope("dsh");
    let initial = ReviewMemoryMeta {
        event_id: Some("missing-state-newer".into()),
        occurred_at: Some(T3.into()),
        scope: None,
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &id, 5, "dsh", None, &initial).expect("initial");
    store
        .connection()
        .execute(
            "DELETE FROM canonical_memory_review_state_v2 WHERE knowledge_id=?1",
            [id.as_str()],
        )
        .expect("remove scoped state only");
    store
        .connection()
        .execute_batch(
            "DROP TABLE canonical_memory_review_watermark;
             UPDATE canonical_search_meta SET value='0' WHERE key='rank_state_epoch';
             PRAGMA user_version=33;",
        )
        .expect("v33 with live watermark source");
    drop(store);

    let mut store = Store::open(directory.path()).expect("upgrade");
    let older = ReviewMemoryMeta {
        event_id: Some("missing-state-older".into()),
        occurred_at: Some(T1.into()),
        scope: None,
        decision_id: None,
    };
    let outcome = review_memory_with_meta_outcome(&mut store, &id, 5, "dsh", None, &older)
        .expect("stale first write");
    assert_eq!(outcome.scoped_outcome, ReviewProjectionStatus::Stale);
    assert!(MemoryService::new(&store)
        .scoped_state(&id, &scope)
        .expect("scoped state")
        .is_none());
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
}

#[test]
fn legacy_exposed_without_evidence_replays_as_duplicate() {
    let (_directory, mut store) = store();
    publish(&mut store, "Evidence Replay", "evidence-replay");
    let outcome = search(&mut store, "Evidence Replay", 1);
    let scope = make_scope("dsh");
    record_exposed(&store, &outcome, &scope, Some(T1)).expect("exposed");
    let event_id = exposed_event_id(
        &outcome.operation_id,
        &scope,
        &outcome.slice.items[0].knowledge_id,
    );
    let old = NewMemoryEvent {
        event_id: event_id.clone(),
        event_kind: MemoryEventKind::Exposed,
        knowledge_id: Some(outcome.slice.items[0].knowledge_id.as_str().into()),
        revision_id: Some(outcome.slice.items[0].revision_id.as_str().into()),
        capture_id: None,
        occurred_at: Some(T1.into()),
        scope: scope.clone(),
        decision_id: outcome.decision_id.as_ref().map(|id| id.as_str().into()),
        payload: json!({"operation_id": outcome.operation_id.as_str()}),
    };
    store
        .connection()
        .execute(
            "UPDATE canonical_memory_event_log SET payload_json=?1,request_hash=?2
             WHERE event_id=?3",
            params![
                serde_json::to_string(&old.payload).expect("payload"),
                legacy_request_hash(&old),
                event_id
            ],
        )
        .expect("legacy no-evidence row");
    assert_eq!(
        record_exposed(&store, &outcome, &scope, Some(T1)).expect("legacy replay"),
        0
    );
    let mut conflicting = old;
    conflicting.payload = json!({"operation_id": "op_different"});
    assert!(append_memory_event(&store, &conflicting).is_err());
}

#[test]
fn projection_failure_rolls_back_event_and_epoch() {
    let (_directory, mut store) = store();
    publish(&mut store, "Projection Rollback", "projection-rollback");
    let outcome = search(&mut store, "Projection", 1);
    let scope = make_scope("dsh");
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_access_projection
             BEFORE INSERT ON canonical_memory_access_state
             BEGIN SELECT RAISE(ABORT,'injected projection failure'); END;",
        )
        .expect("trigger");
    let event = access_event("projection-failure", &outcome, 0, &scope, Some(T1), false);
    assert!(record_opened(&store, &event).is_err());
    let counts: (i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM canonical_memory_event_log),
                    (SELECT COUNT(*) FROM canonical_memory_access_state)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("counts");
    assert_eq!(counts, (0, 0));
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
}

#[test]
fn epoch_failure_rolls_back_event_and_projection() {
    let (_directory, mut store) = store();
    publish(&mut store, "Epoch Rollback", "epoch-rollback");
    let outcome = search(&mut store, "Epoch", 1);
    let scope = make_scope("dsh");
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_rank_epoch
             BEFORE UPDATE ON canonical_search_meta
             WHEN NEW.key='rank_state_epoch'
             BEGIN SELECT RAISE(ABORT,'injected epoch failure'); END;",
        )
        .expect("trigger");
    let event = access_event("epoch-failure", &outcome, 0, &scope, Some(T1), false);
    assert!(record_opened(&store, &event).is_err());
    let counts: (i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM canonical_memory_event_log),
                    (SELECT COUNT(*) FROM canonical_memory_access_state)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("counts");
    assert_eq!(counts, (0, 0));
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
}

#[test]
fn concurrent_access_replay_and_distinct_events_have_exact_counts() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    let mut store = Store::open(&root).expect("store");
    publish(&mut store, "Concurrent Access", "concurrent-access");
    let outcome = search(&mut store, "Concurrent", 1);
    let scope = make_scope("dsh");
    drop(store);

    for (label, same_event) in [("same", true), ("different", false)] {
        let barrier = Arc::new(Barrier::new(3));
        let workers: Vec<_> = (0..2)
            .map(|index| {
                let root = root.clone();
                let outcome = outcome.clone();
                let scope = scope.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let store = Store::open(&root).expect("worker");
                    let suffix = if same_event {
                        "shared".into()
                    } else {
                        index.to_string()
                    };
                    let event = access_event(
                        &format!("concurrent-{label}-{suffix}"),
                        &outcome,
                        0,
                        &scope,
                        Some(T1),
                        false,
                    );
                    barrier.wait();
                    record_opened(&store, &event).map_err(|error| error.to_string())
                })
            })
            .collect();
        barrier.wait();
        let results: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().expect("join").expect("write"))
            .collect();
        if same_event {
            assert!(results.contains(&MemoryEventWrite::Inserted));
            assert!(results.contains(&MemoryEventWrite::Duplicate));
        } else {
            assert!(results
                .iter()
                .all(|result| *result == MemoryEventWrite::Inserted));
        }
    }
    let store = Store::open(&root).expect("verify");
    let state = MemoryService::new(&store)
        .access_state(&outcome.slice.items[0].knowledge_id, &scope)
        .expect("state")
        .expect("row");
    assert_eq!(state.opened_count, 3);
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 3);
}

#[test]
fn legacy_record_access_does_not_write_new_access_semantics() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Legacy Access", "legacy-access");
    let scope = make_scope("dsh");
    assert_eq!(
        record_access(&mut store, std::slice::from_ref(&id), "dsh").expect("legacy"),
        1
    );
    assert!(MemoryService::new(&store)
        .access_state(&id, &scope)
        .expect("new access")
        .is_none());
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
    let events: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .expect("events");
    assert_eq!(events, 0);
}

#[test]
fn pre_projection_raw_replay_stays_duplicate_without_backfill() {
    let directory = tempdir().expect("tempdir");
    let mut store = Store::open(directory.path()).expect("store");
    publish(&mut store, "Legacy Raw", "legacy-raw");
    let outcome = search(&mut store, "Legacy Raw", 1);
    let scope = make_scope("dsh");
    let mut raw = raw_event(
        "legacy-raw-opened",
        MemoryEventKind::Opened,
        &outcome,
        &scope,
    );
    raw.decision_id = None;
    assert_eq!(
        append_memory_event(&store, &raw).expect("initial write"),
        MemoryEventWrite::Inserted
    );
    store
        .connection()
        .execute_batch(
            "DELETE FROM canonical_memory_access_state;
             UPDATE canonical_search_meta SET value='0' WHERE key='rank_state_epoch';
             DROP TABLE canonical_recall_decision;
             PRAGMA user_version=33;",
        )
        .expect("simulate pre-projection v33 row");
    drop(store);

    let store = Store::open(directory.path()).expect("v34 reopen");
    assert_eq!(
        append_memory_event(&store, &raw).expect("legacy replay"),
        MemoryEventWrite::Duplicate
    );
    assert!(MemoryService::new(&store)
        .access_state(&outcome.slice.items[0].knowledge_id, &scope)
        .expect("access")
        .is_none());
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
}

#[test]
fn legacy_applied_without_decision_replays_as_duplicate() {
    let (_directory, mut store) = store();
    publish(&mut store, "Legacy Applied", "legacy-applied");
    let outcome = search(&mut store, "Legacy Applied", 1);
    let scope = make_scope("dsh");
    let mut event = raw_event("legacy-applied", MemoryEventKind::Applied, &outcome, &scope);
    event.decision_id = None;
    event.payload = json!({});
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_event_log(
                event_id,event_kind,knowledge_id,revision_id,capture_id,
                occurred_at,recorded_at,scope_type,scope_id,decision_id,
                payload_json,request_hash
             ) VALUES (?1,'applied',?2,?3,NULL,?4,?4,'harness','dsh',NULL,?5,?6)",
            params![
                event.event_id,
                event.knowledge_id,
                event.revision_id,
                T1,
                "{}",
                legacy_request_hash(&event)
            ],
        )
        .expect("legacy applied row");

    assert_eq!(
        append_memory_event(&store, &event).expect("legacy duplicate"),
        MemoryEventWrite::Duplicate
    );
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
}

#[test]
fn access_time_comparison_preserves_nanoseconds_and_offsets() {
    let (_directory, mut store) = store();
    publish(&mut store, "Nanosecond Access", "nanosecond-access");
    let outcome = search(&mut store, "Nanosecond", 1);
    let scope = make_scope("dsh");
    let older = "2026-01-01T00:00:00.000100000Z";
    let newer = "2026-01-01T00:00:00.000200000Z";
    record_opened(
        &store,
        &access_event("nano-old", &outcome, 0, &scope, Some(older), false),
    )
    .expect("older");
    record_opened(
        &store,
        &access_event("nano-new", &outcome, 0, &scope, Some(newer), false),
    )
    .expect("newer");
    record_opened(
        &store,
        &access_event("nano-old-replay", &outcome, 0, &scope, Some(older), false),
    )
    .expect("late older");
    let state = MemoryService::new(&store)
        .access_state(&outcome.slice.items[0].knowledge_id, &scope)
        .expect("state")
        .expect("row");
    assert_eq!(
        state.last_opened_at.as_deref(),
        Some(normalized_time(newer).as_str())
    );
}

#[test]
fn review_event_replay_ignores_server_derived_head_revision() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Revision Replay", "revision-replay-r1");
    let scope = make_scope("dsh");
    let meta = ReviewMemoryMeta {
        event_id: Some("revision-review".into()),
        occurred_at: Some(T1.into()),
        scope: None,
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).expect("review r1");
    retire_review(&mut store, &id, &scope, "revision-retire", Some(T2)).expect("retire r1");
    restore_review(&mut store, &id, &scope, "revision-restore", Some(T3)).expect("restore r1");
    let expected = CanonicalEngine::new(&mut store)
        .load(&id)
        .expect("r1 head")
        .head_revision
        .expect("revision");
    CanonicalEngine::new(&mut store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: "Revision Replay R2".into(),
                aliases: vec![],
                summary: "new head revision".into(),
            },
            Some(expected.clone()),
            CommandControl::new("memory-access-test", "publish r2", "revision-replay-r2"),
        )
        .expect("publish r2");

    review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).expect("review replay r2");
    retire_review(&mut store, &id, &scope, "revision-retire", Some(T2)).expect("retire replay r2");
    restore_review(&mut store, &id, &scope, "revision-restore", Some(T3))
        .expect("restore replay r2");
    assert!(review_memory_with_meta(&mut store, &id, 4, "dsh", None, &meta).is_err());
    let mut changed = meta.clone();
    changed.occurred_at = Some(T3.into());
    assert!(review_memory_with_meta(&mut store, &id, 5, "dsh", None, &changed).is_err());
    let counts: (i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM canonical_memory_event),
                    (SELECT COUNT(*) FROM canonical_memory_event_log
                      WHERE event_id IN ('revision-review','revision-retire','revision-restore'))",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("event counts");
    assert_eq!(counts, (1, 3));
}

#[test]
fn v33_live_review_hash_replays_after_head_change() {
    let directory = tempdir().expect("tempdir");
    let mut store = Store::open(directory.path()).expect("store");
    let id = publish(&mut store, "Legacy Live Review", "legacy-live-r1");
    let meta = ReviewMemoryMeta {
        event_id: Some("legacy-live-review".into()),
        occurred_at: Some(T1.into()),
        scope: None,
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &id, 5, "dsh", Some(0.5), &meta).expect("r1 review");
    let expected = CanonicalEngine::new(&mut store)
        .load(&id)
        .expect("r1 head")
        .head_revision
        .expect("revision");
    let old = NewMemoryEvent {
        event_id: "legacy-live-review".into(),
        event_kind: MemoryEventKind::Reviewed,
        knowledge_id: Some(id.as_str().into()),
        revision_id: Some(expected.as_str().into()),
        capture_id: None,
        occurred_at: Some(T1.into()),
        scope: make_scope("dsh"),
        decision_id: None,
        payload: json!({"axis":"review","quality":5,"importance":0.5,"harness_id":"dsh"}),
    };
    store
        .connection()
        .execute(
            "UPDATE canonical_memory_event_log SET request_hash=?1
             WHERE event_id='legacy-live-review'",
            [legacy_request_hash(&old)],
        )
        .expect("write actual include-revision hash");
    CanonicalEngine::new(&mut store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: "Legacy Live Review R2".into(),
                aliases: vec![],
                summary: "new head".into(),
            },
            Some(expected),
            CommandControl::new("memory-access-test", "publish r2", "legacy-live-r2"),
        )
        .expect("r2");
    store
        .connection()
        .execute_batch("PRAGMA user_version=33;")
        .expect("v33 marker");
    drop(store);

    let mut store = Store::open(directory.path()).expect("upgrade");
    review_memory_with_meta(&mut store, &id, 5, "dsh", Some(0.5), &meta)
        .expect("legacy live replay");
    let events: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_id='legacy-live-review'",
            [],
            |row| row.get(0),
        )
        .expect("event count");
    assert_eq!(events, 1);
}

#[test]
fn v33_upgrade_builds_persistent_review_watermarks_without_counts() {
    let directory = tempdir().expect("tempdir");
    let mut store = Store::open(directory.path()).expect("store");
    let id = publish(&mut store, "Watermark Migration", "watermark-migration");
    let meta = ReviewMemoryMeta {
        event_id: Some("watermark-migration-review".into()),
        occurred_at: Some(T1.into()),
        scope: None,
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).expect("review");
    store
        .connection()
        .execute_batch(
            "DROP TABLE canonical_memory_review_watermark;
             PRAGMA user_version=33;",
        )
        .expect("synthetic v33");
    drop(store);

    let store = Store::open(directory.path()).expect("upgrade");
    let rows: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_review_watermark",
            [],
            |row| row.get(0),
        )
        .expect("watermarks");
    assert_eq!(rows, 2);
    let tuple: (i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT occurred_seconds,occurred_nanos,event_order
             FROM canonical_memory_review_watermark
             WHERE projection='scoped' AND knowledge_id=?1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("scoped watermark");
    let expected = chrono::DateTime::parse_from_rfc3339(T1)
        .expect("time")
        .with_timezone(&chrono::Utc);
    assert_eq!(tuple.0, expected.timestamp());
    assert_eq!(tuple.1, expected.timestamp_subsec_nanos() as i64);
    assert!(tuple.2 > 0);
}

#[test]
fn v33_upgrade_installs_binding_and_epoch_then_reopens() {
    let directory = tempdir().expect("tempdir");
    {
        let store = Store::open(directory.path()).expect("current store");
        store
            .connection()
            .execute_batch(
                "DROP TABLE canonical_recall_decision;
                 DELETE FROM canonical_search_meta WHERE key='rank_state_epoch';
                 PRAGMA user_version=33;",
            )
            .expect("synthetic v33");
    }
    {
        let store = Store::open(directory.path()).expect("upgrade");
        let version: i64 = store
            .connection()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, 36);
        assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
        let bindings: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_recall_decision",
                [],
                |row| row.get(0),
            )
            .expect("binding table");
        assert_eq!(bindings, 0);
    }
    let reopened = Store::open_read_only(directory.path()).expect("read only reopen");
    assert_eq!(rank_state_epoch(&reopened).expect("epoch"), 0);
}
