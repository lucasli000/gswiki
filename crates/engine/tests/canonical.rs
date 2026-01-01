#![allow(clippy::unwrap_used)]

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ObjectLifecycle,
    ParticipantTarget, RelationPayload, RoleParticipant, ValidInterval,
};
use gswiki_engine::{
    CanonicalEngine, CommandControl, CommandReceipt, IdentityResolution, PruneMode, Store,
};

fn id(value: &str) -> KnowledgeId {
    KnowledgeId::from_value(value).unwrap()
}

fn concept(name: &str) -> CanonicalPayload {
    CanonicalPayload::Concept {
        name: name.into(),
        aliases: vec![],
        summary: format!("{name} summary"),
    }
}

fn topic(name: &str) -> CanonicalPayload {
    CanonicalPayload::Topic {
        name: name.into(),
        description: format!("{name} navigation"),
    }
}

fn control(key: &str) -> CommandControl {
    CommandControl::new("integration-test", "verified semantic change", key)
}

fn publish(
    engine: &mut CanonicalEngine<'_>,
    knowledge_id: &KnowledgeId,
    payload: CanonicalPayload,
    key: &str,
) -> CommandReceipt {
    engine
        .publish(knowledge_id.clone(), payload, None, control(key))
        .unwrap()
}

fn relation(target: &KnowledgeId) -> CanonicalPayload {
    CanonicalPayload::Assertion(AssertionPayload {
        form: AssertionForm::Relation,
        claim_text: None,
        relation: Some(RelationPayload {
            predicate_id: "depends_on".into(),
            participants: vec![RoleParticipant {
                role_id: "dependency".into(),
                ordinal: 0,
                target: ParticipantTarget::Knowledge {
                    id: target.clone(),
                    basis_revision: None,
                },
            }],
            strength: None,
            distribution: None,
        }),
        valid: ValidInterval::unknown(),
    })
}

#[test]
fn publish_is_idempotent_and_optimistic() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let database = store.db_path();
    let mut engine = CanonicalEngine::new(&mut store);
    let concept_id = id("kno_publish_concept");
    let first = publish(&mut engine, &concept_id, concept("first"), "publish-1");
    let retry = engine
        .publish(
            concept_id.clone(),
            concept("first"),
            None,
            control("publish-1"),
        )
        .unwrap();
    assert_eq!(first, retry);
    assert_eq!(engine.revisions(&concept_id).unwrap().len(), 1);

    let second = engine
        .publish(
            concept_id.clone(),
            concept("second"),
            Some(first.head_revisions[0].revision_id.clone()),
            control("publish-2"),
        )
        .unwrap();
    let stale = engine.publish(
        concept_id.clone(),
        concept("stale"),
        Some(first.head_revisions[0].revision_id.clone()),
        control("publish-3"),
    );
    assert!(stale.is_err());
    let revisions = engine.revisions(&concept_id).unwrap();
    assert_eq!(revisions.len(), 2);
    assert!(revisions[0].recorded_to.is_some());
    assert!(revisions[1].recorded_to.is_none());
    assert_eq!(engine.load(&concept_id).unwrap().payload, concept("second"));
    assert!(second.commit_seq > first.commit_seq);

    drop(store);
    let connection = rusqlite::Connection::open(database).unwrap();
    let result = connection.execute(
        "UPDATE knowledge_revision SET payload_json = 'tampered' WHERE revision_no = 1",
        [],
    );
    assert!(result.is_err());
}

#[test]
fn relation_form_and_self_reference_are_guarded() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut engine = CanonicalEngine::new(&mut store);
    let target = id("kno_relation_target");
    publish(&mut engine, &target, concept("target"), "relation-target");
    let assertion = id("kno_relation_assertion");
    let published = publish(
        &mut engine,
        &assertion,
        relation(&target),
        "relation-publish",
    );
    let changed_form = engine.publish(
        assertion.clone(),
        CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Claim,
            claim_text: Some("different form".into()),
            relation: None,
            valid: ValidInterval::unknown(),
        }),
        Some(published.head_revisions[0].revision_id.clone()),
        control("relation-change-form"),
    );
    assert!(changed_form.is_err());

    let self_id = id("kno_relation_self");
    let self_reference = engine.publish(
        self_id.clone(),
        relation(&self_id),
        None,
        control("relation-self"),
    );
    assert!(self_reference.is_err());
}

