#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integration tests for the capture → consolidate → dimension pipeline.
//!
//! These cover the write path an agent actually uses: record an observation,
//! corroborate it, promote it, then find it through normal search with trust and
//! time dimensions attached.

use gswiki_engine::{
    capture, consolidate, list_captures, load_signal, rebuild_signals, resolve_identity, timeline,
    CaptureInput, CaptureKind, Store,
};
use tempfile::tempdir;

fn store() -> (tempfile::TempDir, Store) {
    let directory = tempdir().expect("tempdir");
    let store = Store::open(directory.path()).expect("open store");
    (directory, store)
}

fn input(content: &str, kind: CaptureKind, subject: &str) -> CaptureInput {
    CaptureInput {
        harness_id: "test-harness".into(),
        session_id: Some("s1".into()),
        kind,
        content: content.into(),
        subject: Some(subject.into()),
        tags: vec!["test".into()],
        source_ref: Some("tests/capture.rs".into()),
        confidence: Some(0.8),
    }
}

#[test]
fn capture_is_idempotent_and_counts_corroboration() {
    let (_guard, mut store) = store();
    let first = capture::capture(
        &mut store,
        input(
            "readers are pooled at four connections",
            CaptureKind::Fact,
            "pooling",
        ),
    )
    .expect("first capture");
    assert!(!first.deduplicated);
    assert_eq!(first.corroborations, 1);

    // Same content, punctuation and casing differences collapse to one record.
    let second = capture::capture(
        &mut store,
        input(
            "Readers  are pooled at four connections",
            CaptureKind::Fact,
            "pooling",
        ),
    )
    .expect("second capture");
    assert!(second.deduplicated);
    assert_eq!(second.capture_id, first.capture_id);
    assert_eq!(second.corroborations, 2);
}

#[test]
fn capture_without_subject_still_promotes() {
    // 回归：subject 曾是晋升的隐性必填项——缺省的捕获永远停在暂存区，
    // 结算报告只有 skipped 计数，记忆闭环静默断链。现在捕获时从内容派生名称。
    let (_guard, mut store) = store();
    let mut anonymous = input(
        "deploys must run the full ci script before shipping",
        CaptureKind::Decision,
        "unused",
    );
    anonymous.subject = None;
    capture::capture(&mut store, anonymous).expect("capture without subject");

    let staged = list_captures(&store, None, Some("pending"), 10).expect("list");
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].subject.as_deref(),
        Some("deploys must run the full ci s"),
        "subject is derived from the first content line, truncated at 30 chars",
    );

    // Decision threshold is one corroboration, so the derived subject promotes.
    let report = consolidate::consolidate(&mut store, false).expect("consolidate");
    assert_eq!(report.promoted, 1);
    assert_eq!(report.skipped, 0);
}

#[test]
fn capture_rejects_too_short_content() {
    let (_guard, mut store) = store();
    let error = capture::capture(&mut store, input("短", CaptureKind::Fact, "x"));
    assert!(error.is_err(), "short content must be rejected");
}

#[test]
fn capture_requires_bounded_confidence() {
    let (_guard, mut store) = store();
    let mut bad = input(
        "a sufficiently long observation for the store",
        CaptureKind::Fact,
        "x",
    );
    bad.confidence = Some(1.5);
    assert!(capture::capture(&mut store, bad).is_err());
}

#[test]
fn consolidation_promotes_only_corroborated_captures() {
    let (_guard, mut store) = store();
    // A gotcha needs two corroborations before promotion.
    capture::capture(
        &mut store,
        input(
            "the proxy intercepts loopback traffic by default",
            CaptureKind::Gotcha,
            "proxy gotcha",
        ),
    )
    .expect("first");

    let preview = consolidate::consolidate(&mut store, true).expect("dry run");
    assert_eq!(preview.promoted, 0, "one corroboration is not enough");

    capture::capture(
        &mut store,
        input(
            "the proxy intercepts loopback traffic by default",
            CaptureKind::Gotcha,
            "proxy gotcha",
        ),
    )
    .expect("second");

    let report = consolidate::consolidate(&mut store, false).expect("consolidate");
    assert_eq!(report.promoted, 1);

    let promoted = list_captures(&store, None, Some("promoted"), 10).expect("list");
    assert_eq!(promoted.len(), 1);
    assert!(promoted[0].knowledge_id.is_some());
}

