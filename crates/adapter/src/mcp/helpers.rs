//! MCP 共享辅助：响应封装、参数解析、资源/提示清单与统计。

use super::*;

/// Seed the review queue from a recall the Harness actually received.
/// Access never advances the SM2 interval; it only makes the object reviewable.
pub(crate) fn record_recall_access(
    store: &mut Store,
    outcome: &gswiki_engine::SearchOutcome,
    harness_id: &str,
) {
    let ids: Vec<KnowledgeId> = outcome
        .slice
        .items
        .iter()
        .filter_map(|item| KnowledgeId::from_value(item.knowledge_id.as_str()).ok())
        .collect();
    if ids.is_empty() {
        return;
    }
    // Feedback must never fail the read that produced it.
    let _ = gswiki_engine::record_access(store, &ids, harness_id);
}

/// Coverage of every graph dimension.
///
/// A graph with 122k nodes but 40 semantic relations is adjacency, not knowledge.
/// This report makes that visible instead of letting node counts imply depth.
pub(crate) fn dimension_report(store: &Store) -> std::result::Result<Value, String> {
    let count = |sql: &str| -> std::result::Result<i64, String> {
        store
            .connection()
            .query_row(sql, [], |row| row.get(0))
            .map_err(|error| error.to_string())
    };
    let semantic = count("SELECT COUNT(*) FROM canonical_signal WHERE relation_class='semantic'")?;
    let verdict = if semantic < 100 {
        "relations are almost entirely structural; semantic depth requires mining"
    } else {
        "graph carries semantic relations"
    };
    Ok(json!({
        "nodes": count("SELECT COUNT(*) FROM knowledge_object WHERE state='active' AND kind IN ('concept','topic')")?,
        "assertions": count("SELECT COUNT(*) FROM knowledge_object WHERE state='active' AND kind='assertion'")?,
        "semantic_relations": semantic,
        "structural_relations": count("SELECT COUNT(*) FROM canonical_signal WHERE relation_class='structural'")?,
        "verified_objects": count("SELECT COUNT(*) FROM canonical_signal WHERE authority IN ('verified','confirmed')")?,
        "stated_objects": count("SELECT COUNT(*) FROM canonical_signal WHERE authority='stated'")?,
        "time_anchored": count("SELECT COUNT(*) FROM canonical_signal WHERE recorded_from IS NOT NULL")?,
        "captures_pending": count("SELECT COUNT(*) FROM canonical_capture WHERE status='pending'")?,
        "captures_promoted": count("SELECT COUNT(*) FROM canonical_capture WHERE status='promoted'")?,
        "with_evidence": count("SELECT COUNT(DISTINCT subject_id) FROM canonical_evidence_link")?,
        "verdict": verdict
    }))
}

/// Working memory: recent captures plus knowledge due for review.
///
/// This is the "what am I in the middle of" view a Harness needs at session
/// start — distinct from search, which answers a specific question.
pub(crate) fn render_working_context(
    captures: &[gswiki_engine::Capture],
    due: &[gswiki_engine::DueMemory],
) -> String {
    let mut out = String::from("# 工作记忆\n\n");
    if captures.is_empty() {
        out.push_str("_尚无捕获记录。_\n\n");
    } else {
        out.push_str("## 近期记录\n\n");
        for capture in captures.iter().take(12) {
            out.push_str(&format!(
                "- [{}] {}（{} 次佐证）\n",
                capture.kind, capture.content, capture.corroborations
            ));
        }
        out.push('\n');
    }
    if !due.is_empty() {
        out.push_str("## 到期复习\n\n");
        for memory in due.iter().take(5) {
            out.push_str(&format!(
                "- {} (`{}`) · 到期 {}\n",
                memory.title, memory.knowledge_id, memory.state.due_at
            ));
        }
    }
    out
}