#[test]
fn topic_parent_is_a_dag() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut engine = CanonicalEngine::new(&mut store);
    let a = id("kno_topic_a");
    let b = id("kno_topic_b");
    let c = id("kno_topic_c");
    publish(&mut engine, &a, topic("A"), "topic-a");
    publish(&mut engine, &b, topic("B"), "topic-b");
    publish(&mut engine, &c, topic("C"), "topic-c");
    engine
        .add_topic_parent(a.clone(), b.clone(), control("topic-ab"))
        .unwrap();
    engine
        .add_topic_parent(b.clone(), c.clone(), control("topic-bc"))
        .unwrap();
    assert_eq!(engine.topic_children(&a).unwrap(), vec![b.clone()]);
    assert_eq!(engine.topic_children(&b).unwrap(), vec![c.clone()]);
    assert!(engine.add_topic_parent(c, a, control("topic-ca")).is_err());
}

#[test]
fn merge_redirects_and_prune_preserves_tombstone() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut engine = CanonicalEngine::new(&mut store);
    let survivor = id("kno_merge_survivor");
    let merged = id("kno_merge_old");
    let survivor_head = publish(
        &mut engine,
        &survivor,
        concept("survivor"),
        "merge-survivor",
    );
    let merged_head = publish(&mut engine, &merged, concept("old alias"), "merge-old");
    let mut confirmation = control("merge-confirm");
    confirmation.confirmed_same_meaning = true;
    let receipt = engine
        .merge(
            survivor.clone(),
            merged.clone(),
            merged_head.head_revisions[0].revision_id.clone(),
            confirmation.clone(),
        )
        .unwrap();
    let retry = engine
        .merge(
            survivor.clone(),
            merged.clone(),
            merged_head.head_revisions[0].revision_id.clone(),
            confirmation,
        )
        .unwrap();
    assert_eq!(receipt, retry);
    assert_eq!(
        engine.resolve(&merged).unwrap(),
        IdentityResolution::Redirect {
            source: merged.clone(),
            target: survivor.clone(),
        }
    );
    assert!(engine
        .publish(
            merged.clone(),
            concept("cannot revise"),
            Some(merged_head.head_revisions[0].revision_id.clone()),
            control("merge-revise"),
        )
        .is_err());

    engine
        .prune(
            survivor.clone(),
            survivor_head.head_revisions[0].revision_id.clone(),
            PruneMode::Deprecated,
            control("prune-survivor"),
        )
        .unwrap();
    assert_eq!(
        engine.load(&survivor).unwrap().state,
        ObjectLifecycle::Deprecated
    );
    assert!(matches!(
        engine.resolve(&survivor).unwrap(),
        IdentityResolution::Tombstone { .. }
    ));
}

#[test]
fn split_requires_reference_disambiguation() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut engine = CanonicalEngine::new(&mut store);
    let original = id("kno_split_original");
    let head = publish(&mut engine, &original, concept("broad"), "split-original");
    let receipt = engine
        .split_prepare(
            original.clone(),
            vec![concept("left"), concept("right")],
            head.head_revisions[0].revision_id.clone(),
            control("split-prepare"),
        )
        .unwrap();
    assert_eq!(receipt.affected_objects.len(), 3);
    assert_eq!(
        engine.load(&original).unwrap().state,
        ObjectLifecycle::Draining
    );
    engine
        .split_finalize(
            original.clone(),
            head.head_revisions[0].revision_id.clone(),
            control("split-finalize"),
        )
        .unwrap();
    assert!(matches!(
        engine.resolve(&original).unwrap(),
        IdentityResolution::Tombstone {
            state: ObjectLifecycle::Split,
            ..
        }
    ));

    let referenced = id("kno_split_referenced");
    let referenced_head = publish(
        &mut engine,
        &referenced,
        concept("referenced"),
        "split-referenced",
    );
    let assertion = id("kno_split_reference_assertion");
    publish(
        &mut engine,
        &assertion,
        relation(&referenced),
        "split-reference-assertion",
    );
    engine
        .split_prepare(
            referenced.clone(),
            vec![concept("part one"), concept("part two")],
            referenced_head.head_revisions[0].revision_id.clone(),
            control("split-referenced-prepare"),
        )
        .unwrap();
    assert!(engine
        .split_finalize(
            referenced,
            referenced_head.head_revisions[0].revision_id.clone(),
            control("split-referenced-finalize"),
        )
        .is_err());
}
