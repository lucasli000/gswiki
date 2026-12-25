#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ParticipantTarget,
    RelationPayload, RoleParticipant, ValidInterval,
};
use gswiki_engine::memory_kind::{self, MemoryKind};
use gswiki_engine::{
    capture, consolidate, integrity, memory, memory_staging, rebuild_dimensions, rebuild_domains,
    rebuild_signals, CanonicalEngine, CaptureInput, CaptureKind, CommandControl, CommandReceipt,
    Store,
};
const CHILD_ROOT: &str = "C2_WRITER_EDGE_ROOT";
const CHILD_CASE: &str = "C2_WRITER_EDGE_CASE";
const CHILD_TEST: &str = "retrieval_writer_edge_child_process";

fn generation(store: &Store) -> u64 {
    store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key='retrieval_generation'",
            [],
            |row| row.get::<_, String>(0),
        )
        .expect("generation row")
        .parse()
        .expect("numeric generation")
}

fn id(value: &str) -> KnowledgeId {
    KnowledgeId::from_value(value).expect("knowledge id")
}

fn control(key: &str) -> CommandControl {
    CommandControl::new("c2-writer-edge", "synthetic writer edge", key)
}

fn concept(name: &str) -> CanonicalPayload {
    CanonicalPayload::Concept {
        name: name.into(),
        aliases: vec![],
        summary: format!("{name} body"),
    }
}

fn topic(name: &str) -> CanonicalPayload {
    CanonicalPayload::Topic {
        name: name.into(),
        description: format!("{name} navigation"),
    }
}

fn publish_at(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    payload: CanonicalPayload,
    key: &str,
) -> CommandReceipt {
    CanonicalEngine::new(store)
        .publish(knowledge_id.clone(), payload, None, control(key))
        .expect("publish")
}

fn publish_relation(store: &mut Store, subject: &KnowledgeId, object: &KnowledgeId) {
    publish_at(
        store,
        &id("kno_c2_noop_relation"),
        CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Relation,
            claim_text: None,
            relation: Some(RelationPayload {
                predicate_id: "depends_on".into(),
                participants: vec![
                    RoleParticipant {
                        role_id: "subject".into(),
                        ordinal: 0,
                        target: ParticipantTarget::Knowledge {
                            id: subject.clone(),
                            basis_revision: None,
                        },
                    },
                    RoleParticipant {
                        role_id: "object".into(),
                        ordinal: 1,
                        target: ParticipantTarget::Knowledge {
                            id: object.clone(),
                            basis_revision: None,
                        },
                    },
                ],
                strength: None,
                distribution: None,
            }),
            valid: ValidInterval::unknown(),
        }),
        "noop-relation",
    );
}

#[derive(Debug, Clone, Copy)]
enum ProjectionCase {
    Integrity,
    Signal,
    Domain,
    Relation,
}

fn setup_projection(case: ProjectionCase, store: &mut Store) {
    match case {
        ProjectionCase::Integrity => {
            publish_at(
                store,
                &id("kno_c2_noop_integrity"),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some(
                        "Effective integrity rows must survive a noop rebuild.".into(),
                    ),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                "noop-integrity",
            );
        }
        ProjectionCase::Signal => {
            publish_at(
                store,
                &id("kno_c2_noop_signal"),
                concept("Noop Signal"),
                "noop-signal",
            );
        }
        ProjectionCase::Domain => {
            let knowledge_id = id("kno_c2_noop_domain");
            publish_at(store, &knowledge_id, concept("Noop Domain"), "noop-domain");
            store
                .connection()
                .execute(
                    "INSERT INTO canonical_document(
                        document_id,source_path,title,summary,tags,section_count,
                        char_count,quality,updated_at
                     ) VALUES (
                        'doc_c2_noop','risk-control/noop.md','Noop Domain','','',1,20,'ok','2026-01-01T00:00:00Z'
                     )",
                    [],
                )
                .expect("document fixture");
            store
                .connection()
                .execute(
                    "INSERT INTO canonical_document_section(
                        document_id,section_index,heading,heading_level,content,knowledge_id
                     ) VALUES ('doc_c2_noop',0,'Noop Domain',2,'Risk control body.',?1)",
                    [knowledge_id.as_str()],
                )
                .expect("section fixture");
        }
        ProjectionCase::Relation => {
            let subject = id("kno_c2_noop_subject");
            let object = id("kno_c2_noop_object");
            publish_at(store, &subject, concept("Noop Subject"), "noop-subject");
            publish_at(store, &object, concept("Noop Object"), "noop-object");
            publish_relation(store, &subject, &object);
        }
    }
}

