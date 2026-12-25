#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Synthetic coverage for the shared capture promotion and expiry contract.

use gswiki_domain::{CanonicalPayload, KnowledgeId};
use gswiki_engine::{
    capture, consolidate, memory, memory_kind, memory_staging, CanonicalEngine, CaptureInput,
    CaptureKind, CommandControl, Store,
};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn store() -> (tempfile::TempDir, Store) {
    let directory = tempdir().expect("tempdir");
    let store = Store::open(directory.path()).expect("open store");
    (directory, store)
}

fn race_normal_captures(root: &std::path::Path, content: &str) {
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let root = root.to_path_buf();
        let content = content.to_owned();
        let barrier = std::sync::Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            let mut store = Store::open(&root).expect("connection");
            barrier.wait();
            capture::capture(&mut store, input(&content, CaptureKind::Fact))
                .map_err(|error| error.to_string())
        }));
    }
    barrier.wait();
    for worker in workers {
        let result = worker.join().expect("worker join");
        assert!(result.is_ok(), "concurrent capture failed: {result:?}");
    }
}

fn race_staging_entries(root: &std::path::Path, entries: Vec<memory_staging::StagedEntry>) {
    let workers = entries.len();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(workers + 1));
    let mut handles = Vec::new();
    for entry in entries {
        let root = root.to_path_buf();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut store = Store::open(&root).expect("connection");
            barrier.wait();
            memory::capture_and_promote(&mut store, "test-harness", &entry)
                .map_err(|error| error.to_string())
        }));
    }
    barrier.wait();
    for handle in handles {
        let result = handle.join().expect("worker join");
        assert!(result.is_ok(), "concurrent settlement failed: {result:?}");
    }
}

fn input(content: &str, kind: CaptureKind) -> CaptureInput {
    CaptureInput {
        harness_id: "test-harness".into(),
        session_id: Some("session-1".into()),
        kind,
        content: content.into(),
        subject: Some("shared promotion".into()),
        tags: vec!["test".into()],
        source_ref: None,
        confidence: Some(0.8),
    }
}

fn staged(content: &str, kind: &str) -> memory_staging::StagedEntry {
    staged_with_id("staged-entry", content, kind)
}

fn staged_with_id(id: &str, content: &str, kind: &str) -> memory_staging::StagedEntry {
    memory_staging::StagedEntry {
        id: id.into(),
        kind: kind.into(),
        content: content.into(),
        subject: Some("shared promotion".into()),
        tags: vec!["test".into()],
        session_id: Some("session-1".into()),
        created_at: String::new(),
        harness_id: Some("test-harness".into()),
    }
}

fn semantic_knowledge_id(kind: &str, subject: &str, content: &str) -> KnowledgeId {
    let identity = serde_json::to_vec(&("capture-knowledge", 2_u8, kind, subject, content.trim()))
        .expect("semantic identity encoding");
    let hash = hex::encode(Sha256::digest(identity));
    KnowledgeId::from_value(format!("kno_capture_{}", &hash[..24])).expect("semantic identity")
}

fn legacy_content_knowledge_id(content: &str) -> KnowledgeId {
    let hash = hex::encode(Sha256::digest(content.trim().as_bytes()));
    KnowledgeId::from_value(format!("kno_capture_{}", &hash[..24])).expect("content identity")
}

fn legacy_capture_knowledge_id(capture_id: &str) -> KnowledgeId {
    let hash = hex::encode(Sha256::digest(capture_id.as_bytes()));
    KnowledgeId::from_value(format!("kno_capture_{}", &hash[..24])).expect("legacy identity")
}

fn settlement_command_id(capture_id: &str, entry_id: &str) -> String {
    let identity = serde_json::to_vec(&("staging.settlement", capture_id, entry_id))
        .expect("settlement identity");
    format!(
        "staging_settlement_{}",
        hex::encode(Sha256::digest(identity))
    )
}

fn write_settlement_intent(
    store: &Store,
    capture_id: &str,
    entry_id: &str,
    state: &str,
    increment: bool,
) {
    let command_id = settlement_command_id(capture_id, entry_id);
    let detail = serde_json::json!({
        "version": 1,
        "capture_id": capture_id,
        "increment": increment,
    })
    .to_string();
    store
        .connection()
        .execute(
            "INSERT INTO command_intent(command_id,kind,state,detail_json,created_at,updated_at)
             VALUES (?1,'staging.settlement',?2,?3,?4,?4)
             ON CONFLICT(command_id) DO UPDATE SET
                state=excluded.state,detail_json=excluded.detail_json,updated_at=excluded.updated_at",
            rusqlite::params![command_id, state, detail, chrono::Utc::now().to_rfc3339()],
        )
        .expect("settlement intent fixture");
}

fn promoted_id(store: &Store, capture_id: &str) -> KnowledgeId {
    let value: String = store
        .connection()
        .query_row(
            "SELECT knowledge_id FROM canonical_capture WHERE capture_id=?1",
            [capture_id],
            |row| row.get(0),
        )
        .expect("promoted knowledge id");
    KnowledgeId::from_value(value).expect("valid knowledge id")
}

fn backdate(store: &Store, capture_id: &str, created_at: &str, updated_at: &str) {
    store
        .connection()
        .execute(
            "UPDATE canonical_capture SET created_at=?2,updated_at=?3 WHERE capture_id=?1",
            rusqlite::params![capture_id, created_at, updated_at],
        )
        .expect("backdate capture");
}

