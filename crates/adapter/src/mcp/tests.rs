use super::*;
use gswiki_domain::{CanonicalPayload, EvidenceId, SourceId, SourceRevisionId};
use gswiki_engine::{CommandControl, EvidenceService, RegisterEvidenceInput};

fn request(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn tool_payload(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

#[test]
fn initialize_and_list_tools() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let initialized = service
        .handle(request(
            1,
            "initialize",
            json!({"protocolVersion": DEFAULT_PROTOCOL}),
        ))
        .unwrap();
    assert_eq!(initialized["result"]["protocolVersion"], DEFAULT_PROTOCOL);
    let tools = service.handle(request(2, "tools/list", json!({}))).unwrap();
    assert!(tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "knowledge_mine"));
}

#[test]
fn parses_surface_from_value() {
    assert_eq!(parse_surface(None), McpSurface::Full);
    assert_eq!(parse_surface(Some("core")), McpSurface::Core);
    assert_eq!(parse_surface(Some("full")), McpSurface::Full);
    // A typo must not silently drop 42 tools; it warns and stays on full.
    assert_eq!(parse_surface(Some("bogus")), McpSurface::Full);
    assert_eq!(McpSurface::Core.as_str(), "core");
    assert_eq!(parse_surface(Some("agent-native")).as_str(), "agent-native");
    assert_eq!(parse_surface(Some("bogus")).as_str(), "full");
}

#[test]
fn core_surface_lists_six_tools() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::Core);
    let response = service.handle(request(1, "tools/list", json!({}))).unwrap();
    let mut names: Vec<String> = response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["exec", "list", "read", "search", "state", "write"]);
}

#[test]
fn full_surface_has_core_and_deprecated_legacy() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::Full);
    let response = service.handle(request(1, "tools/list", json!({}))).unwrap();
    let tools = response["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 49);

    let core_names = ["read", "list", "write", "search", "exec", "state"];
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"read"));
    assert!(names.contains(&"knowledge_mine"));

    let legacy: Vec<&Value> = tools
        .iter()
        .filter(|tool| !core_names.contains(&tool["name"].as_str().unwrap()))
        .collect();
    assert_eq!(legacy.len(), 43);
    for tool in &legacy {
        let name = tool["name"].as_str().unwrap();
        assert!(
            successor(name).is_some(),
            "legacy tool {name} has no successor mapping"
        );
        assert!(
            tool["description"]
                .as_str()
                .unwrap()
                .starts_with("[deprecated → "),
            "legacy tool {name} is not marked deprecated"
        );
    }
    assert_eq!(
        legacy
            .iter()
            .filter(|tool| successor(tool["name"].as_str().unwrap()).is_some())
            .count(),
        43
    );
    let fs_read = tools.iter().find(|tool| tool["name"] == "fs_read").unwrap();
    assert!(fs_read["description"]
        .as_str()
        .unwrap()
        .starts_with("[deprecated → read]"));
}

