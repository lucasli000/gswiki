#![allow(clippy::unwrap_used, clippy::expect_used)]

use gswiki_domain::{CanonicalPayload, KnowledgeId};
use gswiki_engine::{
    append_memory_event, restore_review, retire_review, review_memory, review_memory_with_meta,
    CanonicalEngine, CommandControl, MemoryEventKind, MemoryEventWrite, MemoryScope,
    MemoryScopeType, MemoryService, NewMemoryEvent, ReviewMemoryMeta, ReviewStatus, Store,
};
use rusqlite::{params, Connection};
use serde_json::json;
use std::sync::{Arc, Barrier};
use tempfile::tempdir;

const T0: &str = "2026-01-01T00:00:00Z";

fn store() -> (tempfile::TempDir, Store) {
    let directory = tempdir().expect("tempdir");
    let store = Store::open(directory.path()).expect("open store");
    (directory, store)
}

fn publish_knowledge(store: &mut Store) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: "Scoped memory".into(),
                aliases: vec![],
                summary: "synthetic scoped review fixture".into(),
            },
            None,
            CommandControl::new("test", "publish", &format!("publish-{}", id.as_str())),
        )
        .expect("publish knowledge");
    id
}

fn review_meta(event_id: &str) -> ReviewMemoryMeta {
    ReviewMemoryMeta {
        event_id: Some(event_id.into()),
        occurred_at: Some(T0.into()),
        scope: None,
        decision_id: None,
    }
}

fn generic_event(event_id: &str, knowledge_id: &KnowledgeId, revision_id: &str) -> NewMemoryEvent {
    NewMemoryEvent {
        event_id: event_id.into(),
        event_kind: MemoryEventKind::Opened,
        knowledge_id: Some(knowledge_id.as_str().into()),
        revision_id: Some(revision_id.into()),
        capture_id: None,
        occurred_at: Some(T0.into()),
        scope: MemoryScope::harness(" dsh ").expect("normalized harness"),
        decision_id: None,
        payload: json!({"source": "test"}),
    }
}