fn rebuild(case: ProjectionCase, store: &mut Store) -> u64 {
    match case {
        ProjectionCase::Integrity => integrity::rebuild(store).expect("integrity rebuild").claims,
        ProjectionCase::Signal => rebuild_signals(store).expect("signal rebuild").signals,
        ProjectionCase::Domain => rebuild_domains(store).expect("domain rebuild").assigned as u64,
        ProjectionCase::Relation => rebuild_dimensions(store).expect("relation rebuild"),
    }
}

fn projection_snapshot(store: &Store, case: ProjectionCase) -> Vec<String> {
    let sql = match case {
        ProjectionCase::Integrity => {
            "SELECT json_array(knowledge_id,computed_at) FROM canonical_claim_state ORDER BY knowledge_id"
        }
        ProjectionCase::Signal => {
            "SELECT json_array(knowledge_id,updated_at) FROM canonical_signal ORDER BY knowledge_id"
        }
        ProjectionCase::Domain => {
            "SELECT json_array(knowledge_id,domain,updated_at) FROM canonical_domain ORDER BY knowledge_id,domain"
        }
        ProjectionCase::Relation => {
            "SELECT json_array(relation_id,computed_at) FROM canonical_relation_dim ORDER BY relation_id"
        }
    };
    let mut statement = store.connection().prepare(sql).expect("snapshot query");
    statement
        .query_map([], |row| row.get(0))
        .expect("snapshot rows")
        .collect::<std::result::Result<Vec<_>, _>>()
        .expect("snapshot values")
}

macro_rules! projection_noop_tests {
    ($empty:ident, $repeat:ident, $case:ident) => {
        #[test]
        fn $empty() {
            let directory = tempfile::tempdir().expect("tempdir");
            let mut store = Store::open(directory.path()).expect("store");
            let before = generation(&store);
            assert_eq!(rebuild(ProjectionCase::$case, &mut store), 0);
            assert_eq!(
                generation(&store),
                before,
                "empty rebuild must not advance G"
            );
        }

        #[test]
        fn $repeat() {
            let directory = tempfile::tempdir().expect("tempdir");
            let mut store = Store::open(directory.path()).expect("store");
            setup_projection(ProjectionCase::$case, &mut store);
            let first = rebuild(ProjectionCase::$case, &mut store);
            assert!(first > 0);
            let before = generation(&store);
            let persisted = projection_snapshot(&store, ProjectionCase::$case);
            let second = rebuild(ProjectionCase::$case, &mut store);
            assert_eq!(second, first);
            assert_eq!(
                projection_snapshot(&store, ProjectionCase::$case),
                persisted,
                "noop rebuild must preserve persisted projection rows"
            );
            assert_eq!(
                generation(&store),
                before,
                "identical rebuild must not advance G"
            );
        }
    };
}

projection_noop_tests!(
    empty_integrity_rebuild_is_noop,
    repeat_integrity_rebuild_is_noop,
    Integrity
);
projection_noop_tests!(
    empty_signal_rebuild_is_noop,
    repeat_signal_rebuild_is_noop,
    Signal
);
projection_noop_tests!(
    empty_domain_rebuild_is_noop,
    repeat_domain_rebuild_is_noop,
    Domain
);
projection_noop_tests!(
    empty_relation_rebuild_is_noop,
    repeat_relation_rebuild_is_noop,
    Relation
);

#[derive(Debug, Clone, Copy)]
enum ChildCase {
    TopicParent,
    TopicMember,
    CapturePromote,
    ConsolidatePromote,
}

impl ChildCase {
    fn slug(self) -> &'static str {
        match self {
            Self::TopicParent => "topic_parent",
            Self::TopicMember => "topic_member",
            Self::CapturePromote => "capture_promote",
            Self::ConsolidatePromote => "consolidate_promote",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "topic_parent" => Self::TopicParent,
            "topic_member" => Self::TopicMember,
            "capture_promote" => Self::CapturePromote,
            "consolidate_promote" => Self::ConsolidatePromote,
            other => panic!("unknown child case {other}"),
        }
    }
}

