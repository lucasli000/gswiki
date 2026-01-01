#![allow(clippy::unwrap_used)]

use gswiki_domain::{CanonicalPayload, KnowledgeId};
use gswiki_engine::{CanonicalEngine, CommandControl, SearchOutcome, Store};
use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn mcp_stdio_and_cli_return_equivalent_semantics() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path()).unwrap();
    let knowledge_id = KnowledgeId::new();
    CanonicalEngine::new(&mut store)
        .publish(
            knowledge_id.clone(),
            CanonicalPayload::Concept {
                name: "Audited MCP Equivalent".into(),
                aliases: vec![],
                summary: "same result through CLI and MCP".into(),
            },
            None,
            CommandControl::new("transport-test", "publish fixture", "transport-publish"),
        )
        .unwrap();
    drop(store);
    let binary = env!("CARGO_BIN_EXE_gswiki");
    let cli_output = Command::new(binary)
        .arg("search")
        .arg("--root")
        .arg(directory.path())
        .arg("--query")
        .arg("Audited")
        .arg("--limit")
        .arg("10")
        .output()
        .unwrap();
    assert!(
        cli_output.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_output.stderr)
    );
    let cli: SearchOutcome = serde_json::from_slice(&cli_output.stdout).unwrap();

    let mut child = Command::new(binary)
        .arg("mcp")
        .arg("--root")
        .arg(directory.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let requests = vec![
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"canonical_search","arguments":{"query":"Audited","limit":10}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}),
    ];
    for request in requests {
        stdin
            .write_all(serde_json::to_string(&request).unwrap().as_bytes())
            .unwrap();
        stdin.write_all(b"\n").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Audited"));
    let messages: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(messages.len(), 3);
    let search = messages.iter().find(|message| message["id"] == 2).unwrap();
    let text = search["result"]["content"][0]["text"].as_str().unwrap();
    let mcp: SearchOutcome = serde_json::from_str(text).unwrap();

    let cli_semantics: Vec<_> = cli
        .slice
        .items
        .iter()
        .map(|item| (&item.knowledge_id, &item.revision_id))
        .collect();
    let mcp_semantics: Vec<_> = mcp
        .slice
        .items
        .iter()
        .map(|item| (&item.knowledge_id, &item.revision_id))
        .collect();
    assert_eq!(cli_semantics, mcp_semantics);
    assert_eq!(mcp_semantics[0].0, &knowledge_id);
    assert_eq!(cli.snapshot_id, mcp.snapshot_id);
    assert_eq!(cli.candidate_root.hash, mcp.candidate_root.hash);
    assert_eq!(cli.fusion_root.hash, mcp.fusion_root.hash);
    assert_eq!(cli.slice.selected_relations, mcp.slice.selected_relations);
    assert_eq!(cli.slice.coverage.complete, mcp.slice.coverage.complete);
    assert_ne!(cli.operation_id, mcp.operation_id);
    assert!(!text.contains("splat_id"));
    assert!(messages.iter().find(|message| message["id"] == 3).is_some());
}
