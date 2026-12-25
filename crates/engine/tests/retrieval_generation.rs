#![allow(clippy::unwrap_used)]

//! [修改内容→影响范围→验证方式]
//! 锁定持久 retrieval_generation、v4 fresh chain 与预 C1 持久 decision 样本。
//! 仅涉及 engine 集成测试与合成 fixtures；通过定向 cargo test 验证 C0 RED。

use gswiki_domain::{
    Budget, CanonicalPayload, KnowledgeId, OutputDetail, QuerySpec, SnapshotSelector,
};
use gswiki_engine::{
    CanonicalEngine, CommandControl, MemoryScope, SearchOutcome, SearchService, Store,
};
use serde::Deserialize;
use serde_json::Value;

static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const V2_QUERY: &str = "Pre C1 Legacy";
const V2_REQUEST_HASH: &str =
    "sha256:757b0bb1e33e69e3d8db1203b1306cd2e54377b2de06916f5be5b9bc523b27f0";
const V2_CHAIN_KEY: &str = V2_REQUEST_HASH;
const V2_DECISION_ID: &str = "dec_897dd78dffdc715f65786eadc08d2bf8408278383b18e33d9fb9297acb15b514";
const V2_SNAPSHOT_ID: &str = "snp_7327a982547141a6a849277a6a61a8f9";
const V2_SECOND_ID: &str = "kno_pre_c1_v2_alpha";

const V3_QUERY: &str = "Pre C1 Scoped";
const V3_REQUEST_HASH: &str =
    "sha256:c3d8c4ead5dc3220b9f97ea7488663e97b64dba98f9bd743b5c73e29a703b111";
const V3_CHAIN_KEY: &str =
    "sha256:b325ea1d3a84fcabe49ea000564b143e1cfe2fa7787fb584eff35a21ecbf9623";
const V3_DECISION_ID: &str = "dec_ad2e368b4356ffe23bee6defeb9f7a24e1a29b4cd155cc4562fdfec464ab7fe9";
const V3_SNAPSHOT_ID: &str = "snp_da0c25defc4b412ea3b8afd5175daff4";
const V3_SECOND_ID: &str = "kno_pre_c1_v3_alpha";

// Known answers for H(request_hash, normalized_scope, G), using the fixed pre-C1
// request hashes above, ranker=fusion, no ablation, and the existing QuerySpec shape.
const V4_UNSCOPED_G7: &str =
    "sha256:c1452869e2f8d0dc2f001dcb2020bd18e0b663fbd60112ae3a1b3409637a8736";
const V4_SCOPED_G7: &str =
    "sha256:14e42374d899aca0a6e49ad7dc4b33e0f8fdf3da33bd4d9319dbfb70d9e72b9f";
const V4_SCOPED_G8: &str =
    "sha256:238f4dfb8a932035bbaf2864dcf9eace8e2320ca7f6464d145c649dbed6f9708";

// The fixture hashes require the same fixed environment on every test run. The guard
// restores process state on panic; TEST_LOCK prevents parallel tests from observing it.
struct SearchEnvGuard {
    ranker: Option<std::ffi::OsString>,
    ablation: Option<std::ffi::OsString>,
}

impl SearchEnvGuard {
    fn new() -> Self {
        let ranker = std::env::var_os("GSWIKI_RANKER");
        let ablation = std::env::var_os("GSWIKI_ABLATION_DISABLE");
        std::env::set_var("GSWIKI_RANKER", "fusion");
        std::env::remove_var("GSWIKI_ABLATION_DISABLE");
        Self { ranker, ablation }
    }
}

impl Drop for SearchEnvGuard {
    fn drop(&mut self) {
        match &self.ranker {
            Some(value) => std::env::set_var("GSWIKI_RANKER", value),
            None => std::env::remove_var("GSWIKI_RANKER"),
        }
        match &self.ablation {
            Some(value) => std::env::set_var("GSWIKI_ABLATION_DISABLE", value),
            None => std::env::remove_var("GSWIKI_ABLATION_DISABLE"),
        }
    }
}

#[derive(Deserialize)]
struct FixtureManifest {
    format: String,
    v2: FixtureCursor,
    v3: FixtureCursor,
}

#[derive(Deserialize)]
struct FixtureCursor {
    cursor: String,
}