#[test]
fn generic_event_replay_is_idempotent_and_payload_conflicts() {
    let (_directory, mut store) = store();
    let id = publish_knowledge(&mut store);
    let revision = CanonicalEngine::new(&mut store)
        .load(&id)
        .expect("load head")
        .head_revision
        .expect("head revision")
        .as_str()
        .to_owned();
    let event = generic_event("event-1", &id, &revision);
    assert_eq!(
        append_memory_event(&store, &event).expect("first event"),
        MemoryEventWrite::Inserted
    );
    assert_eq!(
        append_memory_event(&store, &event).expect("replay"),
        MemoryEventWrite::Duplicate
    );

    let mut conflicting = event.clone();
    conflicting.payload = json!({"source": "different"});
    assert!(append_memory_event(&store, &conflicting).is_err());

    let (count, scope_id): (i64, String) = store
        .connection()
        .query_row(
            "SELECT COUNT(*),scope_id FROM canonical_memory_event_log WHERE event_id='event-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("stored event");
    assert_eq!(count, 1);
    assert_eq!(scope_id, "dsh");

    assert_eq!(MemoryScope::global().scope_id, "");
    assert_eq!(
        MemoryScope::new(MemoryScopeType::Harness, " DSH ")
            .expect("harness constructor")
            .scope_id,
        "dsh"
    );
    assert!(MemoryScope::new(MemoryScopeType::Global, "not-empty").is_err());
    assert_eq!(
        MemoryScope::agent(" agent-1 ").expect("agent").scope_id,
        "agent-1"
    );
    assert_eq!(
        MemoryScope::session(" session-1 ")
            .expect("session")
            .scope_id,
        "session-1"
    );
}

#[test]
fn generic_event_rejects_dangling_objects_and_mismatched_revisions() {
    let (_directory, mut store) = store();
    let id = publish_knowledge(&mut store);
    let other = publish_knowledge(&mut store);
    let other_revision = CanonicalEngine::new(&mut store)
        .load(&other)
        .expect("other head")
        .head_revision
        .expect("other revision")
        .as_str()
        .to_owned();

    let mut missing = generic_event("missing-object", &id, &other_revision);
    missing.knowledge_id = Some("kno_missing".into());
    assert!(append_memory_event(&store, &missing).is_err());

    let mismatched = generic_event("mismatched-revision", &id, &other_revision);
    assert!(append_memory_event(&store, &mismatched).is_err());

    let count: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .expect("event count");
    assert_eq!(count, 0);
}

#[test]
fn review_replay_does_not_advance_either_projection() {
    let (_directory, mut store) = store();
    let id = publish_knowledge(&mut store);
    let meta = review_meta("review-replay");

    let first = review_memory_with_meta(&mut store, &id, 5, " DSH ", Some(0.8), &meta)
        .expect("first review");
    let replayed = review_memory_with_meta(&mut store, &id, 5, " DSH ", Some(0.8), &meta)
        .expect("idempotent replay");
    assert_eq!(first, replayed);
    assert_eq!(first.review_count, 1);
    assert_eq!(first.repetitions, 1);

    let legacy = MemoryService::new(&store)
        .state(&id)
        .expect("legacy state")
        .expect("legacy row");
    assert_eq!(legacy.review_count, 1);
    assert_eq!(legacy.repetitions, 1);

    let scope = MemoryScope::harness("dsh").expect("scope");
    let scoped = MemoryService::new(&store)
        .scoped_state(&id, &scope)
        .expect("scoped state")
        .expect("scoped row");
    assert_eq!(scoped.state, first);
    assert_eq!(scoped.scope, scope);

    let (legacy_events, new_events): (i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM canonical_memory_event),
                    (SELECT COUNT(*) FROM canonical_memory_event_log)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("event counts");
    assert_eq!((legacy_events, new_events), (1, 1));
}

#[test]
fn ordered_same_time_reviews_advance_both_projections() {
    let (_directory, mut store) = store();
    let id = publish_knowledge(&mut store);
    for index in 0..2 {
        let meta = review_meta(&format!("concurrent-review-{index}"));
        review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).expect("ordered review");
    }

    let legacy = MemoryService::new(&store)
        .state(&id)
        .expect("legacy state")
        .expect("legacy row");
    assert_eq!(legacy.review_count, 2);
    assert_eq!(legacy.repetitions, 2);

    let scoped = MemoryService::new(&store)
        .scoped_state(&id, &MemoryScope::harness("dsh").expect("scope"))
        .expect("scoped state")
        .expect("scoped row");
    assert_eq!(scoped.state.review_count, 2);
    assert_eq!(scoped.state.repetitions, 2);

    let (legacy_events, new_events): (i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM canonical_memory_event),
                    (SELECT COUNT(*) FROM canonical_memory_event_log)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("event counts");
    assert_eq!((legacy_events, new_events), (2, 2));
}

#[test]
fn explicit_scope_review_hash_includes_harness_identity() {
    let (_directory, mut store) = store();
    let id = publish_knowledge(&mut store);
    for (label, scope) in [
        ("agent", MemoryScope::agent("agent-1").expect("agent")),
        ("global", MemoryScope::global()),
        (
            "session",
            MemoryScope::session("session-1").expect("session"),
        ),
    ] {
        let event_id = format!("explicit-{label}-review");
        let mut meta = review_meta(&event_id);
        meta.scope = Some(scope);
        review_memory_with_meta(&mut store, &id, 5, "harness-a", None, &meta)
            .expect("first harness");
        let changed_harness = review_memory_with_meta(&mut store, &id, 5, "harness-b", None, &meta);
        assert!(
            changed_harness.is_err(),
            "same event id with another harness must conflict for {label}"
        );

        let (legacy_harness, payload): (String, String) = store
            .connection()
            .query_row(
                "SELECT e.harness_id,l.payload_json
                 FROM canonical_memory_event e
                 JOIN canonical_memory_event_log l ON l.event_id=e.event_id
                 WHERE e.event_id=?1",
                [&event_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("winning audit identity");
        assert_eq!(legacy_harness, "harness-a");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&payload).expect("payload")["harness_id"],
            "harness-a"
        );
    }
}

fn race_generic_events(
    root: &std::path::Path,
    left: NewMemoryEvent,
    right: NewMemoryEvent,
) -> Vec<Result<MemoryEventWrite, String>> {
    let barrier = Arc::new(Barrier::new(3));
    let workers: Vec<_> = [left, right]
        .into_iter()
        .map(|event| {
            let root = root.to_path_buf();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let store = Store::open(&root).expect("worker store");
                barrier.wait();
                append_memory_event(&store, &event).map_err(|error| error.to_string())
            })
        })
        .collect();
    barrier.wait();
    workers
        .into_iter()
        .map(|worker| worker.join().expect("worker join"))
        .collect()
}

