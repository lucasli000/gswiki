use super::*;
use crate::security::{Capability, Principal};
use gswiki_domain::{CanonicalPayload, EvidenceId, SourceId, SourceRevisionId};
use gswiki_engine::{CommandControl, EvidenceService, RegisterEvidenceInput};

fn request(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn call_raw(service: &mut McpService<'_>, name: &str, arguments: Value) -> Value {
    service
        .handle(request(
            1,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        ))
        .unwrap()["result"]
        .clone()
}

fn body_text(response: &Value) -> &str {
    response["content"][0]["text"]
        .as_str()
        .expect("MCP text content")
}

fn json_body(response: &Value) -> Value {
    let text = body_text(response);
    let value: Value = serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("text must be JSON ({error}): {text}"));
    assert!(value.is_object(), "expected JSON object: {text}");
    value
}

fn ok_body(response: &Value, max_chars: usize) -> Value {
    assert_ne!(response["isError"], true, "unexpected error: {response}");
    let text = body_text(response);
    assert!(!text.contains('\n'), "text must be compact JSON: {text}");
    assert!(
        text.chars().count() <= max_chars,
        "budget exceeded: {} > {max_chars}: {text}",
        text.chars().count()
    );
    let value = json_body(response);
    assert_stable_keys(&value);
    value
}

fn assert_stable_keys(value: &Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                assert_ne!(key, "now", "unstable clock field leaked");
                assert_ne!(key, "elapsed_ms", "unstable duration field leaked");
                assert_no_uuid(key, child);
            }
        }
        Value::Array(items) => items.iter().for_each(assert_stable_keys),
        _ => {}
    }
}

fn assert_no_uuid(_key: &str, child: &Value) {
    match child {
        Value::Object(map) => {
            assert!(!map.contains_key("uuid"), "random uuid field leaked");
            for (k, v) in map {
                assert_ne!(k, "now");
                assert_ne!(k, "elapsed_ms");
                assert_no_uuid(k, v);
            }
        }
        Value::Array(items) => items.iter().for_each(|v| assert_no_uuid("", v)),
        _ => {}
    }
}

struct Fixture {
    alpha: KnowledgeId,
    beta: KnowledgeId,
    gamma: KnowledgeId,
    alpha_rev: String,
    evidence: EvidenceId,
}

fn publish_concept(
    store: &mut Store,
    name: &str,
    summary: &str,
    op: &str,
) -> (KnowledgeId, String) {
    let id = KnowledgeId::new();
    let receipt = CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Concept {
                name: name.to_owned(),
                aliases: vec![],
                summary: summary.to_owned(),
            },
            None,
            CommandControl::new("agent-native-test", "fixture", op),
        )
        .unwrap();
    let rev = receipt.head_revisions[0].revision_id.as_str().to_owned();
    (id, rev)
}

fn fixture() -> (tempfile::TempDir, Store, Fixture) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let (alpha, alpha_rev) = publish_concept(
        &mut store,
        "Distributed Budget Protocol",
        "Only active revisions backed by linked evidence may be cited as established fact.",
        "an-alpha",
    );
    let (beta, _) = publish_concept(
        &mut store,
        "Distributed Budget Consumer",
        "Consumers check revision freshness before applying protocol updates.",
        "an-beta",
    );
    let (gamma, _) = publish_concept(
        &mut store,
        "Unrelated Gardening Notes",
        "Tomatoes need consistent watering and sunlight.",
        "an-gamma",
    );

    let evidence = EvidenceId::new();
    let source = SourceId::new();
    let source_revision = SourceRevisionId::new();
    let service = EvidenceService::new(&store);
    service
        .register_source(&source, "test", "an-source")
        .unwrap();
    service
        .register_source_revision(
            &source_revision,
            &source,
            Some("1"),
            "hash",
            "2026-01-01T00:00:00Z",
        )
        .unwrap();
    service
        .register_evidence(&RegisterEvidenceInput {
            evidence_id: &evidence,
            source_revision_id: &source_revision,
            locator: "section 2 paragraph 1",
            excerpt: "Only active revisions backed by linked evidence may be cited.",
            content_hash: "an-excerpt-hash",
            subject_id: &alpha,
            subject_revision: &gswiki_domain::RevisionId::from_value(&alpha_rev).unwrap(),
            effect: "supports",
        })
        .unwrap();

    SearchService::new(&mut store)
        .search(QuerySpec::for_text("Distributed Budget", 5))
        .unwrap();

    (
        directory,
        store,
        Fixture {
            alpha,
            beta,
            gamma,
            alpha_rev,
            evidence,
        },
    )
}

fn listed_names(service: &mut McpService<'_>) -> Vec<String> {
    let response = service.handle(request(1, "tools/list", json!({}))).unwrap();
    let mut names: Vec<String> = response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn agent_native_surface_metadata_and_catalog() {
    assert_eq!(
        McpSurface::from_label("agent-native"),
        Some(McpSurface::AgentNative)
    );
    assert_eq!(McpSurface::from_label("core"), Some(McpSurface::Core));
    assert_eq!(McpSurface::from_label("full"), Some(McpSurface::Full));
    assert_eq!(McpSurface::from_label("bogus"), None);
    assert_eq!(McpSurface::AgentNative.as_str(), "agent-native");
    assert_eq!(parse_surface(Some("agent-native")), McpSurface::AgentNative);

    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);
    assert_eq!(
        listed_names(&mut service),
        ["feedback", "propose", "recall", "trace", "verify"]
    );

    let list = service.handle(request(2, "tools/list", json!({}))).unwrap();
    for tool in list["result"]["tools"].as_array().unwrap() {
        let description = tool["description"].as_str().unwrap();
        assert!(description.contains("When to call"), "{description}");
        assert!(description.contains("When NOT to call"), "{description}");
        assert_eq!(tool["inputSchema"]["type"], "object");
    }

    let initialized = service.handle(request(3, "initialize", json!({}))).unwrap();
    let instructions = initialized["result"]["instructions"].as_str().unwrap();
    for verb in ["recall", "verify", "propose", "feedback", "trace"] {
        assert!(
            instructions.contains(verb),
            "{verb} missing: {instructions}"
        );
    }
    assert!(!instructions.contains("knowledge_mine"), "{instructions}");

    // Full keeps its original instruction text verbatim.
    service = service.with_surface(McpSurface::Full);
    let full_init = service.handle(request(4, "initialize", json!({}))).unwrap();
    assert!(full_init["result"]["instructions"]
        .as_str()
        .unwrap()
        .starts_with("Use knowledge_mine to collect evidence"));
}

