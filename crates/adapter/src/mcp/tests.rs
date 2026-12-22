use super::*;
use gswiki_domain::CanonicalPayload;
use gswiki_engine::CommandControl;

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
    assert_eq!(tools.len(), 48);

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
    assert_eq!(legacy.len(), 42);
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
        42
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