fn race_reviews(
    root: &std::path::Path,
    id: &KnowledgeId,
    left: (u8, ReviewMemoryMeta),
    right: (u8, ReviewMemoryMeta),
) -> Vec<Result<gswiki_engine::MemoryState, String>> {
    let barrier = Arc::new(Barrier::new(3));
    let workers: Vec<_> = [left, right]
        .into_iter()
        .map(|(quality, meta)| {
            let root = root.to_path_buf();
            let id = id.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut store = Store::open(&root).expect("worker store");
                barrier.wait();
                review_memory_with_meta(&mut store, &id, quality, "dsh", None, &meta)
                    .map_err(|error| error.to_string())
            })
        })
        .collect();
    barrier.wait();
    workers
        .into_iter()
        .map(|worker| worker.join().expect("worker join"))
        .collect()
}

#[test]
fn concurrent_same_generic_event_has_one_insert_and_one_duplicate() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    let mut store = Store::open(&root).expect("initialize");
    let id = publish_knowledge(&mut store);
    let revision = CanonicalEngine::new(&mut store)
        .load(&id)
        .expect("head")
        .head_revision
        .expect("revision")
        .as_str()
        .to_owned();
    drop(store);
    let event = generic_event("generic-race-same", &id, &revision);

    let outcomes = race_generic_events(&root, event.clone(), event);
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, Ok(MemoryEventWrite::Inserted)))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, Ok(MemoryEventWrite::Duplicate)))
            .count(),
        1
    );
    let store = Store::open(&root).expect("verify");
    let count: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(count, 1);
}

#[test]
fn concurrent_conflicting_generic_events_keep_only_the_winner() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    let mut store = Store::open(&root).expect("initialize");
    let id = publish_knowledge(&mut store);
    let revision = CanonicalEngine::new(&mut store)
        .load(&id)
        .expect("head")
        .head_revision
        .expect("revision")
        .as_str()
        .to_owned();
    drop(store);
    let left = generic_event("generic-race-conflict", &id, &revision);
    let mut right = left.clone();
    right.payload = json!({"source": "right"});

    let outcomes = race_generic_events(&root, left.clone(), right.clone());
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, Ok(MemoryEventWrite::Inserted)))
            .count(),
        1
    );
    assert_eq!(
        outcomes.iter().filter(|outcome| outcome.is_err()).count(),
        1
    );
    let store = Store::open(&root).expect("verify");
    let (count, payload): (i64, String) = store
        .connection()
        .query_row(
            "SELECT COUNT(*),payload_json FROM canonical_memory_event_log",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("winning row");
    assert_eq!(count, 1);
    let payload: serde_json::Value = serde_json::from_str(&payload).expect("json");
    assert!(payload == left.payload || payload == right.payload);
}

#[test]
fn concurrent_same_review_does_not_advance_twice() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    let mut store = Store::open(&root).expect("initialize");
    let id = publish_knowledge(&mut store);
    drop(store);
    let meta = review_meta("review-race-same");
    let outcomes = race_reviews(&root, &id, (5, meta.clone()), (5, meta));
    assert!(outcomes.into_iter().all(|outcome| outcome.is_ok()));

    let store = Store::open(&root).expect("verify");
    let scope = MemoryScope::harness("dsh").expect("scope");
    let scoped = MemoryService::new(&store)
        .scoped_state(&id, &scope)
        .expect("scoped")
        .expect("row");
    assert_eq!(scoped.state.review_count, 1);
    let counts: (i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM canonical_memory_event),
                    (SELECT COUNT(*) FROM canonical_memory_event_log),
                    (SELECT review_count FROM canonical_memory_state WHERE knowledge_id=?1)",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("counts");
    assert_eq!(counts, (1, 1, 1));
}

#[test]
fn concurrent_conflicting_reviews_keep_only_winning_quality() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    let mut store = Store::open(&root).expect("initialize");
    let id = publish_knowledge(&mut store);
    drop(store);
    let left = (4, review_meta("review-race-conflict"));
    let right = (5, review_meta("review-race-conflict"));
    let outcomes = race_reviews(&root, &id, left, right);
    assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
    assert_eq!(
        outcomes.iter().filter(|outcome| outcome.is_err()).count(),
        1
    );

    let store = Store::open(&root).expect("verify");
    let scope = MemoryScope::harness("dsh").expect("scope");
    let scoped = MemoryService::new(&store)
        .scoped_state(&id, &scope)
        .expect("scoped")
        .expect("row");
    let (legacy_quality, legacy_count, new_count): (u8, i64, i64) = store
        .connection()
        .query_row(
            "SELECT quality,
                    (SELECT COUNT(*) FROM canonical_memory_event),
                    (SELECT COUNT(*) FROM canonical_memory_event_log)
             FROM canonical_memory_event WHERE event_id='review-race-conflict'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("winning quality");
    assert_eq!((legacy_count, new_count), (1, 1));
    assert_eq!(scoped.state.last_quality, Some(legacy_quality));
    assert_eq!(scoped.state.review_count, 1);
}