#[test]
fn agent_native_dispatches_hidden_legacy_tools() {
    let (_dir, mut store, _fx) = fixture();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    let capture = call_raw(
        &mut service,
        "memory_capture",
        json!({"content": "legacy memory_capture remains dispatchable"}),
    );
    assert_ne!(capture["isError"], true, "{capture}");
    let outcome = canonical_search_via_legacy(&mut service);
    assert!(!outcome["slice"]["items"].as_array().unwrap().is_empty());

    let search = call_raw(&mut service, "search", json!({"query": "Budget"}));
    assert_ne!(search["isError"], true, "{search}");
}

fn canonical_search_via_legacy(service: &mut McpService<'_>) -> Value {
    let raw = call_raw(service, "canonical_search", json!({"query": "Budget"}));
    assert_ne!(raw["isError"], true, "{raw}");
    let value: Value = serde_json::from_str(body_text(&raw)).unwrap();
    value
}

#[test]
fn agent_native_capability_rules_and_readonly_principal() {
    assert_eq!(
        crate::security::tool_capability("recall"),
        Capability::Search
    );
    assert_eq!(crate::security::tool_capability("verify"), Capability::Read);
    assert_eq!(
        crate::security::tool_capability("propose"),
        Capability::WriteProposal
    );
    assert_eq!(
        crate::security::tool_capability("feedback"),
        Capability::WriteProposal
    );
    assert_eq!(crate::security::tool_capability("trace"), Capability::Read);

    let (_dir, mut store, _fx) = fixture();
    let token = gswiki_engine::access::AccessToken {
        token_id: "tok_readonly".into(),
        label: "read-only".into(),
        scopes: vec!["read".into(), "search".into()],
        created_at: "2026-01-01T00:00:00Z".into(),
        expires_at: None,
        last_used_at: None,
        revoked_at: None,
    };
    let mut service = McpService::new(&mut store)
        .with_surface(McpSurface::AgentNative)
        .with_principal(Principal::from_token(&token));
    assert_eq!(listed_names(&mut service), ["recall", "trace", "verify"]);

    for args in [
        json!({"mode": "capture", "content": "read-only token must not write"}),
        json!({"mode": "relation"}),
    ] {
        let denied = call_raw(&mut service, "propose", args);
        assert_eq!(denied["isError"], true);
        assert!(body_text(&denied).contains("EPERM"), "{denied}");
        let parsed = json_body(&denied);
        assert!(parsed.get("error").is_some());
    }
    let denied_feedback = call_raw(
        &mut service,
        "feedback",
        json!({"mode": "review", "knowledge_id": "k1", "quality": 3}),
    );
    assert_eq!(denied_feedback["isError"], true);
    assert!(body_text(&denied_feedback).contains("EPERM"));

    // Anonymous local read-only principal (Read + Search) also sees the same three.
    let mut local_ro = McpService::new(&mut store)
        .with_surface(McpSurface::AgentNative)
        .with_principal(Principal::local());
    assert_eq!(listed_names(&mut local_ro), ["recall", "trace", "verify"]);
}

#[test]
fn recall_cards_scope_errors_and_determinism() {
    let (_dir, mut store, _fx) = fixture();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    let response = call_raw(
        &mut service,
        "recall",
        json!({"query": "Distributed Budget"}),
    );
    let cards = ok_body(&response, 1800);
    assert!(cards["truncated"].is_boolean());
    let items = cards["cards"].as_array().unwrap();
    assert!(!items.is_empty());
    assert!(items.len() <= 3);
    for card in items {
        for key in ["id", "rev", "kind", "title", "summary", "grounding"] {
            assert!(card.get(key).is_some(), "{key} missing in {card}");
        }
        assert!(card.get("evidence").is_none());
    }

    let repeat = call_raw(
        &mut service,
        "recall",
        json!({"query": "Distributed Budget"}),
    );
    let response_body = json_body(&response);
    let repeat_body = json_body(&repeat);
    assert_eq!(response_body["cards"], repeat_body["cards"]);
    assert_eq!(response_body["decision_id"], repeat_body["decision_id"]);

    let with_ev = call_raw(
        &mut service,
        "recall",
        json!({"query": "Distributed Budget Protocol", "include_evidence": true}),
    );
    let with_ev_body = ok_body(&with_ev, 1800);
    assert!(with_ev_body["cards"][0]["evidence"].is_array());

    for bad in [
        json!({}),
        json!({"query": "   "}),
        json!({"query": 42}),
        json!({"query": "Budget", "limit": "three"}),
        json!({"query": "Budget", "memory_scope": {"scope_type": "bogus", "scope_id": "x"}}),
        json!({"query": "Budget", "memory_scope": {"scope_type": "global", "scope_id": "nonempty"}}),
        json!({"query": "Budget", "memory_scope": {"scope_type": "session", "scope_id": ""}}),
    ] {
        let err = call_raw(&mut service, "recall", bad.clone());
        assert_eq!(err["isError"], true, "expected error for {bad}: {err}");
        let parsed = json_body(&err);
        assert!(parsed.get("error").is_some(), "{parsed}");
    }

    let clamped = ok_body(
        &call_raw(
            &mut service,
            "recall",
            json!({"query": "Budget", "limit": 99, "max_chars": 99999}),
        ),
        6000,
    );
    assert!(clamped["cards"].as_array().unwrap().len() <= 8);
    let zero_limit = ok_body(
        &call_raw(
            &mut service,
            "recall",
            json!({"query": "Budget", "limit": 0}),
        ),
        1800,
    );
    assert!(zero_limit["cards"].as_array().unwrap().len() <= 1);
}

