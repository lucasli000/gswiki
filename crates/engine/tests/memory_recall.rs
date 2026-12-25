#![allow(clippy::unwrap_used, clippy::expect_used)]

use gswiki_domain::{CanonicalPayload, KnowledgeId, RevisionId};
use gswiki_engine::{
    append_memory_event, rank_state_epoch, record_opened, restore_recall, retire_recall,
    review_memory_with_meta, CanonicalEngine, CommandControl, MemoryAccessEvent, MemoryEventKind,
    MemoryScope, MemoryService, NewMemoryEvent, RecallStatus, ReviewMemoryMeta, ReviewStatus,
    Store,
};
use rusqlite::params;
use serde_json::json;
use std::sync::{Arc, Barrier};
use tempfile::tempdir;

const T0: &str = "2026-01-01T00:00:00Z";
const T1: &str = "2026-01-02T00:00:00Z";
const T2: &str = "2026-01-03T00:00:00Z";

fn store() -> (tempfile::TempDir, Store) {
    let directory = tempdir().expect("tempdir");
    let store = Store::open(directory.path()).expect("store");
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
                summary: format!("{name} synthetic recall fixture"),
            },
            None,
            CommandControl::new("memory-recall-test", "publish", key),
        )
        .expect("publish");
    id
}

fn scope(label: &str) -> MemoryScope {
    MemoryScope::harness(label).expect("scope")
}

fn revision(store: &mut Store, id: &KnowledgeId) -> RevisionId {
    CanonicalEngine::new(store)
        .load(id)
        .expect("load")
        .head_revision
        .expect("head")
}

fn opened(store: &Store, id: &KnowledgeId, revision_id: &RevisionId, scope: &MemoryScope) {
    let event = MemoryAccessEvent {
        event_id: format!("opened-{}-{}", id.as_str(), scope.scope_id),
        knowledge_id: id.clone(),
        revision_id: revision_id.clone(),
        occurred_at: Some(T0.into()),
        scope: scope.clone(),
        decision_id: None,
    };
    record_opened(store, &event).expect("opened");
}

fn recall_event(
    event_id: &str,
    kind: MemoryEventKind,
    id: &KnowledgeId,
    revision_id: &RevisionId,
    scope: &MemoryScope,
) -> NewMemoryEvent {
    NewMemoryEvent {
        event_id: event_id.into(),
        event_kind: kind,
        knowledge_id: Some(id.as_str().into()),
        revision_id: Some(revision_id.as_str().into()),
        capture_id: None,
        occurred_at: Some(T0.into()),
        scope: scope.clone(),
        decision_id: None,
        payload: json!({"axis":"recall"}),
    }
}