#[test]
fn core_surface_covers_read_write_search_state() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::Core);
    let knowledge_id = KnowledgeId::new();
    CanonicalEngine::new(service.store)
        .publish(
            knowledge_id.clone(),
            CanonicalPayload::Concept {
                name: "Core Surface Concept".into(),
                aliases: vec![],
                summary: "visible through the core surface".into(),
            },
            None,
            CommandControl::new("mcp-test", "publish fixture", "mcp-core-surface"),
        )
        .unwrap();
    // `read` and `/index` read the derived search projection, which the first
    // search builds; warm it so the assertions hit the real read path.
    SearchService::new(service.store)
        .search(QuerySpec::for_text("Core Surface", 5))
        .unwrap();

    let written = service
        .handle(request(
            1,
            "tools/call",
            json!({
                "name": "write",
                "arguments": {
                    "path": "/proposals/n1.md",
                    "content": "# 提案标题\n\n提案正文内容"
                }
            }),
        ))
        .unwrap();
    let written = tool_payload(&written);
    let proposal_id = written["proposal_id"].as_str().unwrap();
    assert!(proposal_id.starts_with("fsp_"));

    let read = service
        .handle(request(
            2,
            "tools/call",
            json!({"name": "read", "arguments": {"path": format!("/k/{knowledge_id}.md")}}),
        ))
        .unwrap();
    let read = tool_payload(&read);
    assert_eq!(read["path"], format!("/k/{knowledge_id}.md"));
    assert!(read["content"].as_str().unwrap().contains("guidance:"));

    let prefix = &knowledge_id.as_str()[..2];
    let listing = service
        .handle(request(
            3,
            "tools/call",
            json!({"name": "list", "arguments": {"path": format!("/index/concept/{prefix}/")}}),
        ))
        .unwrap();
    let listing = tool_payload(&listing);
    assert!(!listing["entries"].as_array().unwrap().is_empty());

    let root = service
        .handle(request(
            4,
            "tools/call",
            json!({"name": "list", "arguments": {}}),
        ))
        .unwrap();
    let root = tool_payload(&root);
    assert_eq!(root["path"], "/");
    assert_eq!(root["entries"].as_array().unwrap().len(), 6);

    let proposals = service
        .handle(request(
            5,
            "tools/call",
            json!({"name": "list", "arguments": {"path": "/proposals"}}),
        ))
        .unwrap();
    let proposals = tool_payload(&proposals);
    assert!(proposals["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["proposal_id"] == proposal_id));

    let search = service
        .handle(request(
            6,
            "tools/call",
            json!({"name": "search", "arguments": {"query": "Core Surface", "limit": 5}}),
        ))
        .unwrap();
    let search = tool_payload(&search);
    assert!(!search["slice"]["items"].as_array().unwrap().is_empty());

    let state = service
        .handle(request(
            7,
            "tools/call",
            json!({"name": "state", "arguments": {}}),
        ))
        .unwrap();
    let state = tool_payload(&state);
    assert!(state.get("captures").is_some());
    assert!(state.get("quality").is_some());
}

#[test]
fn exec_agent_without_chat_is_explicit() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store).with_surface(McpSurface::Core);
    let response = service
        .handle(request(
            1,
            "tools/call",
            json!({"name": "exec", "arguments": {"action": "agent"}}),
        ))
        .unwrap();
    assert_eq!(response["result"]["isError"], true);
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("chat provider"), "{text}");
}

#[test]
fn search_get_and_audit_use_the_same_ids() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let knowledge_id = KnowledgeId::new();
    CanonicalEngine::new(service.store)
        .publish(
            knowledge_id.clone(),
            CanonicalPayload::Concept {
                name: "MCP Audited Concept".into(),
                aliases: vec![],
                summary: "visible through MCP".into(),
            },
            None,
            CommandControl::new("mcp-test", "publish fixture", "mcp-publish"),
        )
        .unwrap();
    let search = service
        .handle(request(
            2,
            "tools/call",
            json!({"name": "canonical_search", "arguments": {"query": "Audited", "limit": 5}}),
        ))
        .unwrap();
    let outcome = tool_payload(&search);
    assert_eq!(
        outcome["slice"]["items"][0]["knowledge_id"],
        knowledge_id.to_string()
    );
    assert!(outcome["candidate_root"]["hash"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    assert!(!outcome.to_string().contains("splat_id"));

    let operation_id = outcome["operation_id"].as_str().unwrap();
    let audit = service
        .handle(request(
            3,
            "tools/call",
            json!({"name": "audit_status", "arguments": {"operation_id": operation_id}}),
        ))
        .unwrap();
    assert_eq!(tool_payload(&audit)["operation_id"], operation_id);

    let get = service
            .handle(request(
                4,
                "tools/call",
                json!({"name": "canonical_get", "arguments": {"knowledge_id": knowledge_id.to_string()}}),
            ))
            .unwrap();
    assert_eq!(tool_payload(&get)["knowledge_id"], knowledge_id.to_string());
}

#[test]
fn workshop_tools_gate_ungrounded_model_output() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let subject = KnowledgeId::new();
    let object = KnowledgeId::new();
    for (id, name, key) in [
        (&subject, "Mining Subject", "mine-subject"),
        (&object, "Mining Object", "mine-object"),
    ] {
        CanonicalEngine::new(service.store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: "LLM workshop fixture".into(),
                },
                None,
                CommandControl::new("mcp-test", "publish fixture", key),
            )
            .unwrap();
    }
    let mined = service
        .handle(request(
            1,
            "tools/call",
            json!({"name": "knowledge_mine", "arguments": {"query": "Mining", "limit": 5}}),
        ))
        .unwrap();
    assert!(tool_payload(&mined)["proposal_contract"]["rule"]
        .as_str()
        .unwrap()
        .contains("Never treat"));
    let proposed = service
        .handle(request(
            2,
            "tools/call",
            json!({
                "name": "knowledge_propose",
                "arguments": {
                    "model": "test-model",
                    "actor": "test-agent",
                    "relations": [{
                        "subject_id": subject,
                        "object_id": object,
                        "predicate_id": "related_to",
                        "rationale": "Ungrounded model guess",
                        "confidence": 0.99,
                        "evidence_ids": []
                    }],
                    "cleaning": []
                }
            }),
        ))
        .unwrap();
    let proposal = tool_payload(&proposed);
    assert_eq!(proposal["items"][0]["status"], "needs_evidence");
    assert_eq!(proposal["items"][0]["actor"], "local");
    let proposal_id = proposal["items"][0]["proposal_id"].as_str().unwrap();
    let applied = service
            .handle(request(
                3,
                "tools/call",
                json!({"name": "knowledge_apply", "arguments": {"proposal_id": proposal_id, "confirmed": true}}),
            ))
            .unwrap();
    assert_eq!(applied["result"]["isError"], true);
}