#[test]
fn recall_budget_never_breaks_json_and_stays_deterministic() {
    let (_dir, mut store, _fx) = fixture();
    let long_summary = "z".repeat(5_000);
    for index in 0..5 {
        publish_concept(
            &mut store,
            &format!("Overlong Budget Rule {index}"),
            &format!("budgetcrunch token {index}: {long_summary}"),
            &format!("an-long-{index}"),
        );
    }
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    for budget in [600_usize, 400, 256, 10] {
        let effective = budget.clamp(256, 6000);
        let response = call_raw(
            &mut service,
            "recall",
            json!({"query": "budgetcrunch", "limit": 8, "max_chars": budget, "include_evidence": true}),
        );
        let body = ok_body(&response, effective);
        assert!(body["cards"].is_array());
        let repeat = call_raw(
            &mut service,
            "recall",
            json!({"query": "budgetcrunch", "limit": 8, "max_chars": budget, "include_evidence": true}),
        );
        // operation_id is a per-invocation audit handle returned in tail tool output (so feedback
        // can reference it); card content, decision_id and truncation stay deterministic.
        let rep_body = json_body(&repeat);
        assert_eq!(body["cards"], rep_body["cards"]);
        assert_eq!(body["decision_id"], rep_body["decision_id"]);
        assert!(body["operation_id"]
            .as_str()
            .unwrap_or("")
            .starts_with("op_"));
    }
}

#[test]
fn verify_statuses_and_budget_and_query_fallback() {
    let (_dir, mut store, fx) = fixture();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    let current = call_raw(
        &mut service,
        "verify",
        json!({"knowledge_id": fx.alpha.as_str(), "expected_revision": fx.alpha_rev}),
    );
    let current_body = ok_body(&current, 1200);
    assert_eq!(current_body["status"], "current", "{current_body}");
    assert_eq!(current_body["evidence_count"], 1, "{current_body}");
    assert!(current_body["summary"]
        .as_str()
        .unwrap()
        .contains("active revisions"));
    assert!(current_body["guidance"].is_string());

    let repeat = call_raw(
        &mut service,
        "verify",
        json!({"knowledge_id": fx.alpha.as_str(), "expected_revision": fx.alpha_rev}),
    );
    assert_eq!(body_text(&current), body_text(&repeat));

    let stale = ok_body(
        &call_raw(
            &mut service,
            "verify",
            json!({"knowledge_id": fx.alpha.as_str(), "expected_revision": "rev_old_stale"}),
        ),
        1200,
    );
    assert_eq!(stale["status"], "stale");
    assert_eq!(stale["current_revision"], fx.alpha_rev.as_str());
    assert!(stale["summary"].is_string());

    let query_hit = ok_body(
        &call_raw(
            &mut service,
            "verify",
            json!({"query": "Distributed Budget Protocol"}),
        ),
        1200,
    );
    assert_eq!(query_hit["status"], "current", "{query_hit}");
    assert_eq!(query_hit["matched_by"], "query");
    assert_eq!(query_hit["id"], fx.alpha.as_str());

    let query_miss = ok_body(
        &call_raw(
            &mut service,
            "verify",
            json!({"query": "zzqqxxnonexistenttoken"}),
        ),
        1200,
    );
    assert_eq!(query_miss["status"], "not_found");

    let missing = ok_body(
        &call_raw(
            &mut service,
            "verify",
            json!({"knowledge_id": "kno_does_not_exist"}),
        ),
        1200,
    );
    assert_eq!(missing["status"], "not_found");

    for bad in [json!({}), json!({"knowledge_id": ""}), json!({"query": ""})] {
        let err = call_raw(&mut service, "verify", bad);
        assert_eq!(err["isError"], true);
        assert!(json_body(&err).get("error").is_some());
    }

    // Merge beta into alpha -> inactive with redirect; deprecate gamma -> inactive state.
    gswiki_engine::merge_objects(service.store, &fx.alpha, &fx.beta, "test merge").unwrap();
    service
        .store
        .connection()
        .execute(
            "UPDATE knowledge_object SET state='deprecated' WHERE knowledge_id=?1",
            [fx.gamma.as_str()],
        )
        .unwrap();
    let merged = ok_body(
        &call_raw(
            &mut service,
            "verify",
            json!({"knowledge_id": fx.beta.as_str()}),
        ),
        1200,
    );
    assert_eq!(merged["status"], "inactive", "{merged}");
    assert_eq!(merged["state"], "merged");
    assert_eq!(merged["redirected_to"], fx.alpha.as_str());

    let deprecated = ok_body(
        &call_raw(
            &mut service,
            "verify",
            json!({"knowledge_id": fx.gamma.as_str()}),
        ),
        1200,
    );
    assert_eq!(deprecated["status"], "inactive");
    assert_eq!(deprecated["state"], "deprecated");

    let tiny = call_raw(
        &mut service,
        "verify",
        json!({"knowledge_id": fx.alpha.as_str(), "max_chars": 256}),
    );
    assert!(body_text(&tiny).chars().count() <= 256);
    assert!(json_body(&tiny).is_object());
}

