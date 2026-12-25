//! [修改内容→影响范围→验证方式]
//! C4 真实端到端集成测试：真实 `gswiki serve` 子进程 + 临时库 + 随机 loopback 端口，
//! 覆盖 TS/Python SDK MSP、HTTP capture/consolidate 跨 Harness 沉淀、真实 host.js active/shadow、
//! SQLite 曝光投影核对，以及 MCP stdio `memory_access` / `memory_write` 权限与持久化契约。
//! 只使用临时目录；任何失败输出都对 owner token 做脱敏。
//! 验证方式：cargo test -p gswiki --test harness_e2e -- --nocapture

#![allow(clippy::unwrap_used, clippy::expect_used)]

use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, QuerySpec, ValidInterval,
};
use gswiki_engine::{
    memory_event::{MemoryScope, MemoryScopeType},
    search::SearchService,
    CanonicalEngine, CommandControl, Store,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn redact(text: &str, token: &str) -> String {
    if token.is_empty() {
        text.to_owned()
    } else {
        text.replace(token, "<redacted>")
    }
}

fn publish_claim(store: &mut Store, text: &str) -> KnowledgeId {
    let id = KnowledgeId::new();
    CanonicalEngine::new(store)
        .publish(
            id.clone(),
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some(text.to_owned()),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            None,
            CommandControl::new("c4-e2e", "publish e2e fixture", id.as_str()),
        )
        .unwrap();
    id
}

fn search_hit_ids(store: &mut Store, query: &str, scoped: bool) -> Vec<String> {
    let spec = QuerySpec::for_text(query, 10);
    let mut service = SearchService::new(store);
    if scoped {
        service = service
            .with_memory_scope(MemoryScope::new(MemoryScopeType::Global, "").unwrap())
            .unwrap();
    }
    let outcome = service.search(spec).unwrap();
    outcome
        .slice
        .items
        .iter()
        .map(|item| item.knowledge_id.as_str().to_owned())
        .collect()
}

struct ServerGuard {
    child: Option<Child>,
}

impl ServerGuard {
    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn http_health_ok(port: u16) -> bool {
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(400)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    if stream
        .write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut buf = [0_u8; 64];
    match stream.read(&mut buf) {
        Ok(n) if n >= 12 => {
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
        }
        _ => false,
    }
}

fn wait_child_timeout(
    mut child: Child,
    timeout: Duration,
    label: &str,
    token: &str,
) -> std::process::Output {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().unwrap(),
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    let out = child.wait_with_output().unwrap();
                    panic!(
                        "{label} timed out after {timeout:?}; stderr={}",
                        redact(&String::from_utf8_lossy(&out.stderr), token)
                    );
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => panic!("{label} try_wait failed: {error}"),
        }
    }
}

fn run_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    label: &str,
    token: &str,
) -> std::process::Output {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd
        .spawn()
        .unwrap_or_else(|error| panic!("spawn {label} failed: {error}"));
    wait_child_timeout(child, timeout, label, token)
}

fn scalar_i64(store: &Store, sql: &str, param: &str) -> i64 {
    store
        .connection()
        .query_row(sql, [param], |row| row.get(0))
        .unwrap()
}