#[test]
fn tool_failures_are_explicit() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let unknown = service
        .handle(request(
            1,
            "tools/call",
            json!({"name": "missing_tool", "arguments": {}}),
        ))
        .unwrap();
    assert_eq!(unknown["result"]["isError"], true);
    let method = service
        .handle(request(2, "missing/method", json!({})))
        .unwrap();
    assert_eq!(method["error"]["code"], -32601);
}

#[test]
fn write_proposal_cannot_promote_memory_into_canonical() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let token = gswiki_engine::access::AccessToken {
        token_id: "tok_write".into(),
        label: "proposal".into(),
        scopes: vec!["read".into(), "search".into(), "write-proposal".into()],
        created_at: "2026-01-01T00:00:00Z".into(),
        expires_at: None,
        last_used_at: None,
        revoked_at: None,
    };
    let mut service =
        McpService::new(&mut store).with_principal(crate::security::Principal::from_token(&token));
    let written = service
        .handle(request(
            1,
            "tools/call",
            json!({
                "name": "memory_write",
                "arguments": {"content": "proposal token must not publish", "type": "knowledge"}
            }),
        ))
        .unwrap();
    assert_eq!(written["result"]["isError"], true);
    let consolidated = service
        .handle(request(
            2,
            "tools/call",
            json!({"name": "memory_consolidate", "arguments": {"dry_run": false}}),
        ))
        .unwrap();
    assert_eq!(consolidated["result"]["isError"], true);
    let imported = service
        .handle(request(
            3,
            "tools/call",
            json!({
                "name": "memory_batch_import",
                "arguments": {
                    "items": [{"content": "batch import must not publish", "type": "knowledge"}]
                }
            }),
        ))
        .unwrap();
    assert_eq!(imported["result"]["isError"], true);
    let captures: i64 = service
        .store
        .connection()
        .query_row("SELECT COUNT(*) FROM canonical_capture", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(captures, 0, "denied write must not stage a capture");
}

fn mcp_principal(token_id: &str) -> crate::security::Principal {
    crate::security::Principal::from_token(&gswiki_engine::access::AccessToken {
        token_id: token_id.into(),
        label: "test".into(),
        scopes: vec!["admin".into()],
        created_at: "2026-01-01T00:00:00Z".into(),
        expires_at: None,
        last_used_at: None,
        revoked_at: None,
    })
}