#[test]
fn consolidation_is_retryable() {
    let (_guard, mut store) = store();
    capture::capture(
        &mut store,
        input(
            "decisions must be recorded with their rationale",
            CaptureKind::Decision,
            "decision policy",
        ),
    )
    .expect("capture");
    let first = consolidate::consolidate(&mut store, false).expect("first run");
    assert_eq!(first.promoted, 1);
    // Re-running must not publish a duplicate object.
    let second = consolidate::consolidate(&mut store, false).expect("second run");
    assert_eq!(second.promoted, 0);
}

#[test]
fn promoted_capture_carries_evidence_and_signal() {
    let (_guard, mut store) = store();
    capture::capture(
        &mut store,
        input(
            "the embedding service runs on port 5101",
            CaptureKind::Fact,
            "embedding service",
        ),
    )
    .expect("capture");
    capture::capture(
        &mut store,
        input(
            "the embedding service runs on port 5101",
            CaptureKind::Fact,
            "embedding service",
        ),
    )
    .expect("capture");

    consolidate::consolidate(&mut store, false).expect("consolidate");
    rebuild_signals(&mut store).expect("signals");

    let promoted = list_captures(&store, None, Some("promoted"), 10).expect("list");
    let knowledge_id = promoted[0]
        .knowledge_id
        .as_deref()
        .expect("promoted id should be recorded");

    let signal = load_signal(&store, knowledge_id).expect("signal lookup");
    assert!(signal.is_some(), "promoted object needs a signal row");
}

#[test]
fn signals_classify_structural_versus_semantic_relations() {
    let (_guard, mut store) = store();
    let report = rebuild_signals(&mut store).expect("signals");
    // An empty store has no relations, but the report must be well formed.
    assert_eq!(report.signals, 0);
    assert_eq!(report.semantic_relations, 0);
}

#[test]
fn timeline_excludes_future_records() {
    let (_guard, store) = store();
    let past = chrono::Utc::now() - chrono::Duration::days(1);
    let entries = timeline(&store, past, 10).expect("timeline");
    // Nothing was recorded before the store existed.
    assert!(entries.is_empty());
}

#[test]
fn identity_resolution_is_stable_without_redirects() {
    let (_guard, store) = store();
    let (resolved, redirected) = resolve_identity(&store, "kno_does_not_exist").expect("resolve");
    assert_eq!(resolved, "kno_does_not_exist");
    assert!(!redirected);
}

#[test]
fn self_merge_is_rejected() {
    let (_guard, mut store) = store();
    let id = gswiki_domain::KnowledgeId::new();
    assert!(consolidate::merge_objects(&mut store, &id, &id, "self").is_err());
}

#[test]
fn merge_records_redirect_and_resolves_old_id() {
    let (_guard, mut store) = store();
    let survivor = gswiki_domain::KnowledgeId::new();
    let duplicate = gswiki_domain::KnowledgeId::new();
    // Publish both objects so the FK-backed tables accept them.
    for (id, name) in [
        (&survivor, "survivor concept"),
        (&duplicate, "duplicate concept"),
    ] {
        gswiki_engine::CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                gswiki_domain::CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: "test".into(),
                },
                None,
                gswiki_engine::CommandControl::new("test", "fixture", &format!("fixture:{name}")),
            )
            .expect("publish");
    }
    consolidate::merge_objects(&mut store, &survivor, &duplicate, "duplicate title")
        .expect("merge");

    let (resolved, redirected) = resolve_identity(&store, duplicate.as_str()).expect("resolve");
    assert!(redirected);
    assert_eq!(resolved, survivor.as_str());
}