fn setup_child(case: ChildCase, store: &mut Store) {
    match case {
        ChildCase::TopicParent => {
            publish_at(
                store,
                &id("kno_c2_topic_parent"),
                topic("Parent"),
                "topic-parent-fixture",
            );
            publish_at(
                store,
                &id("kno_c2_topic_child"),
                topic("Child"),
                "topic-child-fixture",
            );
        }
        ChildCase::TopicMember => {
            publish_at(
                store,
                &id("kno_c2_topic_member"),
                topic("Member Topic"),
                "topic-member-fixture",
            );
            publish_at(
                store,
                &id("kno_c2_topic_target"),
                concept("Member Target"),
                "topic-target-fixture",
            );
        }
        ChildCase::CapturePromote => {}
        ChildCase::ConsolidatePromote => {
            capture::capture(
                store,
                CaptureInput {
                    harness_id: "c2-harness".into(),
                    session_id: Some("c2-session".into()),
                    kind: CaptureKind::Decision,
                    content: "A normal consolidation promotes this decision exactly once.".into(),
                    subject: Some("C2 consolidation".into()),
                    tags: vec![],
                    source_ref: None,
                    confidence: Some(0.8),
                },
            )
            .expect("capture fixture");
        }
    }
}

fn run_child(case: ChildCase, store: &mut Store) {
    match case {
        ChildCase::TopicParent => {
            CanonicalEngine::new(store)
                .add_topic_parent(
                    id("kno_c2_topic_parent"),
                    id("kno_c2_topic_child"),
                    control("topic-parent-target"),
                )
                .expect("topic parent");
        }
        ChildCase::TopicMember => {
            CanonicalEngine::new(store)
                .add_topic_member(
                    id("kno_c2_topic_member"),
                    id("kno_c2_topic_target"),
                    control("topic-member-target"),
                )
                .expect("topic member");
        }
        ChildCase::CapturePromote => {
            memory::capture_and_promote(
                store,
                "c2-harness",
                &memory_staging::StagedEntry {
                    id: "c2-immediate-entry".into(),
                    kind: "fact".into(),
                    content: "An immediate staged fact must invalidate retrieval.".into(),
                    subject: Some("C2 immediate".into()),
                    tags: vec![],
                    session_id: Some("c2-session".into()),
                    created_at: String::new(),
                    harness_id: Some("c2-harness".into()),
                },
            )
            .expect("immediate promotion");
        }
        ChildCase::ConsolidatePromote => {
            assert_eq!(
                consolidate::consolidate(store, false)
                    .expect("consolidate")
                    .promoted,
                1
            );
        }
    }
}

fn spawn_child(case: ChildCase, root: &Path) {
    let output = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            CHILD_TEST,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ROOT, root)
        .env(CHILD_CASE, case.slug())
        .output()
        .expect("spawn child");
    let transcript = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "child failed: {transcript}");
    let marker = format!("C2_WRITER_EDGE_EXECUTED case={} pid=", case.slug());
    let line = transcript
        .lines()
        .find(|line| line.contains(&marker))
        .unwrap_or_else(|| panic!("missing child marker: {transcript}"));
    let pid: u32 = line
        .rsplit("pid=")
        .next()
        .and_then(|value| value.trim().parse().ok())
        .expect("child pid");
    assert_ne!(pid, std::process::id());
}

fn generation_child_case(case: ChildCase) {
    let directory = tempfile::tempdir().expect("tempdir");
    let mut writer = Store::open(directory.path()).expect("writer");
    let reader = Store::open(directory.path()).expect("reader");
    setup_child(case, &mut writer);
    let before = generation(&reader);
    spawn_child(case, directory.path());
    assert!(
        generation(&reader) > before,
        "{} must advance G",
        case.slug()
    );
    match case {
        ChildCase::TopicParent => assert_eq!(edge_count(&reader, "topic_parent"), 1),
        ChildCase::TopicMember => assert_eq!(edge_count(&reader, "topic_member"), 1),
        ChildCase::CapturePromote | ChildCase::ConsolidatePromote => {
            assert_eq!(edge_count(&reader, "knowledge_object"), 1)
        }
    }
}

fn edge_count(store: &Store, table: &str) -> i64 {
    store
        .connection()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("row count")
}

#[test]
#[ignore = "spawned with an explicit temporary root and child case"]
fn retrieval_writer_edge_child_process() {
    let root = PathBuf::from(std::env::var_os(CHILD_ROOT).expect("child root"));
    let case = ChildCase::parse(&std::env::var(CHILD_CASE).expect("child case"));
    let mut store = Store::open(root).expect("child store");
    run_child(case, &mut store);
    println!(
        "C2_WRITER_EDGE_EXECUTED case={} pid={}",
        case.slug(),
        std::process::id()
    );
}

macro_rules! child_generation_tests {
    ($name:ident, $case:ident) => {
        #[test]
        fn $name() {
            generation_child_case(ChildCase::$case);
        }
    };
}