fn mcp_relation_fixture(store: &mut Store) -> (KnowledgeId, KnowledgeId, EvidenceId) {
    let subject = KnowledgeId::new();
    let object = KnowledgeId::new();
    let revision = CanonicalEngine::new(store)
        .publish(
            subject.clone(),
            CanonicalPayload::Concept {
                name: "MCP Workshop Subject".into(),
                aliases: vec![],
                summary: "A subject with linked evidence".into(),
            },
            None,
            CommandControl::new("fixture", "subject", "mcp-workshop-subject"),
        )
        .unwrap()
        .head_revisions[0]
        .revision_id
        .clone();
    CanonicalEngine::new(store)
        .publish(
            object.clone(),
            CanonicalPayload::Concept {
                name: "MCP Workshop Object".into(),
                aliases: vec![],
                summary: "An object for an audited relation".into(),
            },
            None,
            CommandControl::new("fixture", "object", "mcp-workshop-object"),
        )
        .unwrap();
    let evidence = EvidenceId::new();
    let source = SourceId::new();
    let source_revision = SourceRevisionId::new();
    let evidence_service = EvidenceService::new(store);
    evidence_service
        .register_source(&source, "test", "mcp-workshop-source")
        .unwrap();
    evidence_service
        .register_source_revision(
            &source_revision,
            &source,
            Some("1"),
            "hash",
            "2026-01-01T00:00:00Z",
        )
        .unwrap();
    evidence_service
        .register_evidence(&RegisterEvidenceInput {
            evidence_id: &evidence,
            source_revision_id: &source_revision,
            locator: "paragraph 1",
            excerpt: "The workshop subject explicitly projects to the object",
            content_hash: "excerpt-hash",
            subject_id: &subject,
            subject_revision: &revision,
            effect: "supports",
        })
        .unwrap();
    (subject, object, evidence)
}

#[test]
fn mcp_binds_author_and_reviewer_from_the_principal() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let (subject, object, evidence) = mcp_relation_fixture(&mut store);
    let mut service = McpService::new(&mut store).with_principal(mcp_principal("author"));
    let proposed = service
        .handle(request(
            1,
            "tools/call",
            json!({
                "name": "knowledge_propose",
                "arguments": {
                    "model": "test-model",
                    "actor": "forged-author",
                    "relations": [{
                        "subject_id": subject,
                        "object_id": object,
                        "predicate_id": "projects_to",
                        "rationale": "The linked evidence explicitly supports this relation",
                        "confidence": 0.9,
                        "evidence_ids": [evidence]
                    }],
                    "cleaning": []
                }
            }),
        ))
        .unwrap();
    let proposed = tool_payload(&proposed);
    assert_eq!(proposed["items"][0]["status"], "proposed");
    assert_eq!(proposed["items"][0]["actor"], "remote:author");
    let proposal_id = proposed["items"][0]["proposal_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let self_review = service
        .handle(request(
            2,
            "tools/call",
            json!({"name": "knowledge_apply", "arguments": {"proposal_id": proposal_id, "confirmed": true}}),
        ))
        .unwrap();
    assert_eq!(self_review["result"]["isError"], true);

    service = service.with_principal(mcp_principal("reviewer"));
    let applied = service
        .handle(request(
            3,
            "tools/call",
            json!({"name": "knowledge_apply", "arguments": {"proposal_id": proposal_id, "confirmed": true}}),
        ))
        .unwrap();
    assert_eq!(tool_payload(&applied)["status"], "applied");
    let actor: String = service
        .store
        .connection()
        .query_row(
            "SELECT actor FROM cleaning_changeset WHERE idempotency_key=?1",
            [format!("workshop:{proposal_id}")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(actor, "remote:reviewer");
}

#[test]
fn memory_access_schema_and_capability_are_registered() {
    assert_eq!(successor("memory_access"), Some("write"));
    assert_eq!(
        crate::security::tool_capability("memory_access"),
        crate::security::Capability::WriteProposal
    );
    let tools = tool_list_for(McpSurface::Full);
    let tool = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "memory_access")
        .expect("memory_access must be advertised");
    let schema = &tool["inputSchema"];
    let required: Vec<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(required.contains(&"action"));
    assert!(required.contains(&"operation_id"));
    assert_eq!(
        schema["required"],
        json!(["action", "operation_id", "decision_id", "knowledge_ids"])
    );
    assert_eq!(
        schema["properties"]["memory_scope"]["required"],
        json!(["scope_type", "scope_id"])
    );
    assert_eq!(
        schema["properties"]["action"]["enum"],
        json!(["exposed", "opened", "applied"])
    );
    assert_eq!(schema["properties"]["knowledge_ids"]["type"], "array");
    assert_eq!(
        schema["properties"]["knowledge_ids"]["items"]["type"],
        "string"
    );
    assert_eq!(schema["properties"]["memory_scope"]["type"], "object");
    for name in ["canonical_search", "memory_retrieve"] {
        let listed = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == name)
            .unwrap();
        assert_eq!(
            listed["inputSchema"]["properties"]["memory_scope"]["type"], "object",
            "{name} must accept memory_scope"
        );
    }
}