#[test]
fn document_topic_ids_are_stable() {
    let first = gswiki_engine::document_topic_id("doc_abc123").expect("derive id");
    let second = gswiki_engine::document_topic_id("doc_abc123").expect("derive id");
    let other = gswiki_engine::document_topic_id("doc_def456").expect("derive id");
    assert_eq!(first, second, "same document must map to the same topic");
    assert_ne!(first, other, "different documents must not collide");
}

#[test]
fn derivation_reports_empty_projection_without_error() {
    let (_guard, mut store) = store();
    let report = gswiki_engine::derive_document_relations(&mut store).expect("derive");
    assert_eq!(report.documents_linked, 0);
    assert_eq!(report.relations_created, 0);
}

#[test]
fn document_relations_are_derived_and_idempotent() {
    let (_guard, mut store) = store();
    // Publish a knowledge object and point a synthetic reading projection at it.
    let knowledge_id = gswiki_domain::KnowledgeId::new();
    gswiki_engine::CanonicalEngine::new(&mut store)
        .publish(
            knowledge_id.clone(),
            gswiki_domain::CanonicalPayload::Concept {
                name: "derived concept".into(),
                aliases: vec![],
                summary: "a concept that a document covers".into(),
            },
            None,
            gswiki_engine::CommandControl::new("test", "fixture", "fixture:derived-concept"),
        )
        .expect("publish");

    write_document(&store, "doc_test", "Test Document", &knowledge_id);

    let first = gswiki_engine::derive_document_relations(&mut store).expect("first derive");
    assert_eq!(first.documents_linked, 1);
    assert_eq!(first.relations_created, 1);

    let second = gswiki_engine::derive_document_relations(&mut store).expect("second derive");
    assert_eq!(
        second.relations_created, 0,
        "re-derivation must not duplicate"
    );
    assert_eq!(second.relations_existing, 1);
}

#[test]
fn derived_relation_is_classified_semantic() {
    let (_guard, mut store) = store();
    let knowledge_id = gswiki_domain::KnowledgeId::new();
    gswiki_engine::CanonicalEngine::new(&mut store)
        .publish(
            knowledge_id.clone(),
            gswiki_domain::CanonicalPayload::Concept {
                name: "traversable".into(),
                aliases: vec![],
                summary: "concept reachable from its document".into(),
            },
            None,
            gswiki_engine::CommandControl::new("test", "fixture", "fixture:traversable"),
        )
        .expect("publish");
    write_document(&store, "doc_semantic", "Semantic Doc", &knowledge_id);

    gswiki_engine::derive_document_relations(&mut store).expect("derive");
    let report = gswiki_engine::rebuild_signals(&mut store).expect("signals");
    assert!(
        report.semantic_relations >= 1,
        "DOCUMENTED_IN must not be classified as structural adjacency"
    );
}

/// Insert a minimal reading projection row pointing at a knowledge object.
fn write_document(
    store: &gswiki_engine::Store,
    document_id: &str,
    title: &str,
    knowledge_id: &gswiki_domain::KnowledgeId,
) {
    store
        .connection()
        .execute(
            "INSERT INTO canonical_document(
                document_id,source_path,title,summary,tags,section_count,char_count,quality,updated_at
             ) VALUES (?1,?2,?3,'test summary','',1,100,'ok',?4)",
            rusqlite::params![document_id, format!("/tmp/{document_id}.md"), title, "2026-01-01T00:00:00Z"],
        )
        .expect("insert document");
    store
        .connection()
        .execute(
            "INSERT INTO canonical_document_section(
                document_id,section_index,heading,content,knowledge_id
             ) VALUES (?1,0,'Section','body text',?2)",
            rusqlite::params![document_id, knowledge_id.as_str()],
        )
        .expect("insert section");
}