pub(crate) fn resource_list() -> Value {
    json!([
        {
            "uri": "gswiki://memory/working",
            "name": "Workings memory",
            "description": "Recent captures plus knowledge due for review. Read this at session start to recover in-flight context.",
            "mimeType": "text/markdown"
        },
        {
            "uri": "gswiki://documents",
            "name": "Knowledge documents",
            "description": "Index of every document in the reading projection with its section count and summary.",
            "mimeType": "text/markdown"
        },
        {
            "uri": "gswiki://stats",
            "name": "Knowledge base health",
            "description": "Capture backlog and reading-projection quality, for self-management dashboards.",
            "mimeType": "text/markdown"
        }
    ])
}

pub(crate) fn resource_templates() -> Value {
    json!([])
}

pub(crate) fn prompt_list() -> Value {
    json!([
        {
            "name": "recall_for_task",
            "description": "Return a ready-to-use prompt block with local knowledge recalled for the given task. Read-only and extractive.",
            "arguments": [
                {"name": "query", "description": "What the task is about", "required": true}
            ]
        },
        {
            "name": "capture_session",
            "description": "Ask the model to record durable observations from a session digest via memory_capture.",
            "arguments": [
                {"name": "digest", "description": "Summary of the session to extract memory from", "required": true}
            ]
        }
    ])
}

pub(crate) fn required_string(arguments: &Value, key: &str) -> std::result::Result<String, String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{key} is required"))
}

pub(crate) fn optional_u32(
    arguments: &Value,
    key: &str,
) -> std::result::Result<Option<u32>, String> {
    arguments
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| u32::try_from(value).map_err(|_| format!("{key} exceeds u32")))
        .transpose()
}

pub(crate) fn tool_success<T: Serialize>(value: &T) -> std::result::Result<Value, String> {
    Ok(json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(value).map_err(|error| error.to_string())?
        }]
    }))
}

pub(crate) fn tool_error(message: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": message}],
        "isError": true
    })
}

pub(crate) fn write_response(output: &mut impl Write, response: &Value) -> Result<()> {
    output.write_all(serde_json::to_string(response)?.as_bytes())?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

pub(crate) fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub(crate) fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message}
    })
}

pub(crate) fn capabilities() -> Value {
    json!({
        "schema": "gswiki.v1",
        "tools": [
            "canonical_search",
            "canonical_recall",
            "audit_status",
            "canonical_get",
            "document_list",
            "document_get",
            "memory_due",
            "memory_review",
            "memory_capture",
            "memory_captures",
            "memory_consolidate",
            "knowledge_timeline",
            "knowledge_signal",
            "knowledge_dimensions",
            "quality_report",
            "organize_diagnostics",
            "legacy_import_status",
            "knowledge_mine",
            "knowledge_propose",
            "knowledge_review",
            "knowledge_apply",
            "knowledge_reject",
            "gswiki_capabilities"
        ],
        "transports": ["mcp_stdio", "cli", "http"],
        "full_audit": "candidate and observable execution for lexical search; model proposals retain evidence and quality metadata",
        "knowledge_governance": ["candidate_only_llm_writes", "evidence_quality_gate", "deterministic_dataset_splits", "confirmed_canonical_apply"],
        "not_implemented": ["cloud_oauth_connectors", "cross_vendor_gpu_pixel_matrix"]
    })
}

// ---------------------------------------------------------------------------
// Palace-compatible tool helpers
// ---------------------------------------------------------------------------

/// Object and relation counts for the graph stats tool.
pub(crate) fn store_counts(store: &gswiki_engine::Store) -> gswiki_engine::Result<Value> {
    let count = |sql: &str| -> gswiki_engine::Result<i64> {
        Ok(store.connection().query_row(sql, [], |row| row.get(0))?)
    };
    Ok(json!({
        "objects": count("SELECT COUNT(*) FROM knowledge_object WHERE state='active'")?,
        "revisions": count("SELECT COUNT(*) FROM knowledge_revision")?,
        "evidence": count("SELECT COUNT(*) FROM canonical_evidence")?,
        "relations": count("SELECT COUNT(*) FROM canonical_relation_dim")?,
        "captures": count("SELECT COUNT(*) FROM canonical_capture")?,
        "memory_state": count("SELECT COUNT(*) FROM canonical_memory_state")?,
    }))
}