#[test]
fn legacy_event_failure_rolls_back_and_retry_recovers_after_reopen() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    let mut store = Store::open(&root).expect("initialize");
    let id = publish_knowledge(&mut store);
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_legacy_review_insert
             BEFORE INSERT ON canonical_memory_event
             WHEN NEW.event_id='fault-review'
             BEGIN SELECT RAISE(ABORT,'injected legacy review failure'); END;",
        )
        .expect("failure trigger");
    let meta = review_meta("fault-review");
    assert!(review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).is_err());
    let counts: (i64, i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_id='fault-review'),
                    (SELECT COUNT(*) FROM canonical_memory_event WHERE event_id='fault-review'),
                    (SELECT COUNT(*) FROM canonical_memory_state WHERE knowledge_id=?1),
                    (SELECT COUNT(*) FROM canonical_memory_review_state_v2 WHERE knowledge_id=?1)",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("rollback counts");
    assert_eq!(counts, (0, 0, 0, 0));

    store
        .connection()
        .execute("DROP TRIGGER fail_legacy_review_insert", [])
        .expect("drop trigger");
    review_memory_with_meta(&mut store, &id, 5, "dsh", None, &meta).expect("retry");
    drop(store);

    let mut reopened = Store::open(&root).expect("reopen");
    let replayed = review_memory_with_meta(&mut reopened, &id, 5, "dsh", None, &meta)
        .expect("post-commit response replay");
    assert_eq!(replayed.review_count, 1);
    let counts: (i64, i64) = reopened
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM canonical_memory_event),
                    (SELECT COUNT(*) FROM canonical_memory_event_log)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("replay counts");
    assert_eq!(counts, (1, 1));
}

#[test]
fn two_harnesses_have_independent_scoped_sm2() {
    let (_directory, mut store) = store();
    let id = publish_knowledge(&mut store);
    review_memory_with_meta(
        &mut store,
        &id,
        5,
        "harness-a",
        None,
        &review_meta("review-a"),
    )
    .expect("review a");
    review_memory_with_meta(
        &mut store,
        &id,
        5,
        "harness-b",
        None,
        &review_meta("review-b"),
    )
    .expect("review b");

    for harness in ["harness-a", "harness-b"] {
        let state = MemoryService::new(&store)
            .scoped_state(&id, &MemoryScope::harness(harness).expect("scope"))
            .expect("scoped state")
            .expect("scoped row");
        assert_eq!(state.state.review_count, 1);
        assert_eq!(state.state.repetitions, 1);
        assert_eq!(state.state.interval_days, 1);
    }
    let legacy = MemoryService::new(&store)
        .state(&id)
        .expect("legacy state")
        .expect("legacy row");
    assert_eq!(legacy.review_count, 2);
    assert_eq!(legacy.repetitions, 2);
}

#[test]
fn quality_zero_is_a_low_review_not_retirement() {
    let (_directory, mut store) = store();
    let id = publish_knowledge(&mut store);
    review_memory_with_meta(&mut store, &id, 0, "dsh", None, &review_meta("low-review"))
        .expect("low quality review");

    let scoped = MemoryService::new(&store)
        .scoped_state(&id, &MemoryScope::harness("dsh").expect("scope"))
        .expect("scoped state")
        .expect("scoped row");
    assert_eq!(scoped.state.last_quality, Some(0));
    assert_eq!(scoped.state.repetitions, 0);
    assert_eq!(scoped.review_status, ReviewStatus::Scheduled);

    let kind: String = store
        .connection()
        .query_row(
            "SELECT event_kind FROM canonical_memory_event_log WHERE event_id='low-review'",
            [],
            |row| row.get(0),
        )
        .expect("event kind");
    assert_eq!(kind, "reviewed");
}

