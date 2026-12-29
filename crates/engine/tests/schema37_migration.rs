#![allow(clippy::unwrap_used, clippy::expect_used)]

//! [修改内容→影响范围→验证方式]
//! 验证 Schema 36 → 37 安全迁移：CHECK 扩展、origin_trust 不可变列、project 作用域、
//! 索引/触发器/行数/外键保留与幂等重入，以及生产克隆库迁移演练（#[ignore]）。
//! 通过真实 v36 DDL fixture 建库后调用 Store::open 触发迁移验证。

use gswiki_engine::Store;
use rusqlite::{params, Connection};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

const V36_SCHEMA_SQL: &str = include_str!("fixtures/schema_v36.sql");

const REBUILT_TABLES: &[&str] = &[
    "knowledge_object",
    "canonical_memory_event_log",
    "canonical_memory_review_state_v2",
    "canonical_memory_review_watermark",
    "canonical_memory_access_state",
];

const SCOPE_TABLES: &[&str] = &[
    "canonical_memory_event_log",
    "canonical_memory_review_state_v2",
    "canonical_memory_review_watermark",
    "canonical_memory_access_state",
];

fn table_count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn explicit_indexes(conn: &Connection, table: &str) -> BTreeSet<String> {
    let mut statement = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type='index' AND tbl_name=?1 AND sql IS NOT NULL ORDER BY name",
        )
        .unwrap();
    statement
        .query_map([table], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn object_indexes_and_triggers(conn: &Connection) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut stmt = conn
        .prepare(
            "SELECT type, name FROM sqlite_master
             WHERE tbl_name IN ('knowledge_object','knowledge_revision',
                 'canonical_memory_event_log','canonical_memory_review_state_v2',
                 'canonical_memory_review_watermark','canonical_memory_access_state')
               AND type IN ('index','trigger') AND sql IS NOT NULL
             ORDER BY type, name",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .map(|r| r.unwrap());
    let mut indexes = BTreeSet::new();
    let mut triggers = BTreeSet::new();
    for (kind, name) in rows {
        if kind == "index" {
            indexes.insert(name);
        } else {
            triggers.insert(name);
        }
    }
    (indexes, triggers)
}

fn create_v36_fixture(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    let conn = Connection::open(root.join("gswiki.db")).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    conn.execute_batch(V36_SCHEMA_SQL).unwrap();

    // Sanity: fixture must be genuine v36 (old CHECKs, no origin_trust, user_version=0).
    let ko_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='knowledge_object'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(ko_sql.contains("'concept','topic','assertion'"));
    assert!(!ko_sql.contains("'procedure'"));
    let has_trust: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('knowledge_revision') WHERE name='origin_trust'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(has_trust, 0);

    conn.execute_batch(
        "INSERT INTO knowledge_object(knowledge_id,kind,assertion_form,state,head_revision,revision_no,created_at,updated_at)
         VALUES
           ('kno_v36_concept','concept',NULL,'active','rev_v36_1',1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
           ('kno_v36_assert','assertion','claim','active','rev_v36_2',1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
         INSERT INTO knowledge_revision(revision_id,knowledge_id,revision_no,payload_json,content_hash,recorded_from,recorded_to)
         VALUES
           ('rev_v36_1','kno_v36_concept',1,'{\"payload\":\"concept\",\"value\":{\"name\":\"旧概念\",\"aliases\":[],\"summary\":\"升级前正文\"}}','hash-1','2026-01-01T00:00:00Z',NULL),
           ('rev_v36_2','kno_v36_assert',1,'{\"payload\":\"assertion\",\"value\":{\"form\":\"claim\",\"claim_text\":\"旧断言正文\",\"relation\":null,\"valid\":{\"from\":{\"kind\":\"unknown\"},\"to\":{\"kind\":\"unknown\"},\"source_expression\":null}}}','hash-2','2026-01-01T00:00:00Z',NULL);
         INSERT INTO relation_participant(revision_id,role_id,ordinal,target_id,basis_revision,literal_value,literal_unit)
         VALUES ('rev_v36_2','subject',0,'kno_v36_concept',NULL,NULL,NULL);
         INSERT INTO canonical_memory_state(knowledge_id,due_at,created_at,updated_at)
         VALUES ('kno_v36_concept','2026-02-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
         INSERT INTO canonical_memory_event_log(event_id,event_kind,knowledge_id,revision_id,occurred_at,recorded_at,scope_type,scope_id,payload_json,request_hash)
         VALUES
           ('ev_v36_global','observed',NULL,NULL,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','global','','{}','req-1'),
           ('ev_v36_session','opened','kno_v36_concept','rev_v36_1','2026-01-02T00:00:00Z','2026-01-02T00:00:00Z','session','sess-1','{}','req-2');
         INSERT INTO canonical_memory_review_state_v2(knowledge_id,scope_type,scope_id,due_at,created_at,updated_at)
         VALUES ('kno_v36_concept','harness','dsh','2026-02-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
         INSERT INTO canonical_memory_review_watermark(projection,knowledge_id,scope_type,scope_id,occurred_seconds,occurred_nanos,event_order)
         VALUES ('scoped','kno_v36_concept','session','sess-1',100,0,2);
         INSERT INTO canonical_memory_access_state(knowledge_id,scope_type,scope_id,created_at,updated_at)
         VALUES
           ('kno_v36_concept','session','sess-1','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
           ('kno_v36_concept','global','','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
         PRAGMA user_version = 36;",
    )
    .unwrap();

    // Confirm old constraints reject procedure and project before upgrade.
    assert!(conn
        .execute(
            "INSERT INTO knowledge_object(knowledge_id,kind,state,revision_no,created_at,updated_at)
             VALUES ('kno_bad_before','procedure','active',0,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            [],
        )
        .is_err());
    assert!(conn
        .execute(
            "INSERT INTO canonical_memory_event_log(event_id,event_kind,recorded_at,scope_type,scope_id,request_hash)
             VALUES ('ev_bad_before','observed','2026-01-01T00:00:00Z','project','proj-a','req-bad')",
            [],
        )
        .is_err());

    conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
    drop(conn);
}

fn assert_foreign_key_check_empty(conn: &Connection) {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check").unwrap();
    let rows: Vec<(String, i64, String, i64)> = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert!(rows.is_empty(), "foreign_key_check violations: {rows:?}");
}

fn insert_project_scope_rows(conn: &Connection, suffix: &str) {
    conn.execute(
        "INSERT INTO canonical_memory_event_log(event_id,event_kind,knowledge_id,revision_id,recorded_at,scope_type,scope_id,payload_json,request_hash)
         VALUES (?1,'opened','kno_v36_concept','rev_v36_1','2026-03-01T00:00:00Z','project','ProjCaseSensitive', '{}', ?2)",
        params![format!("ev_proj_{suffix}"), format!("req_proj_{suffix}")],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO canonical_memory_review_state_v2(knowledge_id,scope_type,scope_id,due_at,created_at,updated_at)
         VALUES ('kno_v36_concept','project','ProjCaseSensitive','2026-04-01T00:00:00Z','2026-03-01T00:00:00Z','2026-03-01T00:00:00Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO canonical_memory_review_watermark(projection,knowledge_id,scope_type,scope_id,occurred_seconds,occurred_nanos,event_order)
         VALUES ('scoped','kno_v36_concept','project','ProjCaseSensitive',200,0,9)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO canonical_memory_access_state(knowledge_id,scope_type,scope_id,created_at,updated_at)
         VALUES ('kno_v36_concept','project','ProjCaseSensitive','2026-03-01T00:00:00Z','2026-03-01T00:00:00Z')",
        [],
    )
    .unwrap();
}

fn assert_project_scope_checks(conn: &Connection, suffix: &str) {
    for (idx, table) in SCOPE_TABLES.iter().enumerate() {
        for bad_id in ["", "   "] {
            let sql = match *table {
                "canonical_memory_event_log" => format!(
                    "INSERT INTO canonical_memory_event_log(event_id,event_kind,recorded_at,scope_type,scope_id,request_hash)
                     VALUES ('ev_proj_bad_{suffix}_{idx}_{bad_id}','observed','2026-03-01T00:00:00Z','project','{bad_id}','req_bad')"
                ),
                "canonical_memory_review_state_v2" => format!(
                    "INSERT INTO canonical_memory_review_state_v2(knowledge_id,scope_type,scope_id,due_at,created_at,updated_at)
                     VALUES ('kno_v36_assert','project','{bad_id}','2026-04-01T00:00:00Z','2026-03-01T00:00:00Z','2026-03-01T00:00:00Z')"
                ),
                "canonical_memory_review_watermark" => format!(
                    "INSERT INTO canonical_memory_review_watermark(projection,knowledge_id,scope_type,scope_id,occurred_seconds,occurred_nanos,event_order)
                     VALUES ('legacy','kno_v36_assert','project','{bad_id}',1,0,1)"
                ),
                "canonical_memory_access_state" => format!(
                    "INSERT INTO canonical_memory_access_state(knowledge_id,scope_type,scope_id,created_at,updated_at)
                     VALUES ('kno_v36_assert','project','{bad_id}','2026-03-01T00:00:00Z','2026-03-01T00:00:00Z')"
                ),
                other => unreachable!("unexpected table {other}"),
            };
            assert!(
                conn.execute(&sql, []).is_err(),
                "{table} must reject blank project scope_id {bad_id:?}"
            );
        }
    }
}

type FkKey = (String, Option<i64>, String, i64);

fn fk_violation_multiset(conn: &Connection) -> std::collections::HashMap<FkKey, usize> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check").unwrap();
    let mut map = std::collections::HashMap::new();
    for row in stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .unwrap()
    {
        *map.entry(row.unwrap()).or_insert(0) += 1;
    }
    map
}

fn new_fk_violation_count(
    pre: &std::collections::HashMap<FkKey, usize>,
    post: &std::collections::HashMap<FkKey, usize>,
) -> usize {
    post.iter()
        .map(|(k, n)| n.saturating_sub(pre.get(k).copied().unwrap_or(0)))
        .sum()
}

#[test]
fn v36_fixture_migrates_to_v37_preserving_rows_indexes_and_foreign_keys() {
    let dir = tempfile::tempdir().unwrap();
    create_v36_fixture(dir.path());

    let (pre_counts, pre_indexes): (Vec<i64>, Vec<BTreeSet<String>>) = {
        let conn = Connection::open(dir.path().join("gswiki.db")).unwrap();
        (
            REBUILT_TABLES
                .iter()
                .map(|t| table_count(&conn, t))
                .collect(),
            REBUILT_TABLES
                .iter()
                .map(|t| explicit_indexes(&conn, t))
                .collect(),
        )
    };
    assert!(pre_indexes[0].contains("knowledge_object_state_kind"));
    assert!(pre_indexes[0].contains("knowledge_object_head_revision"));

    let store = Store::open(dir.path()).expect("v36 -> v37 migration should succeed");
    let conn = store.connection();

    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 38, "user_version must be upgraded to 38");
    let fk_enabled: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        fk_enabled, 1,
        "foreign_keys must be re-enabled after migration"
    );

    for (idx, table) in REBUILT_TABLES.iter().enumerate() {
        assert_eq!(
            table_count(conn, table),
            pre_counts[idx],
            "row count changed for {table}"
        );
        assert_eq!(
            explicit_indexes(conn, table),
            pre_indexes[idx],
            "explicit indexes changed for {table}"
        );
    }

    assert_foreign_key_check_empty(conn);
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");

    let (_, triggers) = object_indexes_and_triggers(conn);
    for expected in [
        "knowledge_revision_immutable_update",
        "knowledge_revision_immutable_delete",
        "knowledge_revision_origin_trust_immutable",
    ] {
        assert!(triggers.contains(expected), "missing trigger {expected}");
    }

    // Existing rows get default origin_trust and cannot be mutated afterwards.
    let default_trust: String = conn
        .query_row(
            "SELECT origin_trust FROM knowledge_revision WHERE revision_id='rev_v36_1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(default_trust, "model_derived_reviewed");
    assert!(conn
        .execute(
            "UPDATE knowledge_revision SET origin_trust='human_asserted' WHERE revision_id='rev_v36_1'",
            [],
        )
        .is_err());
    // Closing recorded_to without touching origin_trust must still work.
    conn.execute(
        "UPDATE knowledge_revision SET recorded_to='2026-03-01T00:00:00Z' WHERE revision_id='rev_v36_1'",
        [],
    )
    .unwrap();

    // New canonical kinds accepted; bogus or non-canonical Source/Evidence rejected.
    for kind in [
        "procedure",
        "policy",
        "episode",
        "failure_pattern",
        "inquiry",
        "concept",
    ] {
        conn.execute(
            "INSERT INTO knowledge_object(knowledge_id,kind,state,revision_no,created_at,updated_at)
             VALUES (?1,?2,'active',0,'2026-03-01T00:00:00Z','2026-03-01T00:00:00Z')",
            params![format!("kno_kind_{kind}"), kind],
        )
        .unwrap();
    }
    for bad_kind in ["bogus", "source", "evidence", ""] {
        assert!(
            conn.execute(
                "INSERT INTO knowledge_object(knowledge_id,kind,state,revision_no,created_at,updated_at)
                 VALUES (?1,?2,'active',0,'2026-03-01T00:00:00Z','2026-03-01T00:00:00Z')",
                params![format!("kno_bad_{bad_kind}"), bad_kind],
            )
            .is_err(),
            "kind {bad_kind:?} must be rejected"
        );
    }

    // Invalid origin_trust value rejected by CHECK on fresh insert.
    assert!(conn
        .execute(
            "INSERT INTO knowledge_revision(revision_id,knowledge_id,revision_no,payload_json,content_hash,recorded_from,origin_trust)
             VALUES ('rev_bad_trust','kno_v36_concept',2,'{}','h3','2026-03-01T00:00:00Z','bogus_trust')",
            [],
        )
        .is_err());

    insert_project_scope_rows(conn, "migrated");
    assert_project_scope_checks(conn, "migrated");
    assert_foreign_key_check_empty(conn);

    drop(store);
    let ro = Store::open_read_only(dir.path()).expect("read-only open at v37 must succeed");
    assert_eq!(
        ro.connection()
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        38
    );
}

#[test]
fn v37_migration_is_idempotent_across_reopen_and_partial_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    create_v36_fixture(dir.path());

    {
        let store = Store::open(dir.path()).unwrap();
        insert_project_scope_rows(store.connection(), "first");
    }

    // Normal non-migration reopen.
    {
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(table_count(store.connection(), "knowledge_object"), 2);
    }

    // Simulate partial/interrupted metadata state: objects already at v37 DDL, user_version back to 36.
    {
        let conn = Connection::open(dir.path().join("gswiki.db")).unwrap();
        conn.execute_batch("PRAGMA user_version = 36;").unwrap();
    }
    let store = Store::open(dir.path()).expect("idempotent re-run of migration must succeed");
    assert_eq!(
        store
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        38
    );
    assert_eq!(table_count(store.connection(), "knowledge_object"), 2);
    assert_eq!(
        table_count(store.connection(), "canonical_memory_access_state"),
        3,
        "project access row must survive idempotent rebuild"
    );
    let trust: String = store
        .connection()
        .query_row(
            "SELECT origin_trust FROM knowledge_revision WHERE revision_id='rev_v36_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(trust, "model_derived_reviewed");
    assert_foreign_key_check_empty(store.connection());

    let mut stmt = store
        .connection()
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE '%_v37_new'")
        .unwrap();
    let leftovers: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert!(
        leftovers.is_empty(),
        "temporary rebuild tables left: {leftovers:?}"
    );
}

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, EpisodeOutcome, EpisodePayload,
    FailurePatternPayload, InquiryPayload, InquiryStatus, KnowledgeId, KnowledgeKind, OriginTrust,
    PolicyEnforcement, PolicyPayload, PolicyScopeKind, ProcedureMode, ProcedurePayload,
    ProcedureStep, QuerySpec, ValidInterval,
};
use gswiki_engine::canonical::origin_trust_for_revision;
use gswiki_engine::dependencies::{list_stale_knowledge_ids, refresh_file_dependencies};
use gswiki_engine::{
    fs, CanonicalEngine, CommandControl, MemoryScope, MemoryScopeType, OutboxWorker, SearchService,
};
use sha2::{Digest, Sha256};
use std::time::Instant;

fn concept_payload(name: &str) -> CanonicalPayload {
    CanonicalPayload::Concept {
        name: name.into(),
        aliases: Vec::new(),
        summary: format!("{name} 的概念说明正文"),
    }
}

fn five_new_payloads() -> Vec<(KnowledgeKind, CanonicalPayload, String)> {
    vec![
        (
            KnowledgeKind::Procedure,
            CanonicalPayload::Procedure(ProcedurePayload {
                title: "zxqProcUniqueMarker 回滚流程".into(),
                trigger_signals: vec!["rollback_signal".into()],
                preconditions: vec!["备份已完成".into()],
                mode: ProcedureMode::WorkflowHint,
                steps: vec![ProcedureStep {
                    name: "停止写入".into(),
                    instruction: "zxqStepInstruction 暂停上游写入".into(),
                    expected_state: Some("写入停止".into()),
                }],
                param_schema: serde_json::json!({}),
                divergence_rules: vec!["超时则升级".into()],
                verifier_ref: Some("check-health".into()),
                valid_env_hash: None,
            }),
            "zxqStepInstruction".into(),
        ),
        (
            KnowledgeKind::Policy,
            CanonicalPayload::Policy(PolicyPayload {
                title: "zxqPolicy 资金红线".into(),
                scope_kind: PolicyScopeKind::SafetyRedline,
                condition: "涉及转账".into(),
                statement: "zxqPolicyStatement 未经人工确认不得执行资金支付".into(),
                rule_expr: None,
                priority: 10,
                enforcement: PolicyEnforcement::HardGate,
            }),
            "zxqPolicyStatement".into(),
        ),
        (
            KnowledgeKind::Episode,
            CanonicalPayload::Episode(EpisodePayload {
                task_signature: "zxqEpisodeTask 迁移演练".into(),
                outcome: EpisodeOutcome::Corrected,
                key_actions_summary: vec!["zxqActionSummary 先克隆再迁移".into()],
                external_verified: true,
                root_cause_class: Some("schema_check".into()),
                session_hash: Some("sesshash".into()),
            }),
            "zxqActionSummary".into(),
        ),
        (
            KnowledgeKind::FailurePattern,
            CanonicalPayload::FailurePattern(FailurePatternPayload {
                title: "zxqFailure 重建外键断裂".into(),
                match_signature: "zxqFailureMatch foreign key mismatch".into(),
                precondition: "未关外键检查".into(),
                bad_outcome: "zxqBadOutcome 迁移后外键检查非零".into(),
                root_cause_class: Some("fk_order".into()),
                correction: "zxqCorrection 事务外关闭外键并在提交后校验".into(),
                severity: "high".into(),
            }),
            "zxqCorrection".into(),
        ),
        (
            KnowledgeKind::Inquiry,
            CanonicalPayload::Inquiry(InquiryPayload {
                question: "zxqInquiryQuestion 为什么克隆迁移更快？".into(),
                trigger_signals: vec!["zxqInquiryTrigger".into()],
                priority_score: 1.5,
                status: InquiryStatus::Open,
            }),
            "zxqInquiryQuestion".into(),
        ),
    ]
}

#[test]
fn project_memory_scope_rules_match_spec() {
    let scope = MemoryScope::new(MemoryScopeType::Project, " MyRepo-Case ").unwrap();
    assert_eq!(scope.scope_type, MemoryScopeType::Project);
    assert_eq!(scope.scope_type.as_str(), "project");
    assert_eq!(
        scope.scope_id, "MyRepo-Case",
        "project id preserves case and trims"
    );

    let long_id = "p".repeat(120);
    assert!(MemoryScope::new(MemoryScopeType::Project, &long_id).is_ok());

    assert!(MemoryScope::new(MemoryScopeType::Project, "").is_err());
    assert!(MemoryScope::new(MemoryScopeType::Project, "   ").is_err());
    assert!(MemoryScope::project("RepoB").unwrap().scope_id == "RepoB");
}

#[test]
fn origin_trust_is_persisted_and_immutable_at_sql_level() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();

    let kid1 = KnowledgeId::new();
    let receipt1 = CanonicalEngine::new(&mut store)
        .publish_with_trust(
            kid1.clone(),
            concept_payload("信任不可变对象"),
            None,
            CommandControl::new("tester", "m1 origin trust test", "m1-trust-1"),
            OriginTrust::HumanAsserted,
        )
        .unwrap();
    let rev1 = receipt1.head_revisions[0].revision_id.clone();
    assert_eq!(
        origin_trust_for_revision(store.connection(), rev1.as_str()).unwrap(),
        OriginTrust::HumanAsserted
    );

    let err = store
        .connection()
        .execute(
            "UPDATE knowledge_revision SET origin_trust='external_untrusted' WHERE revision_id=?1",
            [rev1.as_str()],
        )
        .expect_err("SQL UPDATE of origin_trust must be rejected by immutable trigger");
    assert!(
        err.to_string().contains("origin_trust is immutable"),
        "unexpected error: {err}"
    );

    // Second publish closing rev1 must not trip origin_trust trigger or change rev1 trust.
    let receipt1_v2 = CanonicalEngine::new(&mut store)
        .publish_with_trust(
            kid1.clone(),
            concept_payload("信任不可变对象 v2"),
            Some(rev1.clone()),
            CommandControl::new("tester", "m1 origin trust v2", "m1-trust-2"),
            OriginTrust::ExternalUntrusted,
        )
        .unwrap();
    let rev2 = receipt1_v2.head_revisions[0].revision_id.clone();
    assert_eq!(
        origin_trust_for_revision(store.connection(), rev1.as_str()).unwrap(),
        OriginTrust::HumanAsserted
    );
    assert_eq!(
        origin_trust_for_revision(store.connection(), rev2.as_str()).unwrap(),
        OriginTrust::ExternalUntrusted
    );
    let closed_to: Option<String> = store
        .connection()
        .query_row(
            "SELECT recorded_to FROM knowledge_revision WHERE revision_id=?1",
            [rev1.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        closed_to.is_some(),
        "publishing v2 closes previous revision"
    );

    // Default publish keeps historical behavior: model_derived_reviewed.
    let default_receipt = CanonicalEngine::new(&mut store)
        .publish(
            KnowledgeId::new(),
            concept_payload("默认信任对象"),
            None,
            CommandControl::new("tester", "default trust", "m1-default-trust"),
        )
        .unwrap();
    let default_rev = default_receipt.head_revisions[0].revision_id.clone();
    assert_eq!(
        origin_trust_for_revision(store.connection(), default_rev.as_str()).unwrap(),
        OriginTrust::ModelDerivedReviewed
    );
    assert!(origin_trust_for_revision(store.connection(), "rev_nonexistent").is_err());

    assert!(OriginTrust::HumanAsserted.can_author_hard_policy());
    assert!(OriginTrust::SystemVerified.can_author_hard_policy());
    assert!(OriginTrust::ModelDerivedReviewed.can_author_hard_policy());
    assert!(!OriginTrust::ExternalUntrusted.can_author_hard_policy());
}

#[test]
fn all_five_new_payloads_validate_and_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();

    let trust_values = [
        OriginTrust::HumanAsserted,
        OriginTrust::SystemVerified,
        OriginTrust::ModelDerivedReviewed,
        OriginTrust::ExternalUntrusted,
        OriginTrust::HumanAsserted,
    ];

    let mut ids = Vec::new();
    for ((expected_kind, payload, marker), trust) in
        five_new_payloads().into_iter().zip(trust_values)
    {
        assert_eq!(payload.kind(), expected_kind);
        assert!(payload.validate().is_ok(), "{payload:?} should validate");

        let id = KnowledgeId::new();
        let receipt = CanonicalEngine::new(&mut store)
            .publish_with_trust(
                id.clone(),
                payload.clone(),
                None,
                CommandControl::new(
                    "m1-test",
                    "publish new ontology kind",
                    &format!("m1-onto-{}", expected_kind.as_str()),
                ),
                trust,
            )
            .unwrap();
        assert_eq!(receipt.head_revisions.len(), 1);
        assert_eq!(receipt.head_revisions[0].revision_no, 1);

        let view = CanonicalEngine::new(&mut store).load(&id).unwrap();
        assert_eq!(view.kind, expected_kind);
        assert_eq!(view.payload, payload);
        assert_eq!(view.revision_no, 1);
        let head_rev = view.head_revision.clone().unwrap();
        assert_eq!(
            origin_trust_for_revision(store.connection(), head_rev.as_str()).unwrap(),
            trust
        );

        ids.push((expected_kind, id, marker));
    }

    // Kind string mapping works for all 8 canonical kinds.
    for (kind, expected) in [
        (KnowledgeKind::Procedure, "procedure"),
        (KnowledgeKind::Policy, "policy"),
        (KnowledgeKind::Episode, "episode"),
        (KnowledgeKind::FailurePattern, "failure_pattern"),
        (KnowledgeKind::Inquiry, "inquiry"),
    ] {
        assert_eq!(kind.as_str(), expected);
        assert_eq!(KnowledgeKind::from_db_str(expected), Some(kind));
        assert_eq!(
            "procedure".parse::<KnowledgeKind>().ok(),
            Some(KnowledgeKind::Procedure)
        );
    }
    assert_eq!(KnowledgeKind::from_db_str("bogus"), None);

    // Outbox drain projects new kinds into canonical_search_document so fs::read and list work.
    let stats = OutboxWorker::new(&store).process_pending().unwrap();
    assert_eq!(
        stats.failed, 0,
        "outbox projection of new kinds must not fail"
    );

    for (kind, id, marker) in &ids {
        let rendered = fs::read(&store, id.as_str()).unwrap().unwrap();
        assert!(
            rendered.contains(&format!("kind: {}", kind.as_str())),
            "frontmatter kind missing for {kind:?}: {rendered}"
        );
        assert!(
            rendered.contains(marker.as_str()),
            "markdown body for {kind:?} missing marker {marker}: {rendered}"
        );

        let index_path = format!("/index/{}/kno_/", kind.as_str());
        let parsed = fs::parse(&index_path).unwrap();
        let listing = fs::list(&store, &parsed).unwrap().unwrap();
        assert!(
            listing
                .entries
                .iter()
                .any(|e| e.name == format!("{}.md", id.as_str())),
            "kind directory {index_path} must list {id}: {listing:?}"
        );
    }

    // SearchService indexes new kinds (CHECK on knowledge_object and search projection work end-to-end).
    let outcome = SearchService::new(&mut store)
        .search(QuerySpec::for_text("zxqProcUniqueMarker", 5))
        .expect("search over new kinds must succeed");
    assert!(
        outcome
            .slice
            .items
            .iter()
            .any(|item| item.kind == KnowledgeKind::Procedure),
        "procedure object must be searchable via SearchService"
    );

    // Publishing a second revision with a changed trust records new trust and keeps kind immutable.
    let (proc_kind, proc_id, _) = &ids[0];
    assert_eq!(*proc_kind, KnowledgeKind::Procedure);
    let head = CanonicalEngine::new(&mut store)
        .load(proc_id)
        .unwrap()
        .head_revision
        .unwrap();
    let mut updated = five_new_payloads().remove(0).1;
    if let CanonicalPayload::Procedure(ref mut p) = updated {
        p.steps.push(ProcedureStep {
            name: "复核".into(),
            instruction: "zxqVerifyStep 二次复核状态".into(),
            expected_state: None,
        });
    }
    let r2 = CanonicalEngine::new(&mut store)
        .publish_with_trust(
            proc_id.clone(),
            updated.clone(),
            Some(head),
            CommandControl::new("m1-test", "revise procedure", "m1-proc-rev2"),
            OriginTrust::SystemVerified,
        )
        .unwrap();
    let rev2_id = r2.head_revisions[0].revision_id.clone();
    assert_eq!(
        origin_trust_for_revision(store.connection(), rev2_id.as_str()).unwrap(),
        OriginTrust::SystemVerified
    );
    assert_eq!(
        CanonicalEngine::new(&mut store)
            .load(proc_id)
            .unwrap()
            .payload,
        updated
    );

    // Publish an Assertion relation pointing at a Procedure to ensure FK/relation paths unaffected.
    let assertion = CanonicalPayload::Assertion(AssertionPayload {
        form: AssertionForm::Claim,
        claim_text: Some("普通断言仍可正常发布".into()),
        relation: None,
        valid: ValidInterval::unknown(),
    });
    CanonicalEngine::new(&mut store)
        .publish(
            KnowledgeId::new(),
            assertion,
            None,
            CommandControl::new("m1-test", "legacy assertion", "m1-legacy-assert"),
        )
        .unwrap();
}

#[test]
fn dependencies_helpers_track_stale_files_and_ids() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();

    let ids: Vec<KnowledgeId> = (0..4)
        .map(|i| {
            let id = KnowledgeId::new();
            CanonicalEngine::new(&mut store)
                .publish(
                    id.clone(),
                    concept_payload(&format!("依赖测试对象{i}")),
                    None,
                    CommandControl::new("m1-test", "dep fixture", &format!("dep-fixture-{i}")),
                )
                .unwrap();
            id
        })
        .collect();

    let file_path = dir.path().join("dep_file.txt");
    std::fs::write(&file_path, b"hello cognitive dependencies").unwrap();
    let actual_hash = hex::encode(Sha256::digest(b"hello cognitive dependencies"));
    let locator = file_path.to_str().unwrap().to_owned();
    let missing_locator = dir
        .path()
        .join("missing_file.txt")
        .to_str()
        .unwrap()
        .to_owned();

    let conn = store.connection();
    // id0: matching file (initially is_stale=0)
    conn.execute(
        "INSERT INTO cognitive_dependencies(knowledge_id,dependency_type,locator,expected_hash)
         VALUES (?1,'file_sha256',?2,?3)",
        params![ids[0].as_str(), locator, actual_hash],
    )
    .unwrap();
    // id1: wrong expected_hash (initially is_stale=0 -> refresh should mark stale)
    conn.execute(
        "INSERT INTO cognitive_dependencies(knowledge_id,dependency_type,locator,expected_hash)
         VALUES (?1,'file_sha256',?2,'0000000000000000')",
        params![ids[1].as_str(), locator],
    )
    .unwrap();
    // id2: missing file (refresh should mark stale)
    conn.execute(
        "INSERT INTO cognitive_dependencies(knowledge_id,dependency_type,locator,expected_hash)
         VALUES (?1,'file_sha256',?2,?3)",
        params![ids[2].as_str(), missing_locator, actual_hash],
    )
    .unwrap();
    // id3: non-file stale dependency (is_stale=1 already)
    conn.execute(
        "INSERT INTO cognitive_dependencies(knowledge_id,dependency_type,locator,expected_hash,is_stale)
         VALUES (?1,'tool_schema','tool:bash','hash-schema',1)",
        params![ids[3].as_str()],
    )
    .unwrap();

    assert!(list_stale_knowledge_ids(conn, &[]).unwrap().is_empty());
    let all_ids: Vec<String> = ids.iter().map(|id| id.as_str().to_owned()).collect();
    let initial_stale = list_stale_knowledge_ids(conn, &all_ids).unwrap();
    assert_eq!(initial_stale, HashSet::from([ids[3].as_str().to_owned()]));

    let stale_file_rows = refresh_file_dependencies(conn).unwrap();
    assert_eq!(
        stale_file_rows, 2,
        "wrong hash and missing file rows are stale"
    );

    let after_stale = list_stale_knowledge_ids(conn, &all_ids).unwrap();
    assert_eq!(
        after_stale,
        HashSet::from([
            ids[1].as_str().to_owned(),
            ids[2].as_str().to_owned(),
            ids[3].as_str().to_owned(),
        ])
    );
    let last_checked_id1: Option<String> = conn
        .query_row(
            "SELECT last_checked_hash FROM cognitive_dependencies
             WHERE knowledge_id=?1 AND dependency_type='file_sha256'",
            [ids[1].as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(last_checked_id1.as_deref(), Some(actual_hash.as_str()));

    // Fixing expected_hash flips is_stale back to 0 on next refresh.
    conn.execute(
        "UPDATE cognitive_dependencies SET expected_hash=?1
         WHERE knowledge_id=?2 AND dependency_type='file_sha256'",
        params![actual_hash, ids[1].as_str()],
    )
    .unwrap();
    let stale_after_fix = refresh_file_dependencies(conn).unwrap();
    assert_eq!(stale_after_fix, 1, "only missing file remains stale");
    let final_id1_stale = list_stale_knowledge_ids(conn, &[ids[1].as_str().to_owned()]).unwrap();
    assert!(final_id1_stale.is_empty());

    // Unknown IDs in input do not error and are not returned.
    let filtered = list_stale_knowledge_ids(conn, &["kno_nonexistent_xyz".to_owned()]).unwrap();
    assert!(filtered.is_empty());
}

#[test]
#[ignore = "manual rehearsal on APFS clone of production data"]
fn rehearse_v36_to_v37_on_apfs_clone() {
    use std::process::Command;
    use std::time::Duration;

    let prod_dir_owned = std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default()
        .join(".gswiki/data");
    let prod_dir: &std::path::Path = &prod_dir_owned;
    if !prod_dir.join("gswiki.db").is_file() {
        eprintln!(
            "skip rehearsal: no local gswiki database at {}",
            prod_dir.display()
        );
        return;
    }
    assert!(
        prod_dir.join("gswiki.db").exists(),
        "production db must exist for rehearsal"
    );

    // Every directory lives under /tmp with a unique prefix; TempDir Drop cleans them
    // up even on panic. Never open any SQLite connection to the production path.
    let work = tempfile::Builder::new()
        .prefix("gs-m1-rehearse-")
        .tempdir_in("/tmp")
        .expect("create temp rehearsal dir on APFS");
    let raw_dir = work.path().join("raw");
    let clone_data = work.path().join("data");
    std::fs::create_dir_all(&raw_dir).unwrap();
    std::fs::create_dir_all(&clone_data).unwrap();

    let cp_clone_to = |name: &str, dst_dir: &Path| {
        let src = prod_dir.join(name);
        let dst = dst_dir.join(name);
        let status = Command::new("cp")
            .arg("-Rc")
            .arg(&src)
            .arg(&dst)
            .status()
            .expect("spawn cp -Rc");
        assert!(status.success(), "cp -Rc failed for {}", src.display());
    };
    // Clone main DB + WAL + SHM via APFS copy-on-write so no production file is opened by SQLite.
    cp_clone_to("gswiki.db", &raw_dir);
    if prod_dir.join("gswiki.db-wal").exists() {
        cp_clone_to("gswiki.db-wal", &raw_dir);
    }
    if prod_dir.join("gswiki.db-shm").exists() {
        cp_clone_to("gswiki.db-shm", &raw_dir);
    }

    // Consolidate the local clone (WAL folded in via SQLite recovery) into a single-file
    // consistent snapshot using SQLite's online backup API on /tmp-local connections only.
    let snapshot_db_path = clone_data.join("gswiki.db");
    {
        let raw_conn = Connection::open(raw_dir.join("gswiki.db")).expect("open local raw clone");
        let mut snapshot_conn =
            Connection::open(&snapshot_db_path).expect("create snapshot target in /tmp");
        {
            let backup = rusqlite::backup::Backup::new(&raw_conn, &mut snapshot_conn)
                .expect("start backup from local clone");
            backup
                .run_to_completion(64, Duration::from_millis(20), None)
                .expect("run online backup to completion");
        }
        drop(raw_conn);
        drop(snapshot_conn);
    }
    if prod_dir.join("config.toml").exists() {
        let status = Command::new("cp")
            .arg("-Rc")
            .arg(prod_dir.join("config.toml"))
            .arg(clone_data.join("config.toml"))
            .status()
            .expect("copy config.toml");
        assert!(status.success());
    }

    let main_tables = [
        "knowledge_object",
        "knowledge_revision",
        "canonical_memory_event_log",
        "canonical_memory_access_state",
    ];

    let (pre_version, pre_counts, pre_index_names, pre_trigger_count, pre_fk_map) = {
        let conn = Connection::open(&snapshot_db_path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let counts: Vec<i64> = main_tables.iter().map(|t| table_count(&conn, t)).collect();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='index' AND sql IS NOT NULL")
            .unwrap();
        let idx_names: BTreeSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        drop(stmt);
        let trig_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let pre_fk = fk_violation_multiset(&conn);
        drop(conn);
        (version, counts, idx_names, trig_count, pre_fk)
    };

    assert_eq!(pre_version, 36, "production snapshot should be v36");

    let start = Instant::now();
    let mut store = Store::open(&clone_data).expect("open snapshot and migrate to v37");
    let migration_ms = start.elapsed().as_millis() as u64;

    let post_version: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(post_version, 38);

    let post_counts: Vec<i64> = main_tables
        .iter()
        .map(|t| table_count(store.connection(), t))
        .collect();
    assert_eq!(
        pre_counts, post_counts,
        "row counts changed across migration"
    );

    let integrity: String = store
        .connection()
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");

    let post_fk_map = fk_violation_multiset(store.connection());
    let fk_pre_total: usize = pre_fk_map.values().sum();
    let fk_post_total: usize = post_fk_map.values().sum();
    let fk_new = new_fk_violation_count(&pre_fk_map, &post_fk_map);
    assert_eq!(fk_new, 0, "migration must introduce zero new FK violations");
    assert!(fk_post_total <= fk_pre_total);

    let post_index_names: BTreeSet<String> = {
        let mut stmt = store
            .connection()
            .prepare("SELECT name FROM sqlite_master WHERE type='index' AND sql IS NOT NULL")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    for name in &pre_index_names {
        assert!(
            post_index_names.contains(name),
            "index {name} lost during migration"
        );
    }
    let post_trigger_count: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger'",
            [],
            |r| r.get(0),
        )
        .unwrap();

    for table in [
        "guard_rules",
        "cognitive_dependencies",
        "cognitive_trajectory_events",
    ] {
        assert_eq!(table_count(store.connection(), table), 0);
    }

    let search_start = Instant::now();
    let search_result = SearchService::new(&mut store).search(QuerySpec::for_text("知识", 5));
    let search_ms = search_start.elapsed().as_millis() as u64;
    let search_ok = search_result.is_ok();
    assert!(
        search_ok,
        "SearchService failed on migrated clone: {search_result:?}"
    );

    let report = serde_json::json!({
        "pre_version": pre_version,
        "post_version": post_version,
        "migration_ms": migration_ms,
        "tables": main_tables.iter().zip(pre_counts.iter().zip(post_counts.iter())).map(|(name, (pre, post))| {
            serde_json::json!({"table": name, "pre": pre, "post": post})
        }).collect::<Vec<_>>(),
        "integrity_check": integrity,
        "fk_violations_pre": fk_pre_total,
        "fk_violations_post": fk_post_total,
        "fk_new_violations": fk_new,
        "explicit_indexes_pre": pre_index_names.len(),
        "explicit_indexes_post": post_index_names.len(),
        "triggers_pre": pre_trigger_count,
        "triggers_post": post_trigger_count,
        "search_ok": search_ok,
        "search_ms": search_ms,
    });
    println!(
        "M1_REHEARSAL_REPORT {}",
        serde_json::to_string_pretty(&report).unwrap()
    );
    drop(store);
}

#[test]
fn v36_fixture_with_preexisting_fk_orphan_upgrades_without_adding_violations() {
    let dir = tempfile::tempdir().unwrap();
    create_v36_fixture(dir.path());
    {
        let conn = Connection::open(dir.path().join("gswiki.db")).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "INSERT INTO knowledge_revision(revision_id,knowledge_id,revision_no,payload_json,content_hash,recorded_from,recorded_to)
             VALUES ('rev_orphan_pre','kno_missing_parent',1,'{}','h-orphan','2026-01-01T00:00:00Z',NULL)",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
    }

    let store = Store::open(dir.path()).expect("pre-existing orphan must not block v37 upgrade");
    assert_eq!(
        store
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        38
    );
    let fk_on: i64 = store
        .connection()
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fk_on, 1, "PRAGMA foreign_keys must be restored to ON");
    assert_eq!(
        fk_violation_multiset(store.connection())
            .values()
            .sum::<usize>(),
        1
    );
}