#[test]
fn memory_review_supports_idempotent_event_id_and_legacy_calls() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let listed = service.handle(request(1, "tools/list", json!({}))).unwrap();
    let review_tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "memory_review")
        .unwrap();
    assert_eq!(
        review_tool["inputSchema"]["properties"]["event_id"]["type"],
        "string"
    );
    assert_eq!(
        review_tool["inputSchema"]["properties"]["occurred_at"]["type"],
        "string"
    );
    assert_eq!(
        review_tool["inputSchema"]["properties"]["memory_scope"]["type"],
        "object"
    );
    assert_eq!(
        review_tool["inputSchema"]["required"],
        json!(["knowledge_id", "quality"])
    );

    let knowledge_id = KnowledgeId::new();
    CanonicalEngine::new(service.store)
        .publish(
            knowledge_id.clone(),
            CanonicalPayload::Concept {
                name: "MCP Review Concept".into(),
                aliases: vec![],
                summary: "review idempotency fixture".into(),
            },
            None,
            CommandControl::new("mcp-test", "publish fixture", "mcp-review-idem"),
        )
        .unwrap();

    let counted = |store: &Store| -> i64 {
        store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_kind='reviewed'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    let before = counted(service.store);
    let event_args = json!({
        "name": "memory_review",
        "arguments": {
            "knowledge_id": knowledge_id.as_str(),
            "quality": 4,
            "harness_id": "dsh",
            "event_id": "mcp-review-fixed-1",
            "occurred_at": "2026-12-24T09:00:00Z",
            "memory_scope": {"scope_type": "session", "scope_id": "sess-1"}
        }
    });
    let first = service
        .handle(request(2, "tools/call", event_args.clone()))
        .unwrap();
    assert_ne!(first["result"]["isError"], true, "{first}");
    assert_eq!(counted(service.store) - before, 1);
    let replay = service
        .handle(request(3, "tools/call", event_args))
        .unwrap();
    assert_ne!(replay["result"]["isError"], true, "{replay}");
    assert_eq!(
        counted(service.store) - before,
        1,
        "replay must not append reviewed rows"
    );
    assert_eq!(tool_payload(&first), tool_payload(&replay));

    let legacy = service
        .handle(request(
            4,
            "tools/call",
            json!({"name": "memory_review", "arguments": {
                "knowledge_id": knowledge_id.as_str(), "quality": 3
            }}),
        ))
        .unwrap();
    assert_ne!(legacy["result"]["isError"], true, "{legacy}");
    assert!(tool_payload(&legacy).get("interval_days").is_some());
}

#[test]
fn memory_access_requires_write_permission_and_validates_arguments() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();

    // Anonymous local principal has read/search only: hidden from list, denied on call.
    let mut anonymous =
        McpService::new(&mut store).with_principal(crate::security::Principal::local());
    let listed = anonymous
        .handle(request(1, "tools/list", json!({})))
        .unwrap();
    assert!(!listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "memory_access"));
    let denied = anonymous
        .handle(request(
            2,
            "tools/call",
            json!({"name": "memory_access", "arguments": {
                "action": "exposed", "operation_id": "op-1"
            }}),
        ))
        .unwrap();
    assert_eq!(denied["result"]["isError"], true);
    assert!(denied["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("EPERM"));

    // Owner passes permission; invalid payloads must fail validation, never hit an unknown-tool stub.
    let mut owner = McpService::new(&mut store);
    for bad in [
        json!({"action": "unknown", "operation_id": "op-1"}),
        json!({"action": "exposed"}),
        json!({"action": "exposed", "operation_id": "op-1", "knowledge_ids": "k1"}),
        json!({"action": "exposed", "operation_id": "op-1", "knowledge_ids": ["k1", 42]}),
    ] {
        let response = owner
            .handle(request(
                3,
                "tools/call",
                json!({"name": "memory_access", "arguments": bad}),
            ))
            .unwrap();
        assert_eq!(response["result"]["isError"], true, "{response}");
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("unknown tool"), "{text}");
    }
}