struct PreC1Sample {
    query: &'static str,
    request_hash: &'static str,
    chain_key: &'static str,
    decision_id: &'static str,
    snapshot_id: &'static str,
    second_id: &'static str,
    format_version: Option<u8>,
    epoch: u64,
    scoped: bool,
}

const V2_SAMPLE: PreC1Sample = PreC1Sample {
    query: V2_QUERY,
    request_hash: V2_REQUEST_HASH,
    chain_key: V2_CHAIN_KEY,
    decision_id: V2_DECISION_ID,
    snapshot_id: V2_SNAPSHOT_ID,
    second_id: V2_SECOND_ID,
    format_version: None,
    epoch: 0,
    scoped: false,
};

const V3_SAMPLE: PreC1Sample = PreC1Sample {
    query: V3_QUERY,
    request_hash: V3_REQUEST_HASH,
    chain_key: V3_CHAIN_KEY,
    decision_id: V3_DECISION_ID,
    snapshot_id: V3_SNAPSHOT_ID,
    second_id: V3_SECOND_ID,
    format_version: Some(3),
    epoch: 1,
    scoped: true,
};

fn copy_tree(source: &std::path::Path, destination: &std::path::Path) {
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn copy_pre_c1_fixture() -> (tempfile::TempDir, FixtureManifest) {
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pre_c1_search");
    let directory = tempfile::tempdir().unwrap();
    copy_tree(&source, directory.path());
    let manifest: FixtureManifest =
        serde_json::from_slice(&std::fs::read(directory.path().join("fixture.json")).unwrap())
            .unwrap();
    assert_eq!(manifest.format, "pre-c1-search-fixture-v1");
    (directory, manifest)
}

fn publish(store: &mut Store, id: &str, name: &str) {
    let id = KnowledgeId::from_value(id.to_owned()).unwrap();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.into(),
                aliases: vec![],
                summary: format!("synthetic pre-C1 fixture body for {name}"),
            },
            None,
            CommandControl::new(
                "retrieval-generation-test",
                "synthetic fixture",
                id.as_str(),
            ),
        )
        .unwrap();
}

fn query(text: &str, limit: u32) -> QuerySpec {
    QuerySpec {
        text: text.into(),
        snapshot: SnapshotSelector::Latest,
        as_of_recorded: None,
        valid_at: None,
        relation_allowlist: vec![],
        max_depth: 0,
        budget: Budget {
            max_items: limit,
            ..Budget::default()
        },
        detail: OutputDetail::default(),
        cursor: None,
    }
}

fn generation(store: &Store) -> u64 {
    let value: String = store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key='retrieval_generation'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    value.parse().unwrap()
}

fn set_generation(store: &Store, value: u64) {
    let updated = store
        .connection()
        .execute(
            "UPDATE canonical_search_meta SET value=?1 WHERE key='retrieval_generation'",
            [value.to_string()],
        )
        .unwrap();
    assert_eq!(
        updated, 1,
        "the test must not create a missing generation row itself"
    );
    assert_eq!(generation(store), value);
}

fn search_with_scope(store: &mut Store, scope: &MemoryScope, spec: QuerySpec) -> SearchOutcome {
    SearchService::new(store)
        .with_memory_scope(scope.clone())
        .unwrap()
        .search(spec)
        .unwrap()
}