#[test]
fn retire_and_restore_preserve_due_at_and_canonical_lifecycle() {
    let (_directory, mut store) = store();
    let id = publish_knowledge(&mut store);
    let scope = MemoryScope::harness("dsh").expect("scope");
    review_memory_with_meta(
        &mut store,
        &id,
        5,
        "dsh",
        None,
        &review_meta("review-before-retire"),
    )
    .expect("review");
    let before = MemoryService::new(&store)
        .scoped_state(&id, &scope)
        .expect("scoped state")
        .expect("scoped row");
    assert_eq!(
        MemoryService::new(&store)
            .due_scoped(&scope, 10)
            .expect("due")
            .len(),
        1
    );

    let retired = retire_review(
        &mut store,
        &id,
        &scope,
        "retire-review",
        Some("2026-01-02T00:00:00Z"),
    )
    .expect("retire review");
    assert_eq!(retired.review_status, ReviewStatus::Retired);
    assert_eq!(retired.state.due_at, before.state.due_at);
    assert!(MemoryService::new(&store)
        .due_scoped(&scope, 10)
        .expect("due after retire")
        .is_empty());

    let restored = restore_review(
        &mut store,
        &id,
        &scope,
        "restore-review",
        Some("2026-01-03T00:00:00Z"),
    )
    .expect("restore review");
    assert_eq!(restored.review_status, ReviewStatus::Scheduled);
    assert_eq!(restored.state.due_at, before.state.due_at);
    assert_eq!(
        MemoryService::new(&store)
            .due_scoped(&scope, 10)
            .expect("due")
            .len(),
        1
    );

    let lifecycle: String = store
        .connection()
        .query_row(
            "SELECT state FROM knowledge_object WHERE knowledge_id=?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .expect("canonical lifecycle");
    assert_eq!(lifecycle, "active");

    let events: Vec<(String, String)> = store
        .connection()
        .prepare(
            "SELECT event_kind,payload_json FROM canonical_memory_event_log
             WHERE event_id IN ('retire-review','restore-review') ORDER BY event_kind",
        )
        .expect("prepare events")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query events")
        .collect::<std::result::Result<Vec<_>, _>>()
        .expect("event rows");
    assert_eq!(events.len(), 2);
    for (_, payload) in events {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&payload).expect("json")["axis"],
            "review"
        );
    }
}

#[test]
fn unknown_scope_does_not_inherit_global_or_legacy_state() {
    let (_directory, mut store) = store();
    let id = publish_knowledge(&mut store);
    review_memory(&mut store, &id, 5, "dsh", None).expect("legacy review");
    let unknown = MemoryScope::harness("other").expect("other scope");
    assert!(MemoryService::new(&store)
        .scoped_state(&id, &unknown)
        .expect("unknown scoped state")
        .is_none());
    assert!(retire_review(&mut store, &id, &unknown, "unknown-retire", None).is_err());
    assert!(restore_review(&mut store, &id, &unknown, "unknown-restore", None).is_err());
}

fn create_v32_database(root: &std::path::Path, reviewed_at: &str) {
    let connection = Connection::open(root.join("gswiki.db")).expect("raw v32 database");
    connection
        .execute_batch(
            "CREATE TABLE canonical_memory_state (
                knowledge_id TEXT PRIMARY KEY,
                ease REAL NOT NULL DEFAULT 2.5,
                interval_days INTEGER NOT NULL DEFAULT 0,
                repetitions INTEGER NOT NULL DEFAULT 0,
                due_at TEXT NOT NULL,
                last_reviewed_at TEXT,
                last_quality INTEGER,
                importance REAL NOT NULL DEFAULT 0.5,
                review_count INTEGER NOT NULL DEFAULT 0,
                access_count INTEGER NOT NULL DEFAULT 0,
                last_accessed_at TEXT,
                last_harness_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE canonical_memory_event (
                event_id TEXT PRIMARY KEY,
                knowledge_id TEXT NOT NULL,
                harness_id TEXT NOT NULL,
                quality INTEGER NOT NULL,
                previous_ease REAL NOT NULL,
                next_ease REAL NOT NULL,
                previous_interval_days INTEGER NOT NULL,
                next_interval_days INTEGER NOT NULL,
                reviewed_at TEXT NOT NULL
            );
            PRAGMA user_version = 32;",
        )
        .expect("v32 schema");
    connection
        .execute(
            "INSERT INTO canonical_memory_event(
                event_id,knowledge_id,harness_id,quality,previous_ease,next_ease,
                previous_interval_days,next_interval_days,reviewed_at
             ) VALUES ('legacy-review','kno_legacy',' dsh ',4,2.5,2.5,0,1,?1)",
            [reviewed_at],
        )
        .expect("legacy review");
    connection
        .execute(
            "INSERT INTO canonical_memory_state(
                knowledge_id,interval_days,repetitions,due_at,last_reviewed_at,last_quality,
                review_count,created_at,updated_at
             ) VALUES ('kno_legacy',1,1,?1,?2,4,1,?2,?2)",
            params![T0, reviewed_at],
        )
        .expect("legacy state");
}