fn status(store: &Store, capture_id: &str) -> String {
    store
        .connection()
        .query_row(
            "SELECT status FROM canonical_capture WHERE capture_id=?1",
            [capture_id],
            |row| row.get(0),
        )
        .expect("capture status")
}

fn assert_current_head_support(store: &Store, knowledge_id: &KnowledgeId) {
    let (head, supports): (String, i64) = store
        .connection()
        .query_row(
            "SELECT ko.head_revision,
                    (SELECT COUNT(*) FROM canonical_evidence_link el
                     WHERE el.subject_id=ko.knowledge_id
                       AND el.subject_revision=ko.head_revision
                       AND el.effect='supports')
             FROM knowledge_object ko WHERE ko.knowledge_id=?1",
            [knowledge_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("head and evidence");
    assert!(!head.is_empty());
    assert_eq!(supports, 1, "current head needs one supporting capture");
}

#[test]
fn staging_and_normal_consolidation_share_promotion_semantics() {
    let content = "  Shared promotion keeps one stable identity.  ";
    let (_staging_guard, mut staging_store) = store();
    memory_staging::stage(&staging_store, staged(content, "fact")).expect("stage");
    let flushed = memory_staging::flush(&mut staging_store, "test-harness").expect("flush");
    assert_eq!(flushed.flushed, 1);
    assert_eq!(flushed.failed, 0);

    let (_normal_guard, mut normal_store) = store();
    capture::capture(&mut normal_store, input(content, CaptureKind::Fact)).expect("first");
    capture::capture(&mut normal_store, input(content, CaptureKind::Fact)).expect("second");
    let report = consolidate::consolidate(&mut normal_store, false).expect("consolidate");
    assert_eq!(report.promoted, 1);
    let capture_id = capture::list_captures(&normal_store, None, Some("promoted"), 1)
        .expect("promoted capture")[0]
        .capture_id
        .clone();

    let staging_id = KnowledgeId::from_value(&flushed.knowledge_ids[0]).expect("staging id");
    let normal_id = promoted_id(&normal_store, &capture_id);
    let expected_id = semantic_knowledge_id("fact", "shared promotion", content);
    assert_eq!(staging_id, expected_id);
    assert_eq!(normal_id, expected_id);

    let staging_payload = CanonicalEngine::new(&mut staging_store)
        .load(&staging_id)
        .expect("staging payload")
        .payload;
    let normal_payload = CanonicalEngine::new(&mut normal_store)
        .load(&normal_id)
        .expect("normal payload")
        .payload;
    assert_eq!(
        serde_json::to_value(staging_payload).expect("staging json"),
        serde_json::to_value(normal_payload).expect("normal json")
    );
    assert_eq!(
        memory_kind::get_kind(&staging_store, staging_id.as_str()).expect("staging kind"),
        Some(memory_kind::MemoryKind::Semantic)
    );
    assert_eq!(
        memory_kind::get_kind(&normal_store, normal_id.as_str()).expect("normal kind"),
        Some(memory_kind::MemoryKind::Semantic)
    );
    assert_current_head_support(&staging_store, &staging_id);
    assert_current_head_support(&normal_store, &normal_id);
}

#[test]
fn new_staging_identity_uses_versioned_semantics() {
    let (_guard, mut store) = store();
    let content = "  Legacy staging identity must remain stable.  ";
    let knowledge_id =
        memory::capture_and_promote(&mut store, "test-harness", &staged(content, "fact"))
            .expect("immediate promotion");
    assert_eq!(
        knowledge_id,
        semantic_knowledge_id("fact", "shared promotion", content).as_str()
    );
    assert_ne!(knowledge_id, legacy_content_knowledge_id(content).as_str());
}

#[test]
fn semantic_identity_separates_kinds_without_overwriting_memory_kind() {
    let (_guard, mut store) = store();
    let content = "The same words can represent two different capture kinds.";
    let fact = staged_with_id("fact-entry", content, "fact");
    let decision = staged_with_id("decision-entry", content, "decision");
    let fact_id =
        memory::capture_and_promote(&mut store, "test-harness", &fact).expect("fact promotion");
    let decision_id = memory::capture_and_promote(&mut store, "test-harness", &decision)
        .expect("decision promotion");

    assert_ne!(fact_id, decision_id);
    assert_eq!(
        fact_id,
        semantic_knowledge_id("fact", "shared promotion", content).as_str()
    );
    assert_eq!(
        decision_id,
        semantic_knowledge_id("decision", "shared promotion", content).as_str()
    );
    assert_eq!(
        memory_kind::get_kind(&store, &fact_id).expect("fact kind"),
        Some(memory_kind::MemoryKind::Semantic)
    );
    assert_eq!(
        memory_kind::get_kind(&store, &decision_id).expect("decision kind"),
        Some(memory_kind::MemoryKind::Episodic)
    );
}

#[test]
fn conflicting_subjects_are_rejected_without_mutating_captures() {
    let content = "The same observation cannot silently change its subject.";
    let (_normal_guard, mut normal_store) = store();
    let mut first_input = input(content, CaptureKind::Fact);
    first_input.subject = Some("subject A".into());
    capture::capture(&mut normal_store, first_input).expect("first normal capture");
    let mut conflicting_input = input(content, CaptureKind::Fact);
    conflicting_input.subject = Some("subject B".into());
    let error = capture::capture(&mut normal_store, conflicting_input)
        .expect_err("a conflicting normal subject must be rejected");
    assert!(error.to_string().contains("subject"));
    let pending =
        capture::list_captures(&normal_store, None, Some("pending"), 1).expect("normal pending");
    assert_eq!(pending[0].corroborations, 1);
    assert_eq!(pending[0].subject.as_deref(), Some("subject A"));

    let (_staging_guard, mut staging_store) = store();
    let mut first = staged_with_id("subject-a", content, "fact");
    first.subject = Some("subject A".into());
    memory::capture_and_promote(&mut staging_store, "test-harness", &first)
        .expect("first staging capture");
    let mut conflicting = staged_with_id("subject-b", content, "fact");
    conflicting.subject = Some("subject B".into());
    let error = memory::capture_and_promote(&mut staging_store, "test-harness", &conflicting)
        .expect_err("a conflicting staging subject must be rejected");
    assert!(error.to_string().contains("subject"));
    let (corroborations, subject): (i64, String) = staging_store
        .connection()
        .query_row(
            "SELECT corroborations,subject FROM canonical_capture",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("staging capture after conflict");
    assert_eq!(corroborations, 1);
    assert_eq!(subject, "subject A");
}

#[test]
fn normal_capture_concurrent_new_row_upserts_without_unique_errors() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    drop(Store::open(&root).expect("initialize store"));
    let content = "Two normal captures race to insert one new observation.";
    race_normal_captures(&root, content);

    let store = Store::open(&root).expect("verification connection");
    let (captures, corroborations): (i64, i64) = store
        .connection()
        .query_row(
            "SELECT COUNT(*),MAX(corroborations) FROM canonical_capture",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("new row race count");
    assert_eq!((captures, corroborations), (1, 2));
}

#[test]
fn normal_capture_concurrent_existing_row_increments_atomically() {
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    let mut store = Store::open(&root).expect("initialize store");
    let content = "Two normal captures race to corroborate an existing observation.";
    capture::capture(&mut store, input(content, CaptureKind::Fact)).expect("seed capture");
    drop(store);

    race_normal_captures(&root, content);
    let store = Store::open(&root).expect("verification connection");
    let (captures, corroborations): (i64, i64) = store
        .connection()
        .query_row(
            "SELECT COUNT(*),MAX(corroborations) FROM canonical_capture",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("existing row race count");
    assert_eq!((captures, corroborations), (1, 3));
}

#[test]
fn staging_entry_redelivery_is_idempotent_but_a_new_entry_corroborates() {
    let (_guard, mut store) = store();
    let first = staged_with_id(
        "settlement-a",
        "Staging settlement identity survives a post-promotion crash.",
        "fact",
    );
    let knowledge_id =
        memory::capture_and_promote(&mut store, "test-harness", &first).expect("first settlement");
    let replayed = memory::capture_and_promote(&mut store, "test-harness", &first)
        .expect("replay after staging deletion crashed");
    assert_eq!(replayed, knowledge_id);
    let corroborations: i64 = store
        .connection()
        .query_row("SELECT corroborations FROM canonical_capture", [], |row| {
            row.get(0)
        })
        .expect("count after replay");
    assert_eq!(
        corroborations, 1,
        "the same entry must not corroborate twice"
    );

    let second = staged_with_id("settlement-b", &first.content, "fact");
    memory::capture_and_promote(&mut store, "test-harness", &second)
        .expect("a different staging entry");
    memory::capture_and_promote(&mut store, "test-harness", &first)
        .expect("an older entry replay remains idempotent");
    memory::capture_and_promote(&mut store, "test-harness", &second)
        .expect("the second entry replay remains idempotent");
    let (corroborations, source_ref): (i64, String) = store
        .connection()
        .query_row(
            "SELECT corroborations,source_ref FROM canonical_capture",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("settlement identity");
    assert_eq!(corroborations, 2);
    assert_eq!(source_ref, "staging");
    assert!(!source_ref.contains("staging:"));
    let (intents, applied): (i64, i64) = store
        .connection()
        .query_row(
            "SELECT COUNT(*),SUM(state='applied') FROM command_intent
             WHERE kind='staging.settlement'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("settlement intents");
    assert_eq!((intents, applied), (2, 2));
}

#[test]
fn pending_settlement_replays_its_original_increment_decision_after_a_crash() {
    let (_guard, mut store) = store();
    let first = staged_with_id(
        "crash-first",
        "A pending settlement must survive the post-promotion crash window.",
        "fact",
    );
    memory::capture_and_promote(&mut store, "test-harness", &first).expect("first success");
    let capture_id: String = store
        .connection()
        .query_row("SELECT capture_id FROM canonical_capture", [], |row| {
            row.get(0)
        })
        .expect("capture id");

    // Recreate a crash after promotion but before finish. The capture is now
    // promoted, while the original decision was not to increment a new insert.
    write_settlement_intent(&store, &capture_id, "crash-first", "pending", false);
    memory::capture_and_promote(&mut store, "test-harness", &first)
        .expect("replay first crash window");
    let corroborations: i64 = store
        .connection()
        .query_row("SELECT corroborations FROM canonical_capture", [], |row| {
            row.get(0)
        })
        .expect("count after false replay");
    assert_eq!(corroborations, 1);
    let first_command = settlement_command_id(&capture_id, "crash-first");
    let (state, detail): (String, String) = store
        .connection()
        .query_row(
            "SELECT state,detail_json FROM command_intent WHERE command_id=?1",
            [&first_command],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("first intent after replay");
    assert_eq!(state, "applied");
    let detail: serde_json::Value = serde_json::from_str(&detail).expect("first detail");
    assert_eq!(detail["increment"], false);

    let second = staged_with_id("crash-second", &first.content, "fact");
    write_settlement_intent(&store, &capture_id, "crash-second", "pending", true);
    memory::capture_and_promote(&mut store, "test-harness", &second)
        .expect("replay second crash window");
    memory::capture_and_promote(&mut store, "test-harness", &first)
        .expect("older applied entry remains idempotent");
    memory::capture_and_promote(&mut store, "test-harness", &second)
        .expect("second applied entry remains idempotent");
    let corroborations: i64 = store
        .connection()
        .query_row("SELECT corroborations FROM canonical_capture", [], |row| {
            row.get(0)
        })
        .expect("count after true replay");
    assert_eq!(corroborations, 2);
    let second_command = settlement_command_id(&capture_id, "crash-second");
    let state: String = store
        .connection()
        .query_row(
            "SELECT state FROM command_intent WHERE command_id=?1",
            [&second_command],
            |row| row.get(0),
        )
        .expect("second intent after replay");
    assert_eq!(state, "applied");
}

#[test]
fn concurrent_same_entry_on_a_new_capture_counts_once() {
    const WORKERS: usize = 8;
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    drop(Store::open(&root).expect("initialize store"));
    let entries = (0..WORKERS)
        .map(|_| {
            staged_with_id(
                "same-new-entry",
                "The same entry races on a brand-new capture.",
                "fact",
            )
        })
        .collect();
    race_staging_entries(&root, entries);

    let store = Store::open(&root).expect("verification connection");
    let (captures, corroborations, applied): (i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT
                (SELECT COUNT(*) FROM canonical_capture),
                (SELECT MAX(corroborations) FROM canonical_capture),
                (SELECT COUNT(*) FROM command_intent
                 WHERE kind='staging.settlement' AND state='applied')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("same entry race counts");
    assert_eq!((captures, corroborations, applied), (1, 1, 1));
}

#[test]
fn concurrent_distinct_entries_on_a_pending_capture_each_corroborate() {
    const WORKERS: usize = 8;
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    drop(Store::open(&root).expect("initialize store"));
    let entries = (0..WORKERS)
        .map(|index| {
            staged_with_id(
                &format!("distinct-new-entry-{index}"),
                "Distinct entries race while the first capture is pending.",
                "fact",
            )
        })
        .collect();
    race_staging_entries(&root, entries);

    let store = Store::open(&root).expect("verification connection");
    let (captures, corroborations, applied): (i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT
                (SELECT COUNT(*) FROM canonical_capture),
                (SELECT MAX(corroborations) FROM canonical_capture),
                (SELECT COUNT(*) FROM command_intent
                 WHERE kind='staging.settlement' AND state='applied')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("distinct entry race counts");
    assert_eq!(
        (captures, corroborations, applied),
        (1, WORKERS as i64, WORKERS as i64)
    );
}

#[test]
fn concurrent_connections_settle_one_capture_without_unique_constraint_failures() {
    const WORKERS: usize = 8;
    let directory = tempdir().expect("tempdir");
    let root = directory.path().to_path_buf();
    drop(Store::open(&root).expect("initialize store"));
    let race = |entries: Vec<memory_staging::StagedEntry>| {
        let workers = entries.len();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(workers + 1));
        let mut handles = Vec::new();
        for entry in entries {
            let root = root.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut store = Store::open(&root).expect("connection");
                barrier.wait();
                memory::capture_and_promote(&mut store, "test-harness", &entry)
                    .map_err(|error| error.to_string())
            }));
        }
        barrier.wait();
        for handle in handles {
            let result = handle.join().expect("worker join");
            assert!(result.is_ok(), "concurrent settlement failed: {result:?}");
        }
    };

    let initial = (0..WORKERS)
        .map(|_| {
            staged_with_id(
                "concurrent-entry-0",
                "Eight connections race to settle the same observation.",
                "fact",
            )
        })
        .collect();
    race(initial);
    let store = Store::open(&root).expect("first verification connection");
    let corroborations: i64 = store
        .connection()
        .query_row("SELECT corroborations FROM canonical_capture", [], |row| {
            row.get(0)
        })
        .expect("initial count");
    assert_eq!(corroborations, 1, "the same entry has one settlement");
    drop(store);

    let later = (1..WORKERS)
        .map(|index| {
            staged_with_id(
                &format!("concurrent-entry-{index}"),
                "Eight connections race to settle the same observation.",
                "fact",
            )
        })
        .collect();
    race(later);
    let store = Store::open(&root).expect("verification connection");
    let (captures, corroborations, source_ref): (i64, i64, String) = store
        .connection()
        .query_row(
            "SELECT COUNT(*),MAX(corroborations),MAX(source_ref) FROM canonical_capture",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("concurrent capture");
    assert_eq!(captures, 1);
    assert_eq!(corroborations, WORKERS as i64);
    assert_eq!(source_ref, "staging");
    let applied: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM command_intent
             WHERE kind='staging.settlement' AND state='applied'",
            [],
            |row| row.get(0),
        )
        .expect("applied settlements");
    assert_eq!(applied, WORKERS as i64);
}

#[test]
fn promoted_legacy_content_identity_is_preserved() {
    let (_guard, mut store) = store();
    let entry = staged(
        "An old staging object must keep its content-only identity.",
        "fact",
    );
    let legacy_id = legacy_content_knowledge_id(&entry.content);
    CanonicalEngine::new(&mut store)
        .publish(
            legacy_id.clone(),
            CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
                form: gswiki_domain::AssertionForm::Claim,
                claim_text: Some(entry.content.clone()),
                relation: None,
                valid: gswiki_domain::ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("test", "legacy staging", "legacy-content-object"),
        )
        .expect("legacy staging object");
    store
        .connection()
        .execute(
            "INSERT INTO canonical_capture(
                capture_id,harness_id,session_id,kind,content,normalized,subject,tags,
                source_ref,confidence,status,corroborations,knowledge_id,created_at,updated_at
             ) VALUES (
                'cap_legacy_content','test-harness','session-1','fact',?1,?1,
                'shared promotion','test','staging',0.8,'promoted',1,?2,?3,?3
             )",
            rusqlite::params![
                entry.content,
                legacy_id.as_str(),
                chrono::Utc::now().to_rfc3339()
            ],
        )
        .expect("legacy promoted capture");

    let preserved = memory::capture_and_promote(&mut store, "test-harness", &entry)
        .expect("legacy staging replay");
    assert_eq!(preserved, legacy_id.as_str());
    let semantic_id = semantic_knowledge_id("fact", "shared promotion", &entry.content);
    let replacements: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id=?1",
            [semantic_id.as_str()],
            |row| row.get(0),
        )
        .expect("replacement count");
    assert_eq!(replacements, 0);
}

#[test]
fn immediate_staging_promotion_does_not_change_normal_thresholds() {
    let (_staging_guard, mut staging_store) = store();
    memory::capture_and_promote(
        &mut staging_store,
        "test-harness",
        &staged("A single staged fact promotes immediately.", "fact"),
    )
    .expect("immediate fact");

    let (_normal_guard, mut normal_store) = store();
    capture::capture(
        &mut normal_store,
        input(
            "A normal fact still needs corroboration.",
            CaptureKind::Fact,
        ),
    )
    .expect("first");
    let first = consolidate::consolidate(&mut normal_store, false).expect("first consolidate");
    assert_eq!(first.promoted, 0);
    capture::capture(
        &mut normal_store,
        input(
            "A normal fact still needs corroboration.",
            CaptureKind::Fact,
        ),
    )
    .expect("second");
    let second = consolidate::consolidate(&mut normal_store, false).expect("second consolidate");
    assert_eq!(second.promoted, 1);
}

#[test]
fn promotion_retry_reuses_the_object_head_and_evidence() {
    let (_guard, mut store) = store();
    let entry = staged(
        "Retrying promotion must not duplicate evidence.",
        "decision",
    );
    let first = memory::capture_and_promote(&mut store, "test-harness", &entry).expect("first");
    let second = memory::capture_and_promote(&mut store, "test-harness", &entry).expect("second");
    assert_eq!(first, second);

    let (objects, revisions, evidence, kinds): (i64, i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT
                (SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id=?1),
                (SELECT COUNT(*) FROM knowledge_revision WHERE knowledge_id=?1),
                (SELECT COUNT(*) FROM canonical_evidence_link WHERE subject_id=?1),
                (SELECT COUNT(*) FROM canonical_memory_kind WHERE knowledge_id=?1)",
            [&first],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("retry counts");
    assert_eq!(objects, 1);
    assert_eq!(revisions, 1);
    assert_eq!(evidence, 1);
    assert_eq!(kinds, 1);
    assert_current_head_support(&store, &KnowledgeId::from_value(first).expect("id"));
}

#[test]
fn failed_promotion_retry_does_not_count_as_new_corroboration() {
    let (_guard, mut store) = store();
    let entry = staged(
        "A failed promotion retry keeps the original corroboration count.",
        "fact",
    );
    let error = memory::capture_and_promote(&mut store, "bad harness", &entry)
        .expect_err("invalid SourceId must fail after Canonical publication");
    assert!(
        error.to_string().contains("SourceId"),
        "unexpected injection failure: {error}"
    );

    let (capture_id, capture_status, corroborations): (String, String, i64) = store
        .connection()
        .query_row(
            "SELECT capture_id,status,corroborations FROM canonical_capture",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("half-published capture");
    assert_eq!(capture_status, "pending");
    assert_eq!(corroborations, 1);
    let knowledge_id = semantic_knowledge_id("fact", "shared promotion", &entry.content);
    let (objects, revisions, evidence): (i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT
                (SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id=?1),
                (SELECT COUNT(*) FROM knowledge_revision WHERE knowledge_id=?1),
                (SELECT COUNT(*) FROM canonical_evidence_link WHERE subject_id=?1)",
            [knowledge_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("half-published counts");
    assert_eq!((objects, revisions, evidence), (1, 1, 0));

    store
        .connection()
        .execute(
            "UPDATE canonical_capture SET harness_id='test-harness' WHERE capture_id=?1",
            [&capture_id],
        )
        .expect("repair harness");
    let promoted = memory::capture_and_promote(&mut store, "test-harness", &entry)
        .expect("retry after repairing the harness");
    assert_eq!(promoted, knowledge_id.as_str());
    let (capture_status, corroborations): (String, i64) = store
        .connection()
        .query_row(
            "SELECT status,corroborations FROM canonical_capture WHERE capture_id=?1",
            [&capture_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("retried capture");
    assert_eq!(capture_status, "promoted");
    assert_eq!(
        corroborations, 1,
        "a failed attempt must not become extra corroboration"
    );
    assert_current_head_support(&store, &knowledge_id);

    let new_entry = staged_with_id("a-different-staging-entry", &entry.content, &entry.kind);
    let repeated = memory::capture_and_promote(&mut store, "test-harness", &new_entry)
        .expect("a new observation after successful promotion");
    assert_eq!(repeated, promoted);
    let corroborations: i64 = store
        .connection()
        .query_row(
            "SELECT corroborations FROM canonical_capture WHERE capture_id=?1",
            [&capture_id],
            |row| row.get(0),
        )
        .expect("corroboration after repeat");
    assert_eq!(corroborations, 2);
    let (objects, revisions, evidence): (i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT
                (SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id=?1),
                (SELECT COUNT(*) FROM knowledge_revision WHERE knowledge_id=?1),
                (SELECT COUNT(*) FROM canonical_evidence_link WHERE subject_id=?1)",
            [knowledge_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("counts after repeat");
    assert_eq!((objects, revisions, evidence), (1, 1, 1));
}

#[test]
fn partially_published_legacy_capture_identity_is_repaired() {
    let (_guard, mut store) = store();
    let captured = capture::capture(
        &mut store,
        input(
            "Legacy partial publication keeps its original id.",
            CaptureKind::Decision,
        ),
    )
    .expect("capture");
    let legacy_id = legacy_capture_knowledge_id(&captured.capture_id);
    let first = CanonicalEngine::new(&mut store)
        .publish(
            legacy_id.clone(),
            CanonicalPayload::Topic {
                name: "shared promotion".into(),
                description: "Legacy partial publication keeps its original id.".into(),
            },
            None,
            CommandControl::new("test", "legacy fixture", "legacy-fixture-1"),
        )
        .expect("first legacy revision");
    let head = first.head_revisions[0].revision_id.clone();
    CanonicalEngine::new(&mut store)
        .publish(
            legacy_id.clone(),
            CanonicalPayload::Topic {
                name: "shared promotion".into(),
                description: "Legacy partial publication keeps its original id.".into(),
            },
            Some(head),
            CommandControl::new("test", "legacy fixture", "legacy-fixture-2"),
        )
        .expect("second legacy revision");

    let report = consolidate::consolidate(&mut store, false).expect("repair");
    assert_eq!(report.promoted, 1);
    assert_eq!(promoted_id(&store, &captured.capture_id), legacy_id);
    assert_current_head_support(&store, &legacy_id);
    assert_eq!(
        memory_kind::get_kind(&store, legacy_id.as_str()).expect("memory kind"),
        Some(memory_kind::MemoryKind::Episodic)
    );
    let revisions = CanonicalEngine::new(&mut store)
        .revisions(&legacy_id)
        .expect("revisions");
    assert_eq!(revisions.len(), 2, "repair must not append a revision");
}

#[test]
fn pending_legacy_staging_assertions_keep_their_ids_for_fact_and_decision() {
    for (capture_kind, expected_memory_kind) in [
        (CaptureKind::Fact, memory_kind::MemoryKind::Semantic),
        (CaptureKind::Decision, memory_kind::MemoryKind::Episodic),
    ] {
        let (_guard, mut store) = store();
        let content = format!(
            "Pending legacy staging assertion repairs a {:?} capture.",
            capture_kind
        );
        for _ in 0..capture_kind.promotion_threshold() {
            let mut capture_input = input(&content, capture_kind);
            capture_input.source_ref = Some("staging".into());
            capture::capture(&mut store, capture_input).expect("legacy pending capture");
        }
        let legacy_id = legacy_content_knowledge_id(&content);
        CanonicalEngine::new(&mut store)
            .publish(
                legacy_id.clone(),
                CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
                    form: gswiki_domain::AssertionForm::Claim,
                    claim_text: Some(content.clone()),
                    relation: None,
                    valid: gswiki_domain::ValidInterval::unknown(),
                }),
                None,
                CommandControl::new(
                    "test",
                    "legacy staging assertion",
                    &format!("legacy-staging-{}", capture_kind.as_str()),
                ),
            )
            .expect("legacy assertion");

        let report = consolidate::consolidate(&mut store, false).expect("repair legacy staging");
        assert_eq!(report.promoted, 1);
        let promoted = capture::list_captures(&store, None, Some("promoted"), 1)
            .expect("promoted legacy staging")[0]
            .clone();
        assert_eq!(promoted.knowledge_id.as_deref(), Some(legacy_id.as_str()));
        let semantic_id =
            semantic_knowledge_id(capture_kind.as_str(), "shared promotion", &content);
        let replacements: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id=?1",
                [semantic_id.as_str()],
                |row| row.get(0),
            )
            .expect("semantic replacement count");
        assert_eq!(replacements, 0);
        assert_current_head_support(&store, &legacy_id);
        assert_eq!(
            memory_kind::get_kind(&store, legacy_id.as_str()).expect("legacy memory kind"),
            Some(expected_memory_kind)
        );
    }
}

#[test]
fn compatible_legacy_content_object_is_repaired_without_a_new_identity() {
    let (_guard, mut store) = store();
    let content = "A compatible legacy content object can finish promotion.";
    capture::capture(&mut store, input(content, CaptureKind::Reference)).expect("first");
    capture::capture(&mut store, input(content, CaptureKind::Reference)).expect("second");
    let legacy_id = legacy_content_knowledge_id(content);
    CanonicalEngine::new(&mut store)
        .publish(
            legacy_id.clone(),
            CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
                form: gswiki_domain::AssertionForm::Claim,
                claim_text: Some(content.into()),
                relation: None,
                valid: gswiki_domain::ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("test", "legacy content", "compatible-legacy-content"),
        )
        .expect("legacy object");

    let report = consolidate::consolidate(&mut store, false).expect("consolidate");
    assert_eq!(report.promoted, 1);
    let capture = capture::list_captures(&store, None, Some("promoted"), 1)
        .expect("promoted capture")[0]
        .clone();
    assert_eq!(capture.knowledge_id.as_deref(), Some(legacy_id.as_str()));
    assert_current_head_support(&store, &legacy_id);
}

#[test]
fn ambiguous_legacy_content_object_is_not_reused_across_kinds() {
    let (_guard, mut store) = store();
    let content = "A legacy content object has an ambiguous capture kind.";
    let legacy_id = legacy_content_knowledge_id(content);
    CanonicalEngine::new(&mut store)
        .publish(
            legacy_id.clone(),
            CanonicalPayload::Concept {
                name: "shared promotion".into(),
                aliases: Vec::new(),
                summary: content.into(),
            },
            None,
            CommandControl::new("test", "legacy fact", "ambiguous-legacy-content"),
        )
        .expect("legacy fact");
    store
        .connection()
        .execute(
            "INSERT INTO canonical_capture(
                capture_id,harness_id,kind,content,normalized,subject,status,
                corroborations,knowledge_id,created_at,updated_at
             ) VALUES (
                'cap_ambiguous','legacy-harness','fact',?1,?1,'shared promotion',
                'promoted',1,?2,?3,?3
             )",
            rusqlite::params![content, legacy_id.as_str(), chrono::Utc::now().to_rfc3339()],
        )
        .expect("legacy fact capture");
    memory_kind::mark_kind(
        &store,
        legacy_id.as_str(),
        memory_kind::MemoryKind::Semantic,
        Some("fact"),
        None,
        0.8,
    )
    .expect("legacy fact memory kind");
    capture::capture(&mut store, input(content, CaptureKind::Decision))
        .expect("new decision capture");

    let report = consolidate::consolidate(&mut store, false).expect("consolidate");
    assert_eq!(report.promoted, 1);
    let promoted = capture::list_captures(&store, Some("test-harness"), Some("promoted"), 1)
        .expect("decision capture")[0]
        .clone();
    let decision_id = semantic_knowledge_id("decision", "shared promotion", content);
    assert_eq!(promoted.knowledge_id.as_deref(), Some(decision_id.as_str()));
    assert_ne!(decision_id, legacy_id);
    assert_eq!(
        memory_kind::get_kind(&store, legacy_id.as_str()).expect("legacy kind"),
        Some(memory_kind::MemoryKind::Semantic)
    );
    assert_eq!(
        memory_kind::get_kind(&store, decision_id.as_str()).expect("decision kind"),
        Some(memory_kind::MemoryKind::Episodic)
    );
}

#[test]
fn already_promoted_capture_keeps_its_original_knowledge_id() {
    let (_guard, mut store) = store();
    let content = "An old promoted capture keeps its original identity.";
    let captured =
        capture::capture(&mut store, input(content, CaptureKind::Decision)).expect("capture");
    let legacy_id = legacy_capture_knowledge_id(&captured.capture_id);
    CanonicalEngine::new(&mut store)
        .publish(
            legacy_id.clone(),
            CanonicalPayload::Topic {
                name: "shared promotion".into(),
                description: content.into(),
            },
            None,
            CommandControl::new("test", "legacy fixture", "already-promoted"),
        )
        .expect("legacy object");
    store
        .connection()
        .execute(
            "UPDATE canonical_capture SET status='promoted',knowledge_id=?2 WHERE capture_id=?1",
            rusqlite::params![captured.capture_id, legacy_id.as_str()],
        )
        .expect("promoted fixture");

    let promoted =
        memory::capture_and_promote(&mut store, "test-harness", &staged(content, "decision"))
            .expect("staging retry");
    assert_eq!(promoted, legacy_id.as_str());
    let content_id = semantic_knowledge_id("decision", "shared promotion", content);
    let content_objects: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id=?1",
            [content_id.as_str()],
            |row| row.get(0),
        )
        .expect("content object count");
    assert_eq!(
        content_objects, 0,
        "the old object must not gain a replacement"
    );
}

#[test]
fn eligible_capture_survives_expiry_even_beyond_the_promotion_limit() {
    let (_guard, mut store) = store();
    for index in 0..101 {
        capture::capture(
            &mut store,
            input(
                &format!("Eligible decision number {index} survives expiration."),
                CaptureKind::Decision,
            ),
        )
        .expect("capture");
    }
    store
        .connection()
        .execute(
            "UPDATE canonical_capture SET created_at='2020-01-01T00:00:00Z',updated_at='2020-01-01T00:00:00Z'",
            [],
        )
        .expect("backdate all");

    let report = consolidate::consolidate(&mut store, false).expect("consolidate");
    assert_eq!(report.promoted, 100);
    assert_eq!(report.expired, 0);
    let (pending, expired): (i64, i64) = store
        .connection()
        .query_row(
            "SELECT
                (SELECT COUNT(*) FROM canonical_capture WHERE status='pending'),
                (SELECT COUNT(*) FROM canonical_capture WHERE status='expired')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("status counts");
    assert_eq!(pending, 1, "the capture beyond the limit remains eligible");
    assert_eq!(expired, 0);
}

#[test]
fn eligible_legacy_capture_derives_an_empty_subject_before_promotion() {
    let (_guard, mut store) = store();
    let content = "Legacy derived subject\nwith a longer observation body";
    store
        .connection()
        .execute(
            "INSERT INTO canonical_capture(
                capture_id,harness_id,kind,content,normalized,subject,status,
                corroborations,created_at,updated_at
             ) VALUES (
                'cap_empty_subject','test-harness','decision',?1,?1,NULL,
                'pending',1,?2,?2
             )",
            rusqlite::params![content, chrono::Utc::now().to_rfc3339()],
        )
        .expect("legacy empty subject");

    let report = consolidate::consolidate(&mut store, false).expect("consolidate");
    assert_eq!(report.promoted, 1);
    assert_eq!(report.skipped, 0);
    let promoted = capture::list_captures(&store, None, Some("promoted"), 1)
        .expect("promoted legacy")[0]
        .clone();
    assert_eq!(promoted.subject.as_deref(), Some("Legacy derived subject"));
    assert_eq!(
        promoted.knowledge_id.as_deref(),
        Some(semantic_knowledge_id("decision", "Legacy derived subject", content).as_str())
    );
}

#[test]
fn stale_eligible_legacy_capture_with_underivable_subject_expires() {
    let (_guard, store) = store();
    store
        .connection()
        .execute(
            "INSERT INTO canonical_capture(
                capture_id,harness_id,kind,content,normalized,subject,status,
                corroborations,created_at,updated_at
             ) VALUES (
                'cap_underivable','test-harness','decision','\n \t','',NULL,
                'pending',1,'2020-01-01T00:00:00Z','2020-01-01T00:00:00Z'
             )",
            [],
        )
        .expect("underivable legacy subject");

    assert_eq!(capture::expire_stale(&store, 30).expect("expire"), 1);
    assert_eq!(status(&store, "cap_underivable"), "expired");
}

#[test]
fn recent_corroboration_protects_an_old_capture_from_expiry() {
    let (_guard, mut store) = store();
    let captured = capture::capture(
        &mut store,
        input(
            "Recent corroboration keeps this observation alive.",
            CaptureKind::Fact,
        ),
    )
    .expect("capture");
    backdate(
        &store,
        &captured.capture_id,
        "2020-01-01T00:00:00Z",
        &chrono::Utc::now().to_rfc3339(),
    );
    assert_eq!(capture::expire_stale(&store, 30).expect("expire"), 0);
    assert_eq!(status(&store, &captured.capture_id), "pending");
}

#[test]
fn only_stale_captures_below_their_own_threshold_expire() {
    let (_guard, mut store) = store();
    let stale = capture::capture(
        &mut store,
        input("A stale uncorroborated fact expires.", CaptureKind::Fact),
    )
    .expect("stale");
    let eligible = capture::capture(
        &mut store,
        input("A corroborated fact remains eligible.", CaptureKind::Fact),
    )
    .expect("eligible first");
    capture::capture(
        &mut store,
        input("A corroborated fact remains eligible.", CaptureKind::Fact),
    )
    .expect("eligible second");
    for capture_id in [&stale.capture_id, &eligible.capture_id] {
        backdate(
            &store,
            capture_id,
            "2020-01-01T00:00:00Z",
            "2020-01-01T00:00:00Z",
        );
    }

    assert_eq!(capture::expire_stale(&store, 30).expect("expire"), 1);
    assert_eq!(status(&store, &stale.capture_id), "expired");
    assert_eq!(status(&store, &eligible.capture_id), "pending");
}

#[test]
fn consolidation_dry_run_does_not_write_promotion_or_expiry() {
    let (_guard, mut store) = store();
    let eligible = capture::capture(
        &mut store,
        input(
            "A dry run leaves an eligible decision pending.",
            CaptureKind::Decision,
        ),
    )
    .expect("eligible");
    let stale = capture::capture(
        &mut store,
        input("A dry run leaves a stale fact pending.", CaptureKind::Fact),
    )
    .expect("stale");
    for capture_id in [&eligible.capture_id, &stale.capture_id] {
        backdate(
            &store,
            capture_id,
            "2020-01-01T00:00:00Z",
            "2020-01-01T00:00:00Z",
        );
    }

    let report = consolidate::consolidate(&mut store, true).expect("dry run");
    assert_eq!(report.promoted, 1);
    assert_eq!(status(&store, &eligible.capture_id), "pending");
    assert_eq!(status(&store, &stale.capture_id), "pending");
    let objects: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM knowledge_object", [], |row| {
            row.get(0)
        })
        .expect("object count");
    assert_eq!(objects, 0);
}