fn decision_row(store: &Store, decision_id: &str) -> (String, Value) {
    let (storage_key, chain): (String, String) = store
        .connection()
        .query_row(
            "SELECT query_hash,chain_json FROM canonical_recall_decision WHERE decision_id=?1",
            [decision_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    (storage_key, serde_json::from_str(&chain).unwrap())
}

fn outcome_decision_row(store: &Store, outcome: &SearchOutcome) -> (String, Value) {
    decision_row(store, outcome.decision_id.as_ref().unwrap().as_str())
}

fn fusion_ids(store: &Store, outcome: &SearchOutcome) -> Vec<String> {
    let fused: Vec<Value> = serde_json::from_slice(
        &store
            .artifact_store()
            .unwrap()
            .get(&outcome.fusion_root)
            .unwrap(),
    )
    .unwrap();
    fused
        .iter()
        .map(|candidate| candidate["knowledge_id"].as_str().unwrap().to_owned())
        .collect()
}

fn count(store: &Store, sql: &str) -> i64 {
    store
        .connection()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn assert_operation_persisted(store: &Store, outcome: &SearchOutcome) {
    let persisted: (i64, i64) = store
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM audit_operations WHERE operation_id=?1),
                    (SELECT COUNT(*) FROM canonical_search_run WHERE operation_id=?1)",
            [outcome.operation_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        persisted,
        (1, 1),
        "every request needs its own durable run and audit"
    );
}

fn assert_pre_c1_decision(store: &Store, sample: &PreC1Sample) {
    let (storage_key, chain) = decision_row(store, sample.decision_id);
    assert_eq!(storage_key, sample.chain_key);
    assert_eq!(chain["snapshot_id"], sample.snapshot_id);
    assert_eq!(chain["query_hash"], sample.request_hash);
    match sample.format_version {
        None => {
            assert!(chain.get("format_version").is_none());
            assert!(chain.get("chain_key").is_none());
            assert!(chain.get("rank_state_epoch").is_none());
            assert!(chain.get("memory_scope").is_none());
        }
        Some(3) => {
            assert_eq!(chain["format_version"], 3);
            assert_eq!(chain["chain_key"], sample.chain_key);
            assert_eq!(chain["rank_state_epoch"], sample.epoch);
            assert_eq!(chain["memory_scope"]["scope_id"], "pre-c1-fixture");
        }
        Some(other) => panic!("unexpected fixture version {other}"),
    }
}

fn page_pre_c1_sample(store: &mut Store, sample: &PreC1Sample, cursor: &str) -> SearchOutcome {
    assert_pre_c1_decision(store, sample);
    let mut spec = query(sample.query, 1);
    spec.cursor = Some(cursor.into());
    let scope = sample
        .scoped
        .then(|| MemoryScope::harness("pre-c1-fixture").unwrap());
    let outcome = match &scope {
        Some(scope) => search_with_scope(store, scope, spec),
        None => SearchService::new(store).search(spec).unwrap(),
    };
    assert_eq!(
        outcome.decision_id.as_ref().unwrap().as_str(),
        sample.decision_id
    );
    assert_eq!(outcome.snapshot_id.as_str(), sample.snapshot_id);
    assert_eq!(outcome.rank_state_epoch, Some(sample.epoch));
    assert_eq!(outcome.memory_scope, scope);
    assert_eq!(outcome.slice.items.len(), 1);
    assert_eq!(
        outcome.slice.items[0].knowledge_id.as_str(),
        sample.second_id
    );
    assert_operation_persisted(store, &outcome);
    assert_pre_c1_decision(store, sample);
    outcome
}

#[test]
fn persistent_generation_is_initialized_to_zero() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _env = SearchEnvGuard::new();
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    assert_eq!(generation(&store), 0);
}

#[test]
fn fresh_v4_chains_follow_fixed_hash_vectors_and_keep_durable_pages() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _env = SearchEnvGuard::new();
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    assert_eq!(generation(&store), 0);
    for (id, name) in [
        ("kno_generation_v2_alpha", "Pre C1 Legacy Alpha"),
        ("kno_generation_v2_beta", "Pre C1 Legacy Beta"),
        ("kno_generation_v2_gamma", "Pre C1 Legacy Gamma"),
        ("kno_generation_v3_alpha", "Pre C1 Scoped Alpha"),
        ("kno_generation_v3_beta", "Pre C1 Scoped Beta"),
        ("kno_generation_v3_gamma", "Pre C1 Scoped Gamma"),
    ] {
        publish(&mut store, id, name);
    }
    // Drain the writer-side index work before pinning the known G=7 oracle.
    // A fresh search is required to apply pending outbox events and advance G.
    gswiki_engine::outbox::OutboxWorker::new(&store)
        .process_pending()
        .unwrap();
    gswiki_engine::SearchService::new(&mut store)
        .rebuild_index()
        .unwrap();
    set_generation(&store, 7);

    let unscoped = SearchService::new(&mut store)
        .search(query(V2_QUERY, 1))
        .unwrap();
    let (unscoped_storage, unscoped_chain) = outcome_decision_row(&store, &unscoped);
    assert_eq!(unscoped_chain["format_version"], 4);
    assert_eq!(unscoped_chain["query_hash"], V2_REQUEST_HASH);
    assert_eq!(unscoped_chain["chain_key"], V4_UNSCOPED_G7);
    assert_eq!(unscoped_storage, V4_UNSCOPED_G7);
    assert_operation_persisted(&store, &unscoped);

    let requested_scope = MemoryScope::harness(" PRE-C1-FIXTURE ").unwrap();
    let normalized = MemoryScope::harness("pre-c1-fixture").unwrap();
    let first = search_with_scope(&mut store, &requested_scope, query(V3_QUERY, 1));
    let (first_storage, first_chain) = outcome_decision_row(&store, &first);
    assert_eq!(first_chain["format_version"], 4);
    assert_eq!(first_chain["query_hash"], V3_REQUEST_HASH);
    assert_eq!(first_chain["chain_key"], V4_SCOPED_G7);
    assert_eq!(first_storage, V4_SCOPED_G7);
    assert_eq!(first.memory_scope, Some(normalized.clone()));
    assert_operation_persisted(&store, &first);
    let first_order = fusion_ids(&store, &first);
    let runs_after_first = count(&store, "SELECT COUNT(*) FROM canonical_search_run");
    let audits_after_first = count(&store, "SELECT COUNT(*) FROM audit_operations");

    let cached = search_with_scope(&mut store, &normalized, query(V3_QUERY, 1));
    assert_eq!(cached.cache, "snapshot_chain");
    assert_eq!(cached.decision_id, first.decision_id);
    assert_ne!(cached.operation_id, first.operation_id);
    assert_operation_persisted(&store, &cached);
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM canonical_search_run"),
        runs_after_first + 1
    );
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM audit_operations"),
        audits_after_first + 1
    );
    let decision_copies: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_recall_decision WHERE decision_id=?1",
            [first.decision_id.as_ref().unwrap().as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(decision_copies, 1, "chain hits deduplicate the decision");
    assert_eq!(generation(&store), 7, "audit writes must not advance G");

    set_generation(&store, 8);
    let fresh = search_with_scope(&mut store, &normalized, query(V3_QUERY, 1));
    let (fresh_storage, fresh_chain) = outcome_decision_row(&store, &fresh);
    assert_eq!(fresh.cache, "new_index");
    assert_eq!(fresh_chain["format_version"], 4);
    assert_eq!(fresh_chain["query_hash"], V3_REQUEST_HASH);
    assert_eq!(fresh_chain["chain_key"], V4_SCOPED_G8);
    assert_eq!(fresh_storage, V4_SCOPED_G8);
    assert_ne!(fresh.decision_id, first.decision_id);
    assert_operation_persisted(&store, &fresh);

    let mut old_page_query = query(V3_QUERY, 1);
    old_page_query.cursor = first.slice.next_cursor.clone();
    let old_page = search_with_scope(&mut store, &normalized, old_page_query);
    assert_eq!(old_page.decision_id, first.decision_id);
    assert_eq!(old_page.snapshot_id, first.snapshot_id);
    assert_eq!(
        old_page.slice.items[0].knowledge_id.as_str(),
        first_order[1]
    );
    assert_operation_persisted(&store, &old_page);
    assert_eq!(generation(&store), 8, "cursor audits must not advance G");
}

#[test]
fn pre_c1_persistent_samples_keep_known_ids_hashes_and_pages() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _env = SearchEnvGuard::new();
    let (directory, manifest) = copy_pre_c1_fixture();
    let mut store = Store::open(directory.path()).unwrap();
    store
        .connection()
        .execute("DELETE FROM canonical_search_chain", [])
        .unwrap();
    page_pre_c1_sample(&mut store, &V2_SAMPLE, &manifest.v2.cursor);
    page_pre_c1_sample(&mut store, &V3_SAMPLE, &manifest.v3.cursor);
}

#[test]
fn pre_c1_persistent_samples_ignore_generation_after_chain_eviction() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _env = SearchEnvGuard::new();
    let (directory, manifest) = copy_pre_c1_fixture();
    let mut store = Store::open(directory.path()).unwrap();
    assert_eq!(generation(&store), 0);
    set_generation(&store, 9);
    store
        .connection()
        .execute("DELETE FROM canonical_search_chain", [])
        .unwrap();
    page_pre_c1_sample(&mut store, &V2_SAMPLE, &manifest.v2.cursor);
    page_pre_c1_sample(&mut store, &V3_SAMPLE, &manifest.v3.cursor);
    assert_eq!(generation(&store), 9);
}