#[test]
fn propose_modes_stage_review_without_auto_publish_and_separate_author() {
    let (_dir, mut store, fx) = fixture();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    let capture = call_raw(
        &mut service,
        "propose",
        json!({"content": "Agent native capture content", "subject": "budget", "kind": "decision", "tags": ["budget", "rule"]}),
    );
    let cap_body = ok_body(&capture, 1200);
    assert_eq!(cap_body["mode"], "capture");
    assert_eq!(cap_body["captured"], true);
    assert!(cap_body["id"].as_str().unwrap().starts_with("cap_"));
    assert!(cap_body["status"].is_string());

    for bad in [
        json!({"mode": "unknown"}),
        json!({"mode": "capture", "content": "short"}),
        json!({"mode": "capture", "content": "valid content here", "kind": "bogus"}),
        json!({"mode": "capture", "content": "valid content here", "tags": [1]}),
        json!({"mode": "relation", "subject_id": fx.alpha.as_str(), "object_id": fx.beta.as_str()}),
        json!({"mode": "relation", "subject_id": fx.alpha.as_str(), "object_id": fx.beta.as_str(), "predicate_id": "projects_to", "rationale": "supported relation", "evidence_ids": []}),
        json!({"mode": "summary", "knowledge_id": fx.alpha.as_str(), "summary": "tiny", "rationale": "why", "evidence_ids": [fx.evidence.as_str()]}),
    ] {
        let err = call_raw(&mut service, "propose", bad.clone());
        assert_eq!(err["isError"], true, "expected error for {bad}: {err}");
        assert!(json_body(&err).get("error").is_some());
    }

    let relation_args = json!({
        "mode": "relation",
        "subject_id": fx.alpha.as_str(),
        "object_id": fx.beta.as_str(),
        "predicate_id": "projects_to",
        "rationale": "The linked evidence explicitly supports the protocol consumer link",
        "confidence": 0.9,
        "evidence_ids": [fx.evidence.as_str()]
    });
    let rel = call_raw(&mut service, "propose", relation_args);
    let rel_body = ok_body(&rel, 1200);
    assert_eq!(rel_body["mode"], "relation");
    let ids = rel_body["proposal_ids"].as_array().unwrap();
    assert_eq!(ids.len(), 1, "{rel_body}");
    assert!(
        ["proposed", "needs_evidence", "rejected"].contains(&rel_body["status"].as_str().unwrap())
    );
    assert_eq!(rel_body["note"], "submitted_for_review_not_published");

    let proposal_id = ids[0].as_str().unwrap().to_owned();
    let (db_status, author): (String, String) = service
        .store
        .connection()
        .query_row(
            "SELECT status, actor FROM canonical_workshop_proposal WHERE proposal_id=?1",
            [&proposal_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_ne!(db_status, "applied", "propose must never auto-publish");
    assert!(author.starts_with("agent:"), "author was {author}");
    assert_ne!(
        author, "local",
        "author must differ from local HTTP reviewer"
    );

    // No Canonical relation was auto-created from the candidate.
    let relation_edges: i64 = service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM relation_participant rp JOIN knowledge_object ko ON ko.head_revision=rp.revision_id WHERE rp.target_id=?1",
            [fx.beta.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(relation_edges, 0, "proposal created an unreviewed relation");

    // An independent reviewer (local principal actor "local") can apply it.
    let applied = call_raw(
        &mut service,
        "knowledge_apply",
        json!({"proposal_id": proposal_id, "confirmed": true}),
    );
    assert_ne!(
        applied["isError"], true,
        "independent reviewer should apply: {applied}"
    );

    // Summary mode fills expected_revision from current head and stays unapplied.
    let sum = call_raw(
        &mut service,
        "propose",
        json!({
            "mode": "summary",
            "knowledge_id": fx.alpha.as_str(),
            "summary": "A reviewed summary candidate grounded in the linked excerpt",
            "rationale": "The linked evidence supports this clearer wording",
            "evidence_ids": [fx.evidence.as_str()]
        }),
    );
    let sum_body = ok_body(&sum, 1200);
    assert_eq!(sum_body["mode"], "summary");
    assert_eq!(sum_body["proposal_ids"].as_array().unwrap().len(), 1);
    assert_ne!(sum_body["status"], "applied");

    let payload_json: String = service
        .store
        .connection()
        .query_row(
            "SELECT kr.payload_json FROM knowledge_object ko JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision WHERE ko.knowledge_id=?1",
            [fx.alpha.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(payload_json.contains("Only active revisions backed by linked evidence"));

    // Unlinked evidence fails validation inside workshop rather than publishing.
    let unlinked_ev = EvidenceId::new();
    let unlinked = call_raw(
        &mut service,
        "propose",
        json!({
            "mode": "summary",
            "knowledge_id": fx.alpha.as_str(),
            "summary": "Another summary candidate with unlinked evidence",
            "rationale": "Testing evidence gate",
            "evidence_ids": [unlinked_ev.as_str()]
        }),
    );
    let unlinked_body = ok_body(&unlinked, 1200);
    assert_eq!(unlinked_body["status"], "rejected");
}

#[test]
fn feedback_access_and_review_modes_preserve_rules() {
    let (_dir, mut store, fx) = fixture();
    let kid = fx.alpha.as_str().to_owned();
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_render_operation(
                operation_id,decision_id,rank_state_epoch,scope_type,scope_id,created_at
             ) VALUES ('op-an-1','dec-an-1',1,'harness','dsh','2026-12-24T00:00:00Z')",
            [],
        )
        .unwrap();
    store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_render_item(operation_id,knowledge_id,revision_id)
             VALUES ('op-an-1',?1,?2)",
            rusqlite::params![kid, fx.alpha_rev],
        )
        .unwrap();

    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);
    let access_args = json!({
        "mode": "access",
        "action": "exposed",
        "operation_id": "op-an-1",
        "decision_id": "dec-an-1",
        "rank_state_epoch": 1,
        "memory_scope": {"scope_type": "harness", "scope_id": "dsh"},
        "knowledge_ids": [kid]
    });
    let first = ok_body(
        &call_raw(&mut service, "feedback", access_args.clone()),
        1200,
    );
    assert_eq!(first["mode"], "access");
    assert_eq!(first["inserted"], 1);
    let second = ok_body(&call_raw(&mut service, "feedback", access_args), 1200);
    assert_eq!(second["duplicate"], 1);

    // Opened without event_id/occurred_at is rejected by the engine rules.
    let opened_bad = call_raw(
        &mut service,
        "feedback",
        json!({
            "mode": "access", "action": "opened", "operation_id": "op-an-1",
            "decision_id": "dec-an-1", "knowledge_ids": [kid]
        }),
    );
    assert_eq!(opened_bad["isError"], true, "{opened_bad}");
    assert!(json_body(&opened_bad).get("error").is_some());

    for bad in [
        json!({"mode": "bogus"}),
        json!({"mode": "access", "action": "exposed", "operation_id": "op-an-1", "decision_id": "d"}),
        json!({"mode": "review", "knowledge_id": kid}),
        json!({"mode": "review", "knowledge_id": kid, "quality": 6}),
        json!({"mode": "review", "knowledge_id": kid, "quality": -1}),
    ] {
        let err = call_raw(&mut service, "feedback", bad.clone());
        assert_eq!(err["isError"], true, "expected error for {bad}");
        assert!(json_body(&err).get("error").is_some());
    }

    let review = call_raw(
        &mut service,
        "feedback",
        json!({"mode": "review", "knowledge_id": kid, "quality": 4}),
    );
    let review_body = ok_body(&review, 1200);
    assert_eq!(review_body["mode"], "review");
    assert!(review_body["interval_days"].is_u64(), "{review_body}");
    assert!(review_body.get("repetitions").is_some());
}

#[test]
fn trace_audit_card_real_rows_and_budget() {
    let (_dir, mut store, fx) = fixture();
    // Add extra revisions so we can verify the recent-4 window.
    let mut current_rev = fx.alpha_rev.clone();
    for index in 0..5 {
        let receipt = CanonicalEngine::new(&mut store)
            .publish(
                fx.alpha.clone(),
                CanonicalPayload::Concept {
                    name: "Distributed Budget Protocol".into(),
                    aliases: vec![],
                    summary: format!("Only active revisions may be cited; revision {index}."),
                },
                Some(gswiki_domain::RevisionId::from_value(&current_rev).unwrap()),
                CommandControl::new("agent-native-test", "update", &format!("an-upd-{index}")),
            )
            .unwrap();
        current_rev = receipt.head_revisions[0].revision_id.as_str().to_owned();
    }
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);
    // Stage one summary proposal to appear in trace proposals.
    let _ = call_raw(
        &mut service,
        "propose",
        json!({
            "mode": "summary", "knowledge_id": fx.alpha.as_str(),
            "summary": "Traceable summary candidate for audit listing",
            "rationale": "Linked evidence supports this audit summary",
            "evidence_ids": [fx.evidence.as_str()]
        }),
    );

    let response = call_raw(
        &mut service,
        "trace",
        json!({"knowledge_id": fx.alpha.as_str()}),
    );
    let body = ok_body(&response, 1800);
    assert_eq!(body["state"], "active");
    assert_eq!(body["head_revision"], current_rev);
    let revs = body["revisions"].as_array().unwrap();
    assert_eq!(revs.len(), 4, "{body}");
    assert_eq!(revs[0]["revision_id"], current_rev);
    for rev in revs {
        assert!(rev["created_at"].is_string());
    }
    let evidence = body["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0]["evidence_id"], fx.evidence.as_str());
    assert!(evidence[0]["locator"].is_string());
    let proposals = body["proposals"].as_array().unwrap();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0]["kind"], "summary");
    assert!(proposals[0]["status"].is_string());
    assert!(proposals[0]["proposal_id"].is_string());

    let repeat = call_raw(
        &mut service,
        "trace",
        json!({"knowledge_id": fx.alpha.as_str()}),
    );
    assert_eq!(body_text(&response), body_text(&repeat));

    let missing = ok_body(
        &call_raw(&mut service, "trace", json!({"knowledge_id": "kno_nope"})),
        1800,
    );
    assert_eq!(missing["status"], "not_found");

    for budget in [300_usize, 256] {
        let small = call_raw(
            &mut service,
            "trace",
            json!({"knowledge_id": fx.alpha.as_str(), "max_chars": budget}),
        );
        ok_body(&small, budget);
    }

    let bad = call_raw(&mut service, "trace", json!({}));
    assert_eq!(bad["isError"], true);
    assert!(json_body(&bad).get("error").is_some());
}