fn metadata(store: &Store, id: &KnowledgeId, scope: &MemoryScope) -> (String, String) {
    store
        .connection()
        .query_row(
            "SELECT last_event_id,updated_at FROM canonical_memory_access_state
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
            params![id.as_str(), scope.scope_type.as_str(), scope.scope_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("metadata")
}

#[test]
fn v34_upgrade_preserves_access_and_defaults_active() {
    let directory = tempdir().expect("tempdir");
    let mut store = Store::open(directory.path()).expect("store");
    let id = publish(&mut store, "Recall Migration", "recall-migration");
    let revision = revision(&mut store, &id);
    let scope = scope("dsh");
    opened(&store, &id, &revision, &scope);
    store
        .connection()
        .execute_batch(
            "ALTER TABLE canonical_memory_access_state DROP COLUMN recall_status;
             PRAGMA user_version=34;",
        )
        .expect("synthetic v34");
    drop(store);

    let store = Store::open(directory.path()).expect("upgrade");
    let version: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    assert_eq!(version, 36);
    let state = MemoryService::new(&store)
        .access_state(&id, &scope)
        .expect("access")
        .expect("row");
    assert_eq!(state.recall_status, RecallStatus::Active);
    assert_eq!(state.opened_count, 1);
    assert_eq!(state.exposed_count, 0);
    assert_eq!(state.applied_count, 0);
    assert!(state.last_opened_at.is_some());
}

#[test]
fn retire_is_scoped_and_preserves_review_and_canonical_axes() {
    let (_directory, mut store) = store();
    let a = publish(&mut store, "Recall A", "recall-a");
    let b = publish(&mut store, "Recall B", "recall-b");
    let scope_a = scope("a");
    let scope_b = scope("b");
    let global = MemoryScope::global();
    let review = ReviewMemoryMeta {
        event_id: Some("review-before-recall".into()),
        occurred_at: Some(T0.into()),
        scope: None,
        decision_id: None,
    };
    review_memory_with_meta(&mut store, &a, 5, "a", None, &review).expect("review");
    let before_review = MemoryService::new(&store)
        .scoped_state(&a, &scope_a)
        .expect("review state")
        .expect("row");
    let before_due = before_review.state.due_at.clone();
    let epoch = rank_state_epoch(&store).expect("epoch");

    let retired = retire_recall(&store, &a, &scope_a, "retire-a", Some(T0)).expect("retire");
    assert_eq!(retired.recall_status, RecallStatus::Retired);
    assert_eq!(rank_state_epoch(&store).expect("epoch"), epoch + 1);
    assert!(MemoryService::new(&store)
        .access_state(&b, &scope_a)
        .expect("b access")
        .is_none());
    let b_revision = revision(&mut store, &b);
    opened(&store, &b, &b_revision, &scope_a);
    assert_eq!(
        MemoryService::new(&store)
            .access_state(&b, &scope_a)
            .expect("b state")
            .expect("row")
            .recall_status,
        RecallStatus::Active
    );
    assert!(MemoryService::new(&store)
        .access_state(&a, &scope_b)
        .expect("other scope")
        .is_none());

    let global_retired =
        retire_recall(&store, &a, &global, "retire-global", Some(T0)).expect("global retire");
    assert_eq!(global_retired.scope.scope_id, "");
    assert_eq!(
        MemoryService::new(&store)
            .access_state(&a, &scope_a)
            .expect("scope a")
            .expect("row")
            .recall_status,
        RecallStatus::Retired
    );
    let review_after = MemoryService::new(&store)
        .scoped_state(&a, &scope_a)
        .expect("review after")
        .expect("row");
    assert_eq!(review_after.state.due_at, before_due);
    assert_eq!(review_after.review_status, ReviewStatus::Scheduled);
    assert_eq!(
        MemoryService::new(&store)
            .state(&a)
            .expect("legacy")
            .expect("row")
            .due_at,
        before_due
    );
    let canonical = CanonicalEngine::new(&mut store)
        .load(&a)
        .expect("audit by id");
    assert_eq!(canonical.knowledge_id, a);
}

#[test]
fn duplicate_and_same_state_noop_preserve_epoch_and_metadata() {
    let (_directory, store) = store();
    let mut writer = store;
    let id = publish(&mut writer, "Recall Noop", "recall-noop");
    let scope = scope("dsh");
    let retired = retire_recall(&writer, &id, &scope, "noop-retire", Some(T0)).expect("retire");
    assert_eq!(retired.recall_status, RecallStatus::Retired);
    let before = metadata(&writer, &id, &scope);
    assert_eq!(before.0, "noop-retire");
    assert_eq!(rank_state_epoch(&writer).expect("epoch"), 1);

    retire_recall(&writer, &id, &scope, "noop-retire", Some(T0)).expect("duplicate");
    retire_recall(&writer, &id, &scope, "noop-retire-new", Some(T1)).expect("same state");
    assert_eq!(rank_state_epoch(&writer).expect("epoch"), 1);
    assert_eq!(metadata(&writer, &id, &scope), before);
    let events: i64 = writer
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log
             WHERE event_id IN ('noop-retire','noop-retire-new')",
            [],
            |row| row.get(0),
        )
        .expect("events");
    assert_eq!(events, 2);
}

#[test]
fn restore_is_reversible_and_uses_commit_order_not_occurred_at() {
    let (_directory, store) = store();
    let mut writer = store;
    let id = publish(&mut writer, "Recall Ordering", "recall-ordering");
    let scope = scope("dsh");
    retire_recall(&writer, &id, &scope, "ordering-retire", Some(T2)).expect("retire");
    let restored = restore_recall(&writer, &id, &scope, "ordering-restore", Some(T0))
        .expect("older occurred restore still follows commit order");
    assert_eq!(restored.recall_status, RecallStatus::Active);
    assert_eq!(rank_state_epoch(&writer).expect("epoch"), 2);
    let before = metadata(&writer, &id, &scope);
    restore_recall(&writer, &id, &scope, "ordering-restore-noop", Some(T1))
        .expect("same state restore");
    assert_eq!(rank_state_epoch(&writer).expect("epoch"), 2);
    assert_eq!(metadata(&writer, &id, &scope), before);
    let retired = retire_recall(&writer, &id, &scope, "ordering-retire-old", Some(T0))
        .expect("older occurred retirement follows commit order");
    assert_eq!(retired.recall_status, RecallStatus::Retired);
    assert_eq!(rank_state_epoch(&writer).expect("epoch"), 3);
}

#[test]
fn ordinary_access_does_not_reactivate_retired_recall() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Recall Access", "recall-access");
    let scope = scope("dsh");
    retire_recall(&store, &id, &scope, "access-retire", Some(T0)).expect("retire");
    let revision = revision(&mut store, &id);
    opened(&store, &id, &revision, &scope);
    let state = MemoryService::new(&store)
        .access_state(&id, &scope)
        .expect("access")
        .expect("row");
    assert_eq!(state.recall_status, RecallStatus::Retired);
    assert_eq!(state.opened_count, 1);
}