#[test]
fn memory_access_and_memory_retrieve_dispatch_scope_and_feedback() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let knowledge_id = KnowledgeId::new();
    CanonicalEngine::new(service.store)
        .publish(
            knowledge_id.clone(),
            CanonicalPayload::Concept {
                name: "Scoped Memory Access Concept".into(),
                aliases: vec![],
                summary: "visible through scoped memory_retrieve".into(),
            },
            None,
            CommandControl::new("mcp-test", "publish scope fixture", "mcp-scope-publish"),
        )
        .unwrap();

    // canonical_search accepts memory_scope and echoes it on the outcome.
    let search = service
        .handle(request(
            1,
            "tools/call",
            json!({"name": "canonical_search", "arguments": {
                "query": "Scoped Memory Access",
                "limit": 5,
                "memory_scope": {"scope_type": "harness", "scope_id": " DSH "}
            }}),
        ))
        .unwrap();
    assert_ne!(search["result"]["isError"], json!(true), "{search}");
    let outcome = tool_payload(&search);
    assert_eq!(outcome["memory_scope"]["scope_type"], "harness");
    assert_eq!(outcome["memory_scope"]["scope_id"], "dsh");

    // memory_retrieve keeps legacy results and appends operation identity + memory_scope.
    let retrieved = service
        .handle(request(
            2,
            "tools/call",
            json!({"name": "memory_retrieve", "arguments": {
                "query": "Scoped Memory Access",
                "memory_scope": {"scope_type": "harness", "scope_id": " DSH "}
            }}),
        ))
        .unwrap();
    assert_ne!(retrieved["result"]["isError"], json!(true), "{retrieved}");
    let body = tool_payload(&retrieved);
    assert!(body["results"].is_array());
    assert!(body["operation_id"].is_string());
    assert!(body.get("decision_id").is_some());
    assert!(body.get("rank_state_epoch").is_some());
    assert_eq!(body["memory_scope"]["scope_type"], "harness");
    assert_eq!(body["memory_scope"]["scope_id"], "dsh");

    let legacy = service
        .handle(request(
            3,
            "tools/call",
            json!({"name": "memory_retrieve", "arguments": {"query": "Scoped Memory Access"}}),
        ))
        .unwrap();
    let legacy_body = tool_payload(&legacy);
    assert!(legacy_body["results"].is_array());
    assert!(legacy_body["operation_id"].is_string());
    assert!(legacy_body["memory_scope"].is_null());
}

#[test]
fn memory_access_records_exposed_render_feedback_idempotently() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let knowledge_id = KnowledgeId::new();
    let published = CanonicalEngine::new(service.store)
        .publish(
            knowledge_id.clone(),
            CanonicalPayload::Concept {
                name: "Feedback Target Concept".into(),
                aliases: vec![],
                summary: "render manifest feedback target".into(),
            },
            None,
            CommandControl::new(
                "mcp-test",
                "publish feedback target",
                "mcp-feedback-publish",
            ),
        )
        .unwrap();
    let revision_id = published.head_revisions[0].revision_id.as_str().to_owned();
    let kid = knowledge_id.as_str().to_owned();
    service
        .store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_render_operation(
                operation_id,decision_id,rank_state_epoch,scope_type,scope_id,created_at
             ) VALUES (?1,?2,?3,?4,?5,?6)",
            rusqlite::params![
                "op-mcp-exposed-1",
                "dec-mcp-1",
                1_i64,
                "harness",
                "dsh",
                "2026-12-24T00:00:00Z"
            ],
        )
        .unwrap();
    service
        .store
        .connection()
        .execute(
            "INSERT INTO canonical_memory_render_item(operation_id,knowledge_id,revision_id)
             VALUES (?1,?2,?3)",
            rusqlite::params!["op-mcp-exposed-1", kid, revision_id],
        )
        .unwrap();

    let args = json!({
        "name": "memory_access",
        "arguments": {
            "action": "exposed",
            "operation_id": "op-mcp-exposed-1",
            "decision_id": "dec-mcp-1",
            "rank_state_epoch": 1,
            "memory_scope": {"scope_type": "harness", "scope_id": "dsh"},
            "knowledge_ids": [knowledge_id.as_str()]
        }
    });
    let first = service
        .handle(request(1, "tools/call", args.clone()))
        .unwrap();
    assert_ne!(first["result"]["isError"], json!(true), "{first}");
    let first_body = tool_payload(&first);
    assert_eq!(first_body["inserted"], 1, "{first_body}");
    assert_eq!(first_body["duplicate"], 0, "{first_body}");

    let second = service.handle(request(2, "tools/call", args)).unwrap();
    let second_body = tool_payload(&second);
    assert_eq!(second_body["inserted"], 0, "{second_body}");
    assert_eq!(second_body["duplicate"], 1, "{second_body}");
}