#[test]
fn v32_upgrade_backfills_events_without_inventing_scoped_sm2() {
    let directory = tempdir().expect("tempdir");
    create_v32_database(directory.path(), T0);
    let store = Store::open(directory.path()).expect("upgrade v32");
    let version: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("schema version");
    assert_eq!(version, 36);

    let (revision, occurred, recorded, scope_type, scope_id): (
        Option<String>,
        String,
        String,
        String,
        String,
    ) = store
        .connection()
        .query_row(
            "SELECT revision_id,occurred_at,recorded_at,scope_type,scope_id
             FROM canonical_memory_event_log WHERE event_id='legacy-review'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("backfilled event");
    assert_eq!(revision, None);
    assert_eq!(occurred, T0);
    assert_eq!(recorded, T0);
    assert_eq!(scope_type, "harness");
    assert_eq!(scope_id, "dsh");
    let payload: String = store
        .connection()
        .query_row(
            "SELECT payload_json FROM canonical_memory_event_log WHERE event_id='legacy-review'",
            [],
            |row| row.get(0),
        )
        .expect("legacy payload");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).expect("json")["harness_id"],
        "dsh"
    );

    let scoped_count: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_review_state_v2",
            [],
            |row| row.get(0),
        )
        .expect("scoped count");
    assert_eq!(scoped_count, 0);
    let access_table: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type='table' AND name='canonical_memory_access_state'",
            [],
            |row| row.get(0),
        )
        .expect("access table");
    assert_eq!(access_table, 1);
    drop(store);

    let reopened = Store::open_read_only(directory.path()).expect("read-only reopen");
    let count: i64 = reopened
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .expect("read-only event count");
    assert_eq!(count, 1);
}

#[test]
fn legacy_review_replay_is_recognized_without_mixing_harness_identity() {
    let directory = tempdir().expect("tempdir");
    create_v32_database(directory.path(), T0);
    let mut store = Store::open(directory.path()).expect("upgrade v32");
    let id = KnowledgeId::from_value("kno_legacy").expect("legacy knowledge id");
    CanonicalEngine::new(&mut store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: "Legacy review".into(),
                aliases: vec![],
                summary: "legacy replay fixture".into(),
            },
            None,
            CommandControl::new("test", "publish", "legacy-replay-publish"),
        )
        .expect("publish legacy object");

    let replayed = review_memory_with_meta(
        &mut store,
        &id,
        4,
        " DSH ",
        None,
        &review_meta("legacy-review"),
    )
    .expect("legacy replay must be recognized");
    assert_eq!(replayed.review_count, 1);
    assert!(review_memory_with_meta(
        &mut store,
        &id,
        4,
        "other-harness",
        None,
        &review_meta("legacy-review")
    )
    .is_err());

    let (legacy_harness, legacy_events, new_events, scoped_count): (String, i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT harness_id,
                    (SELECT COUNT(*) FROM canonical_memory_event),
                    (SELECT COUNT(*) FROM canonical_memory_event_log),
                    (SELECT COUNT(*) FROM canonical_memory_review_state_v2)
             FROM canonical_memory_event WHERE event_id='legacy-review'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("legacy audit");
    assert_eq!(legacy_harness, " dsh ");
    assert_eq!((legacy_events, new_events, scoped_count), (1, 1, 0));
}

#[test]
fn failed_v32_upgrade_rolls_back_schema_and_version() {
    let directory = tempdir().expect("tempdir");
    create_v32_database(directory.path(), "not-a-timestamp");
    assert!(Store::open(directory.path()).is_err());

    let connection =
        Connection::open(directory.path().join("gswiki.db")).expect("inspect rollback");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version after rollback");
    assert_eq!(version, 32);
    let table_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type='table' AND name='canonical_memory_event_log'",
            [],
            |row| row.get(0),
        )
        .expect("table after rollback");
    assert_eq!(table_count, 0);
}