#[test]
fn recall_then_feedback_closed_loop_records_only_returned_cards() {
    let (_dir, mut store, _fx) = fixture();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    let recall_res = call_raw(
        &mut service,
        "recall",
        json!({
            "query": "Distributed Budget Protocol",
            "limit": 1,
            "max_chars": 1800
        }),
    );
    let rec = ok_body(&recall_res, 1800);
    let op_id = rec["operation_id"].as_str().unwrap_or("").to_owned();
    let decision_id = rec["decision_id"].as_str().unwrap_or("").to_owned();
    assert!(!op_id.is_empty(), "recall must return operation_id: {rec}");
    assert!(
        !decision_id.is_empty(),
        "recall must return decision_id: {rec}"
    );
    let cards = rec["cards"].as_array().unwrap();
    assert_eq!(cards.len(), 1);
    let returned_id = cards[0]["id"].as_str().unwrap().to_owned();

    // opened must succeed on a returned card (recall persisted render evidence only for returned cards)
    let opened = call_raw(
        &mut service,
        "feedback",
        json!({
            "mode": "access",
            "action": "opened",
            "operation_id": op_id,
            "decision_id": decision_id,
            "knowledge_ids": [returned_id.clone()]
        }),
    );
    let opened_val = ok_body(&opened, 1200);
    assert_eq!(
        opened_val["inserted"].as_u64().unwrap_or(0),
        1,
        "opened should insert once: {opened_val}"
    );

    // Repeating identical opened event is idempotent duplicate, never double-counted
    let opened_again = call_raw(
        &mut service,
        "feedback",
        json!({
            "mode": "access",
            "action": "opened",
            "operation_id": op_id,
            "decision_id": decision_id,
            "knowledge_ids": [returned_id]
        }),
    );
    let dup_val = ok_body(&opened_again, 1200);
    assert_eq!(
        dup_val["duplicate"].as_u64().unwrap_or(0),
        1,
        "repeat must be duplicate: {dup_val}"
    );
}