#[test]
fn memory_access_rejects_non_u64_rank_state_epoch_without_events() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let before: i64 = service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .unwrap();
    for bad in [json!(-1), json!("epoch"), json!("5"), json!(1.5)] {
        let response = service
            .handle(request(
                1,
                "tools/call",
                json!({"name": "memory_access", "arguments": {
                "action": "exposed",
                "operation_id": "op-bad-epoch",
                "decision_id": "dec-epoch",
                "rank_state_epoch": bad,
                "knowledge_ids": ["kno_test"]
                }}),
            ))
            .unwrap();
        assert_eq!(response["result"]["isError"], true, "{bad}: {response}");
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            text.contains("rank_state_epoch") && text.contains("non-negative integer"),
            "{bad}: {text}"
        );
    }
    let after: i64 = service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(before, after, "invalid epoch must not record any event");
}

#[test]
fn memory_review_without_occurred_at_replay_reuses_persisted_time() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let knowledge_id = KnowledgeId::new();
    CanonicalEngine::new(service.store)
        .publish(
            knowledge_id.clone(),
            CanonicalPayload::Concept {
                name: "MCP Auto Time Review".into(),
                aliases: vec![],
                summary: "review without occurred_at replay".into(),
            },
            None,
            CommandControl::new("mcp-test", "publish fixture", "mcp-auto-time-pub"),
        )
        .unwrap();

    let args = json!({
        "name": "memory_review",
        "arguments": {
            "knowledge_id": knowledge_id.as_str(),
            "quality": 4,
            "harness_id": "dsh",
            "event_id": "mcp-review-auto-time-1"
        }
    });
    let first = service
        .handle(request(1, "tools/call", args.clone()))
        .unwrap();
    assert_ne!(first["result"]["isError"], true, "{first}");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let second = service.handle(request(2, "tools/call", args)).unwrap();
    assert_ne!(second["result"]["isError"], true, "{second}");

    let rows: i64 = service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_kind='reviewed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1, "MCP replay without occurred_at must be idempotent");
}

#[test]
fn memory_access_rejects_empty_knowledge_ids_and_missing_decision_id() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let mut service = McpService::new(&mut store);
    let before: i64 = service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .unwrap();
    for (bad, expected_field) in [
        (
            json!({"action": "exposed", "operation_id": "op-1", "decision_id": "dec-1", "knowledge_ids": []}),
            "knowledge_ids",
        ),
        (
            json!({"action": "exposed", "operation_id": "op-1", "decision_id": "dec-1"}),
            "knowledge_ids",
        ),
        (
            json!({"action": "exposed", "operation_id": "op-1", "knowledge_ids": ["k1"]}),
            "decision_id",
        ),
        (
            json!({"action": "exposed", "operation_id": "op-1", "decision_id": "", "knowledge_ids": ["k1"]}),
            "decision_id",
        ),
        (
            json!({"action": "exposed", "operation_id": "op-1", "decision_id": "   ", "knowledge_ids": ["k1"]}),
            "decision_id",
        ),
    ] {
        let response = service
            .handle(request(
                1,
                "tools/call",
                json!({"name": "memory_access", "arguments": bad}),
            ))
            .unwrap();
        assert_eq!(response["result"]["isError"], true, "{bad}: {response}");
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains(expected_field),
            "{bad} should fail on {expected_field}, got: {text}"
        );
    }
    let after: i64 = service
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_memory_event_log",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        before, after,
        "rejected memory_access must not write events"
    );
}