child_generation_tests!(topic_parent_child_advances_generation, TopicParent);
child_generation_tests!(topic_member_child_advances_generation, TopicMember);
child_generation_tests!(
    capture_and_promote_child_advances_generation,
    CapturePromote
);
child_generation_tests!(
    consolidate_promote_child_advances_generation,
    ConsolidatePromote
);

#[test]
fn canonical_receipt_replays_do_not_advance_generation() {
    let directory = tempfile::tempdir().expect("tempdir");
    let mut store = Store::open(directory.path()).expect("store");
    let parent = id("kno_c2_replay_parent");
    let child = id("kno_c2_replay_child");
    let target = id("kno_c2_replay_target");
    let parent_receipt = publish_at(
        &mut store,
        &parent,
        topic("Replay Parent"),
        "replay-parent-publish",
    );
    publish_at(
        &mut store,
        &child,
        topic("Replay Child"),
        "replay-child-publish",
    );
    publish_at(
        &mut store,
        &target,
        concept("Replay Target"),
        "replay-target-publish",
    );

    let before = generation(&store);
    let replay = CanonicalEngine::new(&mut store)
        .publish(
            parent.clone(),
            topic("Replay Parent"),
            None,
            control("replay-parent-publish"),
        )
        .expect("publish replay");
    assert_eq!(replay, parent_receipt);
    assert_eq!(generation(&store), before);

    let parent_receipt = CanonicalEngine::new(&mut store)
        .add_topic_parent(parent.clone(), child.clone(), control("replay-parent-edge"))
        .expect("topic parent");
    let before = generation(&store);
    let replay = CanonicalEngine::new(&mut store)
        .add_topic_parent(parent.clone(), child, control("replay-parent-edge"))
        .expect("topic parent replay");
    assert_eq!(replay, parent_receipt);
    assert_eq!(generation(&store), before);

    let member_receipt = CanonicalEngine::new(&mut store)
        .add_topic_member(
            parent.clone(),
            target.clone(),
            control("replay-member-edge"),
        )
        .expect("topic member");
    let before = generation(&store);
    let replay = CanonicalEngine::new(&mut store)
        .add_topic_member(parent, target, control("replay-member-edge"))
        .expect("topic member replay");
    assert_eq!(replay, member_receipt);
    assert_eq!(generation(&store), before);
}

#[test]
fn identical_memory_kind_does_not_advance_generation() {
    let directory = tempfile::tempdir().expect("tempdir");
    let mut store = Store::open(directory.path()).expect("store");
    let knowledge_id = id("kno_c2_kind_noop");
    publish_at(
        &mut store,
        &knowledge_id,
        concept("Kind Noop"),
        "kind-noop-publish",
    );
    memory_kind::mark_kind(
        &store,
        knowledge_id.as_str(),
        MemoryKind::Semantic,
        Some("fact"),
        None,
        0.8,
    )
    .expect("initial kind");
    let before = generation(&store);
    memory_kind::mark_kind(
        &store,
        knowledge_id.as_str(),
        MemoryKind::Semantic,
        Some("fact"),
        None,
        0.8,
    )
    .expect("same kind");
    assert_eq!(generation(&store), before);
}

#[test]
fn immediate_promotion_redelivery_does_not_advance_generation() {
    let directory = tempfile::tempdir().expect("tempdir");
    let mut store = Store::open(directory.path()).expect("store");
    let entry = memory_staging::StagedEntry {
        id: "c2-immediate-replay".into(),
        kind: "fact".into(),
        content: "Redelivering an immediate entry must not invalidate again.".into(),
        subject: Some("C2 immediate replay".into()),
        tags: vec![],
        session_id: Some("c2-session".into()),
        created_at: String::new(),
        harness_id: Some("c2-harness".into()),
    };
    let first = memory::capture_and_promote(&mut store, "c2-harness", &entry)
        .expect("first immediate promotion");
    let before = generation(&store);
    let second = memory::capture_and_promote(&mut store, "c2-harness", &entry)
        .expect("immediate promotion replay");
    assert_eq!(second, first);
    assert_eq!(generation(&store), before);
}

#[test]
fn consolidate_without_new_promotion_does_not_advance_generation() {
    let directory = tempfile::tempdir().expect("tempdir");
    let mut store = Store::open(directory.path()).expect("store");
    setup_child(ChildCase::ConsolidatePromote, &mut store);
    assert_eq!(
        consolidate::consolidate(&mut store, false)
            .expect("first consolidate")
            .promoted,
        1
    );
    let before = generation(&store);
    let second = consolidate::consolidate(&mut store, false).expect("noop consolidate");
    assert_eq!(second.promoted, 0);
    assert_eq!(generation(&store), before);
}