fn recall_contains(
    service: &mut McpService<'_>,
    query: &str,
    scope: &Value,
    knowledge_id: &str,
) -> bool {
    let response = call_raw(
        service,
        "recall",
        json!({"query": query, "limit": 8, "memory_scope": scope}),
    );
    let body = ok_body(&response, 1800);
    body["cards"]
        .as_array()
        .unwrap()
        .iter()
        .any(|card| card["id"].as_str() == Some(knowledge_id))
}

fn recall_event_count(
    service: &McpService<'_>,
    knowledge_id: &str,
    scope_id: &str,
    event_kind: &str,
) -> i64 {
    service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log
             WHERE knowledge_id=?1 AND scope_type='session' AND scope_id=?2 AND event_kind=?3",
            rusqlite::params![knowledge_id, scope_id, event_kind],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn feedback_signal_schema_in_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);
    let list = service.handle(request(1, "tools/list", json!({}))).unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    let feedback = tools.iter().find(|t| t["name"] == "feedback").unwrap();
    let mode_enum = feedback["inputSchema"]["properties"]["mode"]["enum"]
        .as_array()
        .unwrap();
    assert!(mode_enum.iter().any(|m| m == "signal"), "{mode_enum:?}");
    assert_eq!(
        feedback["inputSchema"]["properties"]["verdict"]["enum"],
        json!(["unhelpful", "wrong", "restore"])
    );
    assert_eq!(
        feedback["inputSchema"]["properties"]["verdict"]["type"],
        "string"
    );
    let feedback_desc = feedback["description"].as_str().unwrap();
    assert!(feedback_desc.contains("signal"), "{feedback_desc}");
    assert!(
        feedback_desc.contains("When NOT to call"),
        "{feedback_desc}"
    );

    let propose = tools.iter().find(|t| t["name"] == "propose").unwrap();
    let props = propose["inputSchema"]["properties"].as_object().unwrap();
    assert_eq!(props["source_ref"]["type"], "string");
    assert_eq!(props["untrusted"]["type"], "boolean");
    assert!(propose["description"]
        .as_str()
        .unwrap()
        .contains("untrusted:true"));
}

#[test]
fn feedback_signal_wrong_suppresses_only_target_scope_and_restores() {
    let (_dir, mut store, _fx) = fixture();
    let (marker, _) = publish_concept(
        &mut store,
        "Zephyr Quarantine Signal Marker",
        "Zephyr quarantine marker rule suppresses only within one session scope.",
        "an-signal-marker",
    );
    let kid = marker.as_str().to_owned();
    let query = "Zephyr Quarantine Signal Marker";
    let scope_a = json!({"scope_type": "session", "scope_id": "sess_sig_a"});
    let scope_b = json!({"scope_type": "session", "scope_id": "sess_sig_b"});
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    assert!(recall_contains(&mut service, query, &scope_a, &kid));
    assert!(recall_contains(&mut service, query, &scope_b, &kid));

    let suppress = json!({
        "mode": "signal", "verdict": "unhelpful", "knowledge_id": kid,
        "memory_scope": scope_a
    });
    let first = ok_body(&call_raw(&mut service, "feedback", suppress.clone()), 1200);
    assert_eq!(first["mode"], "signal");
    assert_eq!(first["verdict"], "unhelpful");
    assert_eq!(first["knowledge_id"], kid);
    assert_eq!(first["applied"], true);
    assert_eq!(first["note"], "reversible_scoped_recall_change");
    assert_eq!(first["scope"], scope_a);
    assert!(!recall_contains(&mut service, query, &scope_a, &kid));
    assert!(recall_contains(&mut service, query, &scope_b, &kid));

    // Retrying the same derived-event operation must not append another event.
    let _ = ok_body(&call_raw(&mut service, "feedback", suppress), 1200);
    assert!(!recall_contains(&mut service, query, &scope_a, &kid));
    assert_eq!(
        recall_event_count(&service, &kid, "sess_sig_a", "retired"),
        1
    );

    // Restore brings it back only in scope A, and repeated restore is idempotent.
    let restore = json!({
        "mode": "signal", "verdict": "restore", "knowledge_id": kid,
        "memory_scope": scope_a
    });
    let restored = ok_body(&call_raw(&mut service, "feedback", restore.clone()), 1200);
    assert_eq!(restored["verdict"], "restore");
    assert!(recall_contains(&mut service, query, &scope_a, &kid));
    assert!(recall_contains(&mut service, query, &scope_b, &kid));
    let _ = ok_body(&call_raw(&mut service, "feedback", restore), 1200);
    assert_eq!(
        recall_event_count(&service, &kid, "sess_sig_a", "restored"),
        1
    );

    // A new unhelpful cycle must not be swallowed by the first cycle's event_id.
    let suppress_again = json!({
        "mode": "signal", "verdict": "unhelpful", "knowledge_id": kid,
        "memory_scope": scope_a
    });
    let _ = ok_body(
        &call_raw(&mut service, "feedback", suppress_again.clone()),
        1200,
    );
    assert!(!recall_contains(&mut service, query, &scope_a, &kid));
    assert_eq!(
        recall_event_count(&service, &kid, "sess_sig_a", "retired"),
        2
    );
    let _ = ok_body(&call_raw(&mut service, "feedback", suppress_again), 1200);
    assert_eq!(
        recall_event_count(&service, &kid, "sess_sig_a", "retired"),
        2
    );
    assert!(recall_contains(&mut service, query, &scope_b, &kid));

    // Caller-supplied event_id also deduplicates explicit retries.
    let explicit_restore = json!({
        "mode": "signal", "verdict": "restore", "knowledge_id": kid,
        "memory_scope": scope_a, "event_id": "ev_sig_explicit_restore_1"
    });
    let _ = ok_body(
        &call_raw(&mut service, "feedback", explicit_restore.clone()),
        1200,
    );
    assert!(recall_contains(&mut service, query, &scope_a, &kid));
    let replay = ok_body(&call_raw(&mut service, "feedback", explicit_restore), 1200);
    assert_eq!(replay["applied"], true);
    assert!(recall_contains(&mut service, query, &scope_a, &kid));

    // verdict="wrong" also retires only in the given scope.
    let wrong = ok_body(
        &call_raw(
            &mut service,
            "feedback",
            json!({
                "mode": "signal", "verdict": "wrong", "knowledge_id": kid,
                "memory_scope": scope_a
            }),
        ),
        1200,
    );
    assert_eq!(wrong["verdict"], "wrong");
    assert!(!recall_contains(&mut service, query, &scope_a, &kid));
    assert!(recall_contains(&mut service, query, &scope_b, &kid));
}