#[test]
fn concurrent_same_retire_event_flips_once() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    let mut store = Store::open(&root).expect("store");
    let id = publish(&mut store, "Concurrent Recall", "concurrent-recall");
    let scope = scope("dsh");
    drop(store);
    let barrier = Arc::new(Barrier::new(3));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let root = root.clone();
            let id = id.clone();
            let scope = scope.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let store = Store::open(&root).expect("worker");
                barrier.wait();
                retire_recall(&store, &id, &scope, "concurrent-retire", Some(T0))
                    .map_err(|error| error.to_string())
            })
        })
        .collect();
    barrier.wait();
    for worker in workers {
        worker.join().expect("join").expect("retire");
    }
    let store = Store::open(&root).expect("verify");
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 1);
    let events: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_id='concurrent-retire'",
            [],
            |row| row.get(0),
        )
        .expect("events");
    assert_eq!(events, 1);
    assert_eq!(
        MemoryService::new(&store)
            .access_state(&id, &scope)
            .expect("state")
            .expect("row")
            .recall_status,
        RecallStatus::Retired
    );
}

#[test]
fn projection_failure_rolls_back_recall_event_and_epoch() {
    let (_directory, mut store) = store();
    let id = publish(
        &mut store,
        "Recall Projection Failure",
        "recall-projection-failure",
    );
    let scope = scope("dsh");
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_recall_projection
             BEFORE INSERT ON canonical_memory_access_state
             BEGIN SELECT RAISE(ABORT,'injected recall projection failure'); END;",
        )
        .expect("trigger");
    assert!(retire_recall(&store, &id, &scope, "projection-retire", Some(T0)).is_err());
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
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
}

#[test]
fn epoch_failure_rolls_back_recall_event_and_projection() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Recall Epoch Failure", "recall-epoch-failure");
    let scope = scope("dsh");
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_recall_epoch
             BEFORE UPDATE ON canonical_search_meta
             WHEN NEW.key='rank_state_epoch'
             BEGIN SELECT RAISE(ABORT,'injected recall epoch failure'); END;",
        )
        .expect("trigger");
    assert!(retire_recall(&store, &id, &scope, "epoch-retire", Some(T0)).is_err());
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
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
}

#[test]
fn raw_recall_events_cannot_bypass_typed_writers() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Raw Recall", "raw-recall");
    let revision = revision(&mut store, &id);
    let scope = scope("dsh");
    for kind in [MemoryEventKind::Retired, MemoryEventKind::Restored] {
        let event = recall_event("raw-recall", kind, &id, &revision, &scope);
        assert!(append_memory_event(&store, &event).is_err());
    }
    assert!(MemoryService::new(&store)
        .access_state(&id, &scope)
        .expect("access")
        .is_none());
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
}

#[test]
fn duplicate_without_projection_is_an_explicit_error() {
    let (_directory, store) = store();
    let mut writer = store;
    let id = publish(&mut writer, "Legacy Recall", "legacy-recall");
    let scope = scope("dsh");
    retire_recall(&writer, &id, &scope, "legacy-retire", Some(T0)).expect("retire");
    writer
        .connection()
        .execute("DELETE FROM canonical_memory_access_state", [])
        .expect("remove projection");
    let error = retire_recall(&writer, &id, &scope, "legacy-retire", Some(T0))
        .expect_err("duplicate without projection must fail");
    assert!(error.to_string().contains("no projection"));
    assert!(MemoryService::new(&writer)
        .access_state(&id, &scope)
        .expect("access")
        .is_none());
    assert_eq!(rank_state_epoch(&writer).expect("epoch"), 1);
}

#[test]
fn restore_missing_row_first_and_replay_return_default_active() {
    let (_directory, mut store) = store();
    let id = publish(&mut store, "Restore Missing Row", "restore-missing-row");
    let scope = scope("dsh");
    for _ in 0..2 {
        let state = restore_recall(&store, &id, &scope, "restore-missing-row", Some(T0))
            .expect("missing-row restore and replay");
        assert_eq!(state.recall_status, RecallStatus::Active);
        assert_eq!(state.opened_count, 0);
        assert!(MemoryService::new(&store)
            .access_state(&id, &scope)
            .expect("access")
            .is_none());
        assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
    }
    let (events, writer): (i64, String) = store
        .connection()
        .query_row(
            "SELECT COUNT(*),json_extract(payload_json,'$.writer')
             FROM canonical_memory_event_log WHERE event_id='restore-missing-row'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("typed restore row");
    assert_eq!(events, 1);
    assert_eq!(writer, "typed_recall_v1");
}

#[test]
fn unmarked_restored_duplicate_without_projection_is_an_error() {
    let (_directory, mut store) = store();
    let id = publish(
        &mut store,
        "Legacy Restore Missing",
        "legacy-restore-missing",
    );
    let scope = scope("dsh");
    restore_recall(&store, &id, &scope, "legacy-restore-missing", Some(T0)).expect("typed restore");
    store
        .connection()
        .execute(
            "UPDATE canonical_memory_event_log SET payload_json='{\"axis\":\"recall\"}'
             WHERE event_id='legacy-restore-missing'",
            [],
        )
        .expect("remove writer marker");
    let error = restore_recall(&store, &id, &scope, "legacy-restore-missing", Some(T0))
        .expect_err("unmarked duplicate lacks a projection");
    assert!(error.to_string().contains("no projection"));
    assert_eq!(rank_state_epoch(&store).expect("epoch"), 0);
}