fn exposed_kids_for_op(store: &Store, operation_id: &str) -> Vec<String> {
    let mut statement = store
        .connection()
        .prepare(
            "SELECT DISTINCT knowledge_id FROM canonical_memory_event_log
             WHERE event_kind='exposed' AND json_extract(payload_json,'$.operation_id')=?1
             ORDER BY knowledge_id",
        )
        .unwrap();
    statement
        .query_map([operation_id], |row| row.get(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

const PYTHON_E2E: &str = r#"
import json, os, sys
from datetime import datetime, timezone
from gswiki_msp import GSWiki

def main():
    wiki = GSWiki("python-e2e-harness")
    scope = {"scope_type": "global", "scope_id": ""}
    cross_kw = os.environ["C4_CROSS_KEYWORD"]
    cross_kid = os.environ["C4_CROSS_KID"]
    rec = wiki.context(cross_kw, max_chars=3000, memory_limit=5, due_limit=0, memory_scope=scope)
    hit_ids = [h.get("knowledge_id") for h in rec.get("hits", [])]
    cross_ok = (
        cross_kid in rec.get("rendered_ids", [])
        or cross_kid in hit_ids
        or cross_kw in rec.get("injection", "")
    )
    assert cross_ok, "python cross-harness recall missed promoted capture"

    ctx = wiki.context("QuasarTokenBudgetControl", max_chars=1200, memory_limit=5, due_limit=0, memory_scope=scope)
    assert ctx.get("operation_id"), "python context missing operation_id"
    assert isinstance(ctx.get("rendered_ids"), list) and len(ctx["rendered_ids"]) > 0, "python missing rendered_ids"
    base = {
        "operation_id": ctx["operation_id"],
        "decision_id": ctx.get("decision_id"),
        "memory_scope": scope,
        "knowledge_ids": ctx["rendered_ids"],
    }
    if ctx.get("rank_state_epoch") is not None:
        base["rank_state_epoch"] = ctx["rank_state_epoch"]
    ex1 = wiki.exposed(base)
    assert ex1.get("inserted", 0) >= 1, "python first exposed inserted<1"
    now = datetime.now(timezone.utc).isoformat()
    opened = wiki.opened({**base, "knowledge_ids": [ctx["rendered_ids"][0]], "event_id": "c4-py-opened-1", "occurred_at": now})
    applied = wiki.applied({**base, "knowledge_ids": [ctx["rendered_ids"][0]], "event_id": "c4-py-applied-1", "occurred_at": now})
    replay = wiki.exposed(base)
    assert replay.get("inserted") == 0 and replay.get("duplicate", 0) >= 1, "python exposed replay not idempotent"
    print(json.dumps({
        "operationId": ctx["operation_id"],
        "renderedCount": len(ctx["rendered_ids"]),
        "exposedInserted": ex1.get("inserted"),
        "openedInserted": opened.get("inserted"),
        "appliedInserted": applied.get("inserted"),
        "crossHarnessRecalled": cross_ok,
    }))

try:
    main()
except Exception as exc:
    tok = os.environ.get("GSWIKI_AUTH_TOKEN", "")
    msg = f"{type(exc).__name__}: {exc}"
    if tok:
        msg = msg.replace(tok, "<redacted>")
    sys.stderr.write("C4_PYTHON_FAIL: " + msg[:1500] + "\n")
    sys.exit(1)
"#;

#[test]
fn c4_real_serve_sdk_host_and_mcp_stdio_e2e() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let web_root = repo_root.join("web/dist").canonicalize().expect(
        "web/dist missing: build web assets first (npm run build in web/, or use scripts/ci.sh)",
    );
    let directory = tempfile::tempdir().unwrap();
    let root: &Path = directory.path();

    // Step 1: seed 2 unique-keyword claims + 1 separate dormant tail object before serve starts.
    let (kw1_id, tail_id) = {
        let mut store = Store::open(root).unwrap();
        let kw1 = publish_claim(
            &mut store,
            "QuasarPrefixKvStable keeps prefix cache keys deterministic across restarts.",
        );
        let kw2 = publish_claim(
            &mut store,
            "QuasarTokenBudgetControl bounds rendered memory tokens under a hard budget.",
        );
        let tail = publish_claim(
            &mut store,
            "QuasarDormantTailProbe marks an object dormant only inside global scope.",
        );
        SearchService::new(&mut store).rebuild_index().unwrap();

        for (label, kid) in [("kw1", &kw1), ("kw2", &kw2)] {
            let keyword = if label == "kw1" {
                "QuasarPrefixKvStable"
            } else {
                "QuasarTokenBudgetControl"
            };
            let unscoped = search_hit_ids(&mut store, keyword, false);
            let scoped = search_hit_ids(&mut store, keyword, true);
            assert!(
                unscoped.iter().any(|id| id == kid.as_str()),
                "{label} unscoped search missed"
            );
            assert!(
                scoped.iter().any(|id| id == kid.as_str()),
                "{label} global-scoped search missed"
            );
        }

        let dormant = gswiki_engine::memory::set_recall_dormant(
            &store,
            &tail,
            &MemoryScope::new(MemoryScopeType::Global, "").unwrap(),
            "c4-dormant-tail-seed-1",
            Some("2026-12-24T08:00:00Z"),
            true,
        )
        .unwrap();
        assert_eq!(dormant.recall_status.as_str(), "dormant");
        (kw1, tail)
    };

    // Random free loopback port + real `gswiki serve` subprocess.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let base_url = format!("http://127.0.0.1:{port}");
    let server_log_path = root.join("serve-output.log");
    let stdout_log = fs::File::create(&server_log_path).unwrap();
    let stderr_log = stdout_log.try_clone().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_gswiki"))
        .arg("serve")
        .arg("--root")
        .arg(root)
        .arg("--web")
        .arg(&web_root)
        .arg("--listen")
        .arg(format!("127.0.0.1:{port}"))
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(stderr_log))
        .spawn()
        .unwrap();
    let mut server = ServerGuard { child: Some(child) };

    let ready_deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if http_health_ok(port) {
            break;
        }
        if let Some(status) = server.child.as_mut().unwrap().try_wait().unwrap() {
            let log = fs::read_to_string(&server_log_path).unwrap_or_default();
            panic!(
                "gswiki serve exited early ({status}); log={}",
                &log[log.len().saturating_sub(1500)..]
            );
        }
        assert!(
            Instant::now() < ready_deadline,
            "gswiki serve /api/v1/health not ready within 45s"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // Token only in memory, never printed.
    let token = fs::read_to_string(root.join("owner.token"))
        .unwrap()
        .trim()
        .to_owned();
    assert!(!token.is_empty());

    // Step 2 + Step 4: Node driver runs TS SDK and real host.js active/shadow.
    let fixture = repo_root.join("crates/cli/tests/fixtures/harness_e2e.mjs");
    let node_out = run_with_timeout(
        Command::new("node")
            .arg("--experimental-strip-types")
            .arg("--no-warnings")
            .arg(&fixture)
            .arg(&base_url)
            .arg(root)
            .arg(&repo_root)
            .arg(kw1_id.as_str())
            .arg(tail_id.as_str()),
        Duration::from_secs(120),
        "node harness_e2e.mjs",
        &token,
    );
    assert!(
        node_out.status.success(),
        "node harness_e2e failed (status={}): {}",
        node_out.status,
        redact(&String::from_utf8_lossy(&node_out.stderr), &token)
    );
    let node_stdout = String::from_utf8(node_out.stdout).unwrap();
    let node_json: Value = serde_json::from_str(node_stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "node summary JSON parse failed: {error}; stdout_len={}",
            node_stdout.len()
        )
    });

    // Cross-check host.js hash format (non-content evidence).
    let host = &node_json["host"];
    let active_op_id = host["activeOperationId"].as_str().unwrap().to_owned();
    let active_hash = host["activeContentHash"].as_str().unwrap();
    assert_eq!(active_hash.len(), 64);
    assert!(active_hash.chars().all(|c| c.is_ascii_hexdigit()));
    let ts_op_id = node_json["tsOperationId"].as_str().unwrap().to_owned();
    assert!(node_json["exposedFirstInserted"].as_u64().unwrap() >= 1);
    assert_eq!(node_json["tailIgnoredUnrendered"].as_u64(), Some(1));

    // Step 3: Python SDK (PYTHONPATH=sdk/python, token via env) + cross-harness recall of settled capture.
    let python_out = run_with_timeout(
        Command::new("python3")
            .arg("-c")
            .arg(PYTHON_E2E)
            .env("PYTHONPATH", repo_root.join("sdk/python"))
            .env("GSWIKI_URL", &base_url)
            .env("GSWIKI_AUTH_TOKEN", &token)
            .env(
                "C4_CROSS_KEYWORD",
                node_json["crossKeyword"].as_str().unwrap(),
            )
            .env(
                "C4_CROSS_KID",
                node_json["crossKnowledgeId"].as_str().unwrap(),
            ),
        Duration::from_secs(60),
        "python3 gswiki_msp e2e",
        &token,
    );
    assert!(
        python_out.status.success(),
        "python e2e failed (status={}): {}",
        python_out.status,
        redact(&String::from_utf8_lossy(&python_out.stderr), &token)
    );
    let py_json: Value =
        serde_json::from_str(String::from_utf8(python_out.stdout).unwrap().trim()).unwrap();
    assert_eq!(py_json["crossHarnessRecalled"], json!(true));
    let py_op_id = py_json["operationId"].as_str().unwrap().to_owned();

    // Stop HTTP server before direct SQLite inspection and MCP stdio access.
    server.kill_and_wait();

    // Step 5: direct SQLite verification of exposed events, projection and tail exclusion.
    let active_exposed_total: i64;
    let tail_exposed_count_sum: i64;
    {
        let store = Store::open(root).unwrap();
        active_exposed_total = scalar_i64(
            &store,
            "SELECT COUNT(*) FROM canonical_memory_event_log
             WHERE event_kind='exposed' AND json_extract(payload_json,'$.operation_id')=?1",
            &active_op_id,
        );
        assert!(
            active_exposed_total > 0,
            "host active produced no exposed events in DB"
        );
        assert_eq!(
            active_exposed_total,
            host["activeExposureCount"].as_u64().unwrap() as i64
        );

        let active_manifest_count = scalar_i64(
            &store,
            "SELECT COUNT(*) FROM canonical_memory_render_item WHERE operation_id=?1",
            &active_op_id,
        );
        assert_eq!(
            active_exposed_total, active_manifest_count,
            "host active must expose exactly rendered items"
        );
        assert_eq!(
            exposed_kids_for_op(&store, &active_op_id).len() as i64,
            active_exposed_total
        );

        // Unrendered tail object: never rendered by host active, zero exposed events, exposed_count=0.
        let tail_rendered_in_active = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_memory_render_item WHERE operation_id=?1 AND knowledge_id=?2",
                (active_op_id.as_str(), tail_id.as_str()),
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(tail_rendered_in_active, 0);
        let tail_exposed_events = scalar_i64(
            &store,
            "SELECT COUNT(*) FROM canonical_memory_event_log WHERE event_kind='exposed' AND knowledge_id=?1",
            tail_id.as_str(),
        );
        assert_eq!(
            tail_exposed_events, 0,
            "unrendered tail must not gain exposed events"
        );
        tail_exposed_count_sum = scalar_i64(
            &store,
            "SELECT COALESCE(SUM(exposed_count),0) FROM canonical_memory_access_state WHERE knowledge_id=?1",
            tail_id.as_str(),
        );
        assert_eq!(
            tail_exposed_count_sum, 0,
            "exposed_count must not increase for unrendered tail"
        );

        // Exposed events exist ONLY for ts context op, python context op and host active op.
        // This proves shadow (and cross-harness read-only context calls) wrote zero extra exposures.
        let mut statement = store
            .connection()
            .prepare(
                "SELECT DISTINCT json_extract(payload_json,'$.operation_id')
                 FROM canonical_memory_event_log WHERE event_kind='exposed'",
            )
            .unwrap();
        let exposed_ops: BTreeSet<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|row| row.ok())
            .collect();
        drop(statement);
        let expected_ops: BTreeSet<String> =
            [ts_op_id.clone(), py_op_id.clone(), active_op_id.clone()]
                .into_iter()
                .collect();
        assert_eq!(
            exposed_ops, expected_ops,
            "shadow or extra flows wrote exposed events"
        );
    }

    // Step 6: MCP stdio initialize, tools/list, memory_access and legacy memory_write.
    let ts2 = &node_json["tsSecond"];
    let ts2_op = ts2["operationId"].as_str().unwrap();
    let ts2_decision = ts2["decisionId"].as_str().unwrap();
    let ts2_kid = ts2["firstRenderedId"].as_str().unwrap();

    let mut mcp_child = Command::new(env!("CARGO_BIN_EXE_gswiki"))
        .arg("mcp")
        .arg("--root")
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = mcp_child.stdin.take().unwrap();
        let access_args = json!({
            "action": "exposed",
            "operation_id": ts2_op,
            "decision_id": ts2_decision,
            "rank_state_epoch": ts2["rankStateEpoch"],
            "memory_scope": {"scope_type": "global", "scope_id": ""},
            "knowledge_ids": [ts2_kid],
        });
        let requests = vec![
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_access","arguments":access_args}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_access","arguments":access_args}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"memory_write","arguments":{"content":"QuasarMcpLegacyWrite confirms legacy memory_write immediate promotion over stdio.","type":"knowledge"}}}),
        ];
        for request in requests {
            stdin
                .write_all(serde_json::to_string(&request).unwrap().as_bytes())
                .unwrap();
            stdin.write_all(b"\n").unwrap();
        }
    }
    let mcp_out = wait_child_timeout(
        mcp_child,
        Duration::from_secs(60),
        "gswiki mcp stdio",
        &token,
    );
    assert!(
        mcp_out.status.success(),
        "gswiki mcp exited non-zero ({})",
        mcp_out.status
    );
    let messages: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let by_id = |id: i64| -> &Value {
        messages
            .iter()
            .find(|message| message["id"] == json!(id))
            .unwrap_or_else(|| panic!("missing MCP response id={id}"))
    };

    let tools = by_id(2)["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "memory_access"));

    let tool_text = |resp: &Value| -> String {
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    let mcp3 = by_id(3);
    let mcp3_text = tool_text(mcp3);
    let mcp3_denied = mcp3["result"]["isError"] == json!(true);
    if mcp3_denied {
        // Permission contract: if stdio principal lacked WriteProposal it must fail with EPERM.
        assert!(
            mcp3_text.contains("EPERM"),
            "unexpected MCP memory_access failure: {}",
            &mcp3_text[..mcp3_text.len().min(300)]
        );
        assert_eq!(by_id(4)["result"]["isError"], json!(true));
    } else {
        assert_ne!(
            mcp3["result"]["isError"],
            json!(true),
            "MCP memory_access failed unexpectedly"
        );
        let parsed: Value = serde_json::from_str(&mcp3_text).unwrap();
        assert!(
            parsed["inserted"].as_u64().unwrap_or(0) >= 1,
            "MCP exposed inserted<1"
        );
        let replay: Value = serde_json::from_str(&tool_text(by_id(4))).unwrap();
        assert_eq!(replay["inserted"].as_u64(), Some(0));
        assert!(replay["duplicate"].as_u64().unwrap_or(0) >= 1);
    }

    let mcp5 = by_id(5);
    let mcp5_text = tool_text(mcp5);
    let mcp_write_knowledge_id: Option<String> = if mcp5["result"]["isError"] == json!(true) {
        assert!(
            mcp5_text.contains("EPERM"),
            "unexpected MCP memory_write failure: {}",
            &mcp5_text[..mcp5_text.len().min(300)]
        );
        None
    } else {
        let parsed: Value = serde_json::from_str(&mcp5_text).unwrap();
        assert!(parsed["promoted"].as_u64().unwrap_or(0) >= 1);
        Some(parsed["knowledge_id"].as_str().unwrap().to_owned())
    };

    {
        let store = Store::open(root).unwrap();
        let ts2_exposed = scalar_i64(
            &store,
            "SELECT COUNT(*) FROM canonical_memory_event_log
             WHERE event_kind='exposed' AND json_extract(payload_json,'$.operation_id')=?1",
            ts2_op,
        );
        if mcp3_denied {
            assert_eq!(
                ts2_exposed, 0,
                "denied MCP memory_access must not persist events"
            );
        } else {
            assert_eq!(
                ts2_exposed, 1,
                "allowed MCP exposed + replay must persist exactly 1 event"
            );
        }
        if let Some(kid) = &mcp_write_knowledge_id {
            let heads = scalar_i64(
                &store,
                "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id=?1 AND head_revision IS NOT NULL",
                kid,
            );
            assert_eq!(
                heads, 1,
                "memory_write knowledge must be promoted immediately"
            );
        }
    }

    println!(
        "C4_E2E_EVIDENCE ts_exposed_inserted={} py_exposed_inserted={} host_active_op={} host_active_exposed={} active_sha256={} tail_exposed_count={} cross_promoted_kid={} cross_corroborations={} wrong_scope_code={} mcp_access_mode={} mcp_memory_write_promoted={}",
        node_json["exposedFirstInserted"],
        py_json["exposedInserted"],
        active_op_id,
        active_exposed_total,
        active_hash,
        tail_exposed_count_sum,
        node_json["crossKnowledgeId"],
        node_json["crossCorroborations"],
        node_json["wrongScopeCode"],
        if mcp3_denied { "eperm-denied" } else { "local-owner-allowed-duplicate-verified" },
        mcp_write_knowledge_id.is_some(),
    );
}