#[test]
fn feedback_signal_requires_memory_scope_and_valid_verdict() {
    let (_dir, mut store, fx) = fixture();
    let kid = fx.alpha.as_str().to_owned();
    let scope = json!({"scope_type": "session", "scope_id": "sess_sig_err"});
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    let missing_scope = call_raw(
        &mut service,
        "feedback",
        json!({"mode": "signal", "verdict": "wrong", "knowledge_id": kid}),
    );
    assert_eq!(missing_scope["isError"], true);
    let err_body = json_body(&missing_scope);
    let message = err_body["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains(
            "memory_scope is required for signal feedback so suppression never leaks across agents/sessions"
        ),
        "{err_body}"
    );

    for bad in [
        json!({"mode": "signal", "verdict": "unhelpful", "knowledge_id": kid, "memory_scope": {"scope_type": "session", "scope_id": ""}}),
        json!({"mode": "signal", "verdict": "unhelpful", "knowledge_id": kid, "memory_scope": "global"}),
        json!({"mode": "signal", "knowledge_id": kid, "memory_scope": scope}),
        json!({"mode": "signal", "verdict": "bogus", "knowledge_id": kid, "memory_scope": scope}),
        json!({"mode": "signal", "verdict": "unhelpful", "knowledge_id": KnowledgeId::new().as_str(), "memory_scope": scope}),
    ] {
        let err = call_raw(&mut service, "feedback", bad.clone());
        assert_eq!(err["isError"], true, "expected error for {bad}: {err}");
        assert!(json_body(&err).get("error").is_some(), "{err}");
    }
}

#[test]
fn feedback_signal_readonly_principal_denied_eperm() {
    let (_dir, mut store, fx) = fixture();
    let token = gswiki_engine::access::AccessToken {
        token_id: "tok_sig_readonly".into(),
        label: "read-only-signal".into(),
        scopes: vec!["read".into(), "search".into()],
        created_at: "2026-01-01T00:00:00Z".into(),
        expires_at: None,
        last_used_at: None,
        revoked_at: None,
    };
    let mut service = McpService::new(&mut store)
        .with_surface(McpSurface::AgentNative)
        .with_principal(Principal::from_token(&token));
    let denied = call_raw(
        &mut service,
        "feedback",
        json!({
            "mode": "signal", "verdict": "unhelpful", "knowledge_id": fx.alpha.as_str(),
            "memory_scope": {"scope_type": "session", "scope_id": "sess_sig_ro"}
        }),
    );
    assert_eq!(denied["isError"], true);
    assert!(body_text(&denied).contains("EPERM"), "{denied}");
    assert_eq!(
        recall_event_count(&service, fx.alpha.as_str(), "sess_sig_ro", "retired"),
        0
    );
}

#[test]
fn propose_capture_untrusted_source_stays_pending_with_tags() {
    let (_dir, mut store, _fx) = fixture();
    let count_objects = |store: &Store| -> i64 {
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM knowledge_object", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    let before = count_objects(&store);
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    let untrusted = ok_body(
        &call_raw(
            &mut service,
            "propose",
            json!({
                "mode": "capture",
                "content": "External scraped claim about Zephyr quarantine protocol",
                "source_ref": "https://example.test/page",
                "untrusted": true,
                "tags": ["external", "untrusted-source"]
            }),
        ),
        1200,
    );
    assert_eq!(untrusted["status"], "pending");
    assert_eq!(untrusted["trust"], "untrusted_staging_only");
    let capture_id = untrusted["id"].as_str().unwrap().to_owned();
    let (status, tags, source_ref, canonical_id): (String, String, Option<String>, Option<String>) =
        service
            .store
            .connection()
            .query_row(
                "SELECT status, tags, source_ref, knowledge_id FROM canonical_capture WHERE capture_id=?1",
                [&capture_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(source_ref.as_deref(), Some("https://example.test/page"));
    assert!(
        canonical_id.is_none(),
        "untrusted capture must not link Canonical"
    );
    let tag_items: Vec<&str> = tags.split_whitespace().collect();
    assert!(tag_items.contains(&"external"), "{tags}");
    assert_eq!(
        tag_items
            .iter()
            .filter(|t| **t == "untrusted-source")
            .count(),
        1,
        "tag must be deduplicated: {tags}"
    );

    // untrusted=true without caller tags still attaches the trust marker.
    let bare_untrusted = ok_body(
        &call_raw(
            &mut service,
            "propose",
            json!({
                "mode": "capture",
                "content": "Another unverified scrape from an external page",
                "source_ref": "https://example.test/other",
                "untrusted": true
            }),
        ),
        1200,
    );
    let bare_tags: String = service
        .store
        .connection()
        .query_row(
            "SELECT tags FROM canonical_capture WHERE capture_id=?1",
            [bare_untrusted["id"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(bare_tags
        .split_whitespace()
        .any(|t| t == "untrusted-source"));

    // Ordinary capture does not gain the untrusted marker or trust field.
    let normal = ok_body(
        &call_raw(
            &mut service,
            "propose",
            json!({"mode": "capture", "content": "Ordinary local observation without external origin", "tags": ["local"]}),
        ),
        1200,
    );
    assert!(normal.get("trust").is_none(), "{normal}");
    assert_eq!(
        count_objects(&store),
        before,
        "propose must never publish Canonical"
    );
}

#[test]
fn verify_on_exposed_card_records_grounded_opened_once_and_global_scope_alias_works() {
    let (_dir, mut store, _fx) = fixture();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);

    let recall_res = call_raw(
        &mut service,
        "recall",
        json!({
            "query": "Distributed Budget Protocol",
            "limit": 1,
            "max_chars": 1800,
            "memory_scope": {"scope_type": "global", "scope_id": "global"}
        }),
    );
    let rec = ok_body(&recall_res, 1800);
    let cards = rec["cards"].as_array().unwrap();
    assert_eq!(cards.len(), 1, "global alias scope recall must work: {rec}");
    let kid = cards[0]["id"].as_str().unwrap().to_owned();

    let before: i64 = service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1 AND event_kind='opened'",
            [&kid],
            |r| r.get(0),
        )
        .unwrap();

    let v1 = call_raw(
        &mut service,
        "verify",
        json!({"knowledge_id": kid, "memory_scope": {"scope_type": "global"}}),
    );
    let v1v = ok_body(&v1, 1800);
    assert_eq!(v1v["status"], "current");
    assert_eq!(
        v1v["feedback_opened"], "recorded",
        "verify should record factual opened on exposed item: {v1v}"
    );

    let after_first: i64 = service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1 AND event_kind='opened'",
            [&kid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(after_first, before + 1);

    let v2 = call_raw(&mut service, "verify", json!({"knowledge_id": kid}));
    let v2v = ok_body(&v2, 1800);
    assert_eq!(
        v2v["feedback_opened"], "duplicate",
        "re-verify must be idempotent via deterministic event_id: {v2v}"
    );
    let after_second: i64 = service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1 AND event_kind='opened'",
            [&kid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        after_second, after_first,
        "idempotent retry must not add duplicate opened events"
    );
}

#[test]
fn global_scope_normalization_does_not_relax_non_global_validation() {
    let (_dir, mut store, _fx) = fixture();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);
    let bad = call_raw(
        &mut service,
        "recall",
        json!({"query": "Distributed", "memory_scope": {"scope_type": "session"}}),
    );
    assert_eq!(
        bad.get("isError").and_then(serde_json::Value::as_bool),
        Some(true),
        "session scope without scope_id must fail: {bad}"
    );
}

#[test]
fn verify_on_read_only_pool_store_records_open_only_for_authorized_principal() {
    let (dir, mut store, _fx) = fixture();
    let (kid, before_count) = {
        let mut service = McpService::new(&mut store).with_surface(McpSurface::AgentNative);
        let recall_res = call_raw(
            &mut service,
            "recall",
            json!({"query": "Distributed Budget Protocol", "limit": 1, "max_chars": 1800}),
        );
        let rec = ok_body(&recall_res, 1800);
        let kid = rec["cards"][0]["id"].as_str().unwrap().to_owned();
        let cnt: i64 = service.store.connection().query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1 AND event_kind='opened'",
            [&kid], |r| r.get(0)).unwrap();
        (kid, cnt)
    };
    drop(store);

    // 1. Authorized principal on PRAGMA query_only=ON Store (exact HTTP ReadPool mode) -> records via short writer.
    let mut ro_store = gswiki_engine::Store::open_read_only(dir.path()).unwrap();
    {
        let mut service = McpService::new(&mut ro_store)
            .with_surface(McpSurface::AgentNative)
            .with_principal(crate::security::Principal::local_owner());
        let v = call_raw(&mut service, "verify", json!({"knowledge_id": kid}));
        let val = ok_body(&v, 1800);
        assert_eq!(val["status"], "current");
        assert_eq!(
            val["feedback_opened"], "recorded",
            "authorized verify on read-only pool must record via short writer: {val}"
        );
    }
    drop(ro_store);

    // 2. Read-only principal (Principal::local() has Read/Search only) -> must NOT write even with render present.
    let mut ro_store2 = gswiki_engine::Store::open_read_only(dir.path()).unwrap();
    {
        let mut service = McpService::new(&mut ro_store2)
            .with_surface(McpSurface::AgentNative)
            .with_principal(crate::security::Principal::local());
        let v = call_raw(&mut service, "verify", json!({"knowledge_id": kid}));
        let val = ok_body(&v, 1800);
        assert_eq!(val["status"], "current");
        assert_eq!(
            val["feedback_opened"], "skipped",
            "read-only principal must be skipped cleanly: {val}"
        );
    }
    drop(ro_store2);

    let rw_check = gswiki_engine::Store::open(dir.path()).unwrap();
    let final_count: i64 = rw_check.connection().query_row(
        "SELECT COUNT(*) FROM canonical_memory_event_log WHERE knowledge_id=?1 AND event_kind='opened'",
        [&kid], |r| r.get(0)).unwrap();
    assert_eq!(final_count, before_count + 1, "exactly one opened event from authorized verify only (read-only token added zero): {final_count} vs {before_count}");
}
