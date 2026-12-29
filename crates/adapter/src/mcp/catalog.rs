//! 工具目录：Core 六动词 + 42 个遗留工具的清单与降级标记。

use super::*;

/// The six verbs a harness has to learn: one path to read, one tree to list, one
/// writable directory to submit, one query for everything else, one bounded slot for
/// long tasks, and one read-only health view. Each verb collapses a family of legacy
/// tools, so the caller does not need the 42-name catalogue to do normal work.
pub(crate) fn core_tools() -> Value {
    json!([
        {
            "name": "read",
            "description": "Read one file. `/k/<id>.md` returns the object as markdown with YAML frontmatter carrying grounding, usability, domains and a guidance line; `/evidence/<id>.md` returns the imported source text; `/proposals/<name>.md` returns a staged submission for review (content plus decision state); `/index|/domains|/relations|/q` return a directory listing.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false
            }
        },
        {
            "name": "list",
            "description": "List a directory. Tree routes: `/index/<kind>/<prefix>/` (objects sharded by id), `/domains/<domain>/<kind>/`, `/relations/<id>/<family>/` (semantic neighbourhood), `/q/<facets>/` (facet filter), and `/proposals` for pending submissions. Path defaults to `/` for the top-level tree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "default": "/"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 100}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "write",
            "description": "Submit markdown under `/proposals/<name>.md`. Only that path is writable: the submission is staged for human review and never applied to Canonical directly. Every other path is refused with EROFS.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["path", "content"],
                "additionalProperties": false
            }
        },
        {
            "name": "search",
            "description": "Search active Canonical head revisions: full candidate artifacts and snapshot-pinned pagination. Use this when the target is a question rather than a known path.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10},
                    "snapshot": {"type": "string"},
                    "cursor": {"type": "string"}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "exec",
            "description": "Run a bounded long task against the local knowledge base. `action=agent` lets the model propose relation, summary or duplicate candidates and writes those proposals into gswiki's own database; `action=eval` runs the retrieval evaluation and returns metrics. The budget arguments cap the run.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["agent", "eval"]},
                    "task": {"type": "string", "enum": ["relations", "summaries", "duplicates"], "default": "relations"},
                    "limit": {"type": "integer", "minimum": 1},
                    "max_calls": {"type": "integer", "minimum": 1},
                    "max_tokens": {"type": "integer", "minimum": 1},
                    "max_seconds": {"type": "integer", "minimum": 1},
                    "split": {"type": "string", "default": "frozen"}
                },
                "required": ["action"],
                "additionalProperties": false
            }
        },
        {
            "name": "state",
            "description": "Read-only health of the knowledge base: `stats` (capture backlog plus reading-projection quality), `capabilities` (transport and tool boundaries), `coverage` (vector and quality coverage), `dimensions` (semantic versus structural relation depth).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["stats", "capabilities", "coverage", "dimensions"],
                        "default": "stats"
                    }
                },
                "additionalProperties": false
            }
        }
    ])
}

/// Core verb that succeeds a legacy tool name.
///
/// This table is the migration contract: every name in `legacy_tools` must have an arm.
/// `None` means the table is stale, and `mark_deprecated` treats that as a bug instead
/// of hiding the gap behind a default.
pub(crate) fn successor(name: &str) -> Option<&'static str> {
    Some(match name {
        "canonical_search" | "canonical_recall" | "hybrid_search" | "knowledge_mine"
        | "skill_search" => "search",
        "document_get"
        | "memory_due"
        | "knowledge_timeline"
        | "knowledge_signal"
        | "memory_retrieve"
        | "search_by_entity"
        | "find_relations"
        | "canonical_get"
        | "skill_get"
        | "skill_for_knowledge"
        | "audit_status"
        | "knowledge_review"
        | "fs_read" => "read",
        "document_list" | "memory_captures" | "skill_in_domain" | "fs_list" => "list",
        "fs_write"
        | "memory_review"
        | "memory_capture"
        | "memory_access"
        | "memory_consolidate"
        | "memory_write"
        | "memory_batch_import"
        | "skill_declare_review"
        | "knowledge_propose"
        | "knowledge_reject" => "write",
        "memory_graph_stats"
        | "memory_adaptive_status"
        | "knowledge_dimensions"
        | "kb_coverage"
        | "skill_report"
        | "quality_report"
        | "organize_diagnostics"
        | "legacy_import_status"
        | "gswiki_capabilities" => "state",
        "kb_refresh" | "knowledge_apply" => "exec",
        _ => return None,
    })
}

/// Prefix every legacy description with its successor. Name, schema and dispatch stay
/// untouched, so a caller on the old surface keeps working for this release.
pub(crate) fn mark_deprecated(tools: Value) -> Value {
    match tools {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|mut tool| {
                    let name = tool
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let Some(successor) = successor(&name) else {
                        panic!("legacy tool {name} has no successor mapping");
                    };
                    let description = tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    tool["description"] =
                        Value::String(format!("[deprecated → {successor}] {description}"));
                    tool
                })
                .collect(),
        ),
        other => other,
    }
}

/// Tools advertised by `tools/list` for one surface.
///
/// `Full` keeps the legacy list so an existing harness needs no edit: the six core
/// tools come first, then the deprecated names with their successor in the
/// description.
/// Names of the MCP tools this build advertises, used by the capability document so
/// the public description cannot drift from the registry.
pub(crate) fn mcp_tool_names() -> Vec<String> {
    let list = tool_list_for(McpSurface::Full);
    // `tool_list_for` returns the array directly; keep the object form working too in
    // case the MCP surface is wrapped by a transport adapter.
    let tools = list
        .as_array()
        .cloned()
        .or_else(|| list.get("tools").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

pub(crate) fn tool_list_for(surface: McpSurface) -> Value {
    match surface {
        McpSurface::Core => core_tools(),
        McpSurface::AgentNative => agent_native_tools(),
        McpSurface::Full => {
            let core = core_tools();
            let legacy = mark_deprecated(legacy_tools());
            let mut tools = core.as_array().cloned().unwrap_or_default();
            if let Some(legacy) = legacy.as_array() {
                tools.extend(legacy.iter().cloned());
            }
            Value::Array(tools)
        }
    }
}

/// Five task-facing verbs for `agent-native`: discovery, freshness check, staged
/// contribution, outcome feedback and provenance. Every description states both
/// when to call and when not to call so a model does not misuse adjacent verbs.
pub(crate) fn agent_native_tools() -> Value {
    json!([
        {
            "name": "recall",
            "description": "When to call: At task start to fetch compact, scope-aware knowledge cards with grounding signals. Returns operation_id and decision_id so you can report opened/applied via feedback(mode=access). When NOT to call: Do not use recall to confirm a known revision is still current; use verify for that.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 8, "default": 3},
                    "max_chars": {"type": "integer", "minimum": 256, "maximum": 6000, "default": 1800},
                    "memory_scope": {
                        "type": "object",
                        "properties": {
                            "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                            "scope_id": {"type": "string"}
                        },
                        "required": ["scope_type", "scope_id"]
                    },
                    "include_evidence": {"type": "boolean", "default": false}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "verify",
            "description": "When to call: Before a high-impact action to check that a knowledge ID or top query match is active and matches an expected revision. When NOT to call: Do not use verify for broad discovery or multi-result search; use recall instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "knowledge_id": {"type": "string", "minLength": 1},
                    "query": {"type": "string", "minLength": 1},
                    "expected_revision": {"type": "string"},
                    "max_chars": {"type": "integer", "minimum": 256, "maximum": 2000, "default": 1200}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "propose",
            "description": "When to call: To submit a new observation, relation, or summary improvement into staged review without publishing it. For external web pages or unverified scraped content set untrusted:true and source_ref; they enter staging only and never become Canonical rules directly. When NOT to call: Do not use propose to publish directly or bypass human review.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": {"type": "string", "enum": ["capture", "relation", "summary"], "default": "capture"},
                    "content": {"type": "string"},
                    "subject": {"type": "string"},
                    "kind": {"type": "string", "enum": ["preference", "decision", "gotcha", "fact", "reference"]},
                    "tags": {"type": "array", "items": {"type": "string"}},
                    "source_ref": {"type": "string"},
                    "untrusted": {"type": "boolean", "default": false},
                    "subject_id": {"type": "string"},
                    "object_id": {"type": "string"},
                    "predicate_id": {"type": "string"},
                    "rationale": {"type": "string"},
                    "evidence_ids": {"type": "array", "items": {"type": "string"}},
                    "confidence": {"type": "number", "minimum": 0, "maximum": 1, "default": 0.7},
                    "knowledge_id": {"type": "string"},
                    "summary": {"type": "string"},
                    "expected_revision": {"type": "string"},
                    "max_chars": {"type": "integer", "minimum": 256, "maximum": 2000, "default": 1200}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "feedback",
            "description": "When to call: After recall/render to report item access outcomes (mode=access with operation_id/decision_id returned by recall; event_id auto-derived idempotently if omitted), a spaced-repetition quality score (mode=review), or scoped recall suppression/recovery (mode=signal with knowledge_id, required memory_scope and verdict: use verdict=unhelpful or wrong when a recalled rule is verified wrong or unhelpful to suppress it in this memory_scope, and verdict=restore to reverse suppression; also use propose to submit a corrected candidate rule). When NOT to call: Do not use feedback to edit Canonical content, post free-form opinions, or ban a rule globally; signal only affects the given memory_scope and is reversible.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": {"type": "string", "enum": ["access", "review", "signal"], "default": "access"},
                    "action": {"type": "string", "enum": ["exposed", "opened", "applied"]},
                    "verdict": {"type": "string", "enum": ["unhelpful", "wrong", "restore"]},
                    "operation_id": {"type": "string"},
                    "decision_id": {"type": "string"},
                    "knowledge_ids": {"type": "array", "items": {"type": "string"}},
                    "memory_scope": {
                        "type": "object",
                        "properties": {
                            "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                            "scope_id": {"type": "string"}
                        },
                        "required": ["scope_type", "scope_id"]
                    },
                    "rank_state_epoch": {"type": "integer", "minimum": 0},
                    "event_id": {"type": "string"},
                    "occurred_at": {"type": "string"},
                    "knowledge_id": {"type": "string"},
                    "quality": {"type": "integer", "minimum": 0, "maximum": 5},
                    "max_chars": {"type": "integer", "minimum": 256, "maximum": 2000, "default": 1200}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "trace",
            "description": "When to call: When you need provenance, revision history, linked evidence, or recent workshop proposals for one knowledge ID. When NOT to call: Do not use trace for general text search or broad discovery.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "knowledge_id": {"type": "string", "minLength": 1},
                    "max_chars": {"type": "integer", "minimum": 256, "maximum": 4000, "default": 1800}
                },
                "required": ["knowledge_id"],
                "additionalProperties": false
            }
        }
    ])
}

pub(crate) fn legacy_tools() -> Value {
    json!([
        {
            "name": "canonical_search",
            "description": "Search active Canonical head revisions with full candidate artifacts and snapshot-pinned pagination.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10},
                    "snapshot": {"type": "string"},
                    "cursor": {"type": "string"},
                    "memory_scope": {
                        "type": "object",
                        "properties": {
                            "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                            "scope_id": {"type": "string"}
                        }
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "memory_access",
            "description": "Record render feedback for a prior render operation: `action` is `exposed`, `opened` or `applied`; `operation_id` is the render operation id; `decision_id` is the non-empty decision id from recall/render; `knowledge_ids` is a non-empty array of target knowledge ids. `opened` and `applied` also require non-empty `event_id` and `occurred_at` (enforced by the engine). `rank_state_epoch`, when provided, must be a non-negative integer. Requires write-proposal permission; returns inserted/duplicate/ignored_unrendered counts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["exposed", "opened", "applied"]},
                    "operation_id": {"type": "string", "minLength": 1},
                    "decision_id": {"type": "string", "minLength": 1},
                    "rank_state_epoch": {"type": "integer", "minimum": 0},
                    "memory_scope": {
                        "type": "object",
                        "properties": {
                            "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                            "scope_id": {"type": "string"}
                        },
                        "required": ["scope_type", "scope_id"]
                    },
                    "knowledge_ids": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                    "event_id": {"type": "string"},
                    "occurred_at": {"type": "string"}
                },
                "required": ["action", "operation_id", "decision_id", "knowledge_ids"],
                "additionalProperties": false
            }
        },
        {
            "name": "canonical_recall",
            "description": "Recall a budgeted, deterministic context bundle: search slice + due memory reviews + optional diagnostics, rendered as Markdown for a Harness prompt. Extractive, never model-synthesized.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10},
                    "memory_limit": {"type": "integer", "minimum": 0, "maximum": 50, "default": 5},
                    "include_diagnostics": {"type": "boolean", "default": false},
                    "max_context_chars": {"type": "integer", "minimum": 500, "maximum": 20000, "default": 6000}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "document_list",
            "description": "List or search the derived reading projection. Returns document titles, summaries, section counts and structure quality, ordered by title.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "default": 60}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "document_get",
            "description": "Read one document with its ordered sections. This is the reading entry point: sections preserve headings, code blocks and tables from the original file.",
            "inputSchema": {
                "type": "object",
                "properties": {"document_id": {"type": "string"}},
                "required": ["document_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "memory_due",
            "description": "List knowledge objects due for spaced-repetition review, ordered by urgency and importance.",
            "inputSchema": {
                "type": "object",
                "properties": {"limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10}},
                "additionalProperties": false
            }
        },
        {
            "name": "memory_review",
            "description": "Record a recall-quality review (0-5) for one knowledge object and reschedule it with SM2. This is the feedback signal the review loop needs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "knowledge_id": {"type": "string"},
                    "id": {"type": "string", "description": "palace-compatible alias for knowledge_id"},
                    "quality": {"type": "integer", "minimum": 0, "maximum": 5},
                    "harness_id": {"type": "string"},
                    "importance": {"type": "number", "minimum": 0, "maximum": 1},
                    "event_id": {"type": "string"},
                    "occurred_at": {"type": "string", "description": "RFC 3339 timestamp; when event_id is provided on retry, automatically aligns with the already persisted event's occurred_at"},
                    "memory_scope": {"type": "object"}
                },
                "required": ["knowledge_id", "quality"],
                "additionalProperties": false
            }
        },
        {
            "name": "knowledge_timeline",
            "description": "Point-in-time view of the graph: what knowledge was recorded at or before the given instant. Answers 'what did we know then' rather than 'what do we know now'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "at": {"type": "string", "description": "RFC 3339 instant; defaults to now"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "default": 100}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "knowledge_signal",
            "description": "Read trust and time dimensions for one object: authority tier, confidence, relation class, and recording window. Also resolves merged identifiers to their survivor.",
            "inputSchema": {
                "type": "object",
                "properties": {"knowledge_id": {"type": "string"}},
                "required": ["knowledge_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "knowledge_dimensions",
            "description": "Report coverage of every graph dimension: semantic versus structural relations, verified objects, and time-anchored records. Use this to judge whether the graph is knowledge or just adjacency.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "memory_capture",
            "description": "Record a durable observation immediately. Cheap and idempotent: repeating an equivalent observation increments corroboration instead of creating a duplicate. Captures are staged and promoted into Canonical by memory_consolidate once corroborated.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": {"type": "string", "minLength": 8, "maxLength": 4000},
                    "kind": {
                        "type": "string",
                        "enum": ["preference", "decision", "gotcha", "fact", "reference"],
                        "default": "fact"
                    },
                    "subject": {"type": "string", "description": "Short name the promoted object will carry; optional — derived from the content first line when omitted"},
                    "session_id": {"type": "string"},
                    "harness_id": {"type": "string"},
                    "tags": {"type": "array", "items": {"type": "string"}},
                    "source_ref": {"type": "string", "description": "File path, URL, or commit this came from"},
                    "confidence": {"type": "number", "minimum": 0, "maximum": 1}
                },
                "required": ["content"],
                "additionalProperties": false
            }
        },
        {
            "name": "memory_captures",
            "description": "List staged captures, optionally filtered by harness or status, newest first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "harness_id": {"type": "string"},
                    "status": {
                        "type": "string",
                        "enum": ["pending", "promoted", "merged", "rejected", "expired"]
                    },
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "default": 50}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "memory_consolidate",
            "description": "Promote corroborated captures into Canonical, expire stale ones, and report what changed. Set dry_run to preview without writing.",
            "inputSchema": {
                "type": "object",
                "properties": {"dry_run": {"type": "boolean", "default": false}},
                "additionalProperties": false
            }
        },
        {
            "name": "memory_retrieve",
            "description": "Retrieve memories by query (palace-compatible). Runs retrieval over the Canonical graph and returns content, type, grounding and domains.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10},
                    "type": {"type": "string", "enum": ["concept", "topic", "assertion"]},
                    "memory_scope": {
                        "type": "object",
                        "properties": {
                            "scope_type": {"type": "string", "enum": ["global", "harness", "agent", "session", "project"]},
                            "scope_id": {"type": "string"}
                        }
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "search_by_entity",
            "description": "Search memories attached to a named entity (palace-compatible).",
            "inputSchema": {
                "type": "object",
                "properties": {"entity": {"type": "string", "minLength": 1}},
                "required": ["entity"],
                "additionalProperties": false
            }
        },
        {
            "name": "find_relations",
            "description": "List typed relations from an entity, optionally only those pointing at a second entity (palace-compatible).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "entity1": {"type": "string", "minLength": 1},
                    "entity2": {"type": "string"}
                },
                "required": ["entity1"],
                "additionalProperties": false
            }
        },
        {
            "name": "memory_write",
            "description": "Write one memory. Behaviour is captured then promoted immediately, preserving provenance and the quality gate (palace-compatible).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": {"type": "string", "minLength": 8},
                    "type": {"type": "string", "enum": ["behavior", "knowledge"]},
                    "entities": {"type": "array", "items": {"type": "string"}},
                    "tags": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["content", "type"],
                "additionalProperties": false
            }
        },
        {
            "name": "memory_batch_import",
            "description": "Import many memories in one call (palace-compatible). Returns per-item failures instead of aborting the batch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string"},
                                "type": {"type": "string"},
                                "entities": {"type": "array", "items": {"type": "string"}},
                                "tags": {"type": "array", "items": {"type": "string"}}
                            },
                            "required": ["content", "type"]
                        }
                    }
                },
                "required": ["items"],
                "additionalProperties": false
            }
        },
        {
            "name": "memory_graph_stats",
            "description": "Graph and memory counts (palace-compatible).",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "memory_adaptive_status",
            "description": "Adaptive-index status: vector coverage, domains and claim integrity (palace-compatible name, GS Wiki semantics).",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "hybrid_search",
            "description": "Hybrid lexical+semantic search (kb-hybrid compatible).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "kb_coverage",
            "description": "Vector and quality coverage of the knowledge base (kb-hybrid compatible).",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "kb_refresh",
            "description": "Rebuild embedding units (kb-hybrid compatible). Embedding itself is a separate bounded job.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "fs_read",
            "description": "Read one knowledge object as a markdown file with YAML frontmatter carrying grounding, usability, domains and a guidance line. Path: /k/<id>.md",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false
            }
        },
        {
            "name": "fs_write",
            "description": "Submit content under /proposals/<name>.md. Nothing is applied: the submission is staged for human review. Writes elsewhere are refused with EROFS.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["path", "content"],
                "additionalProperties": false
            }
        },
        {
            "name": "fs_list",
            "description": "List a directory. Path: /index/<kind>/<id-prefix>/ or /domains/<domain>/<kind>/. Returns at most 200 entries.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false
            }
        },
        {
            "name": "skill_search",
            "description": "Search the skill catalogue by name, trigger word or description. Returns metadata and a path; never the skill body.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10},
                    "harness": {"type": "string", "description": "restrict to one harness domain"},
                    "domain": {"type": "string", "description": "restrict to one business domain"}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "skill_in_domain",
            "description": "Skills in a domain. Harness ids (dsh, claude) answer what a harness provides; business domains (risk-control, trading) answer what procedures cover an area.",
            "inputSchema": {
                "type": "object",
                "properties": {"domain": {"type": "string"}},
                "required": ["domain"],
                "additionalProperties": false
            }
        },
        {
            "name": "skill_get",
            "description": "Read one skill's metadata. Set include_body=true to load the instructions; they are never attached to a search result.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "skill_id": {"type": "string"},
                    "include_body": {"type": "boolean", "default": false}
                },
                "required": ["skill_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "skill_declare_review",
            "description": "Record that a person reviewed a skill. The catalogue never invents a review date; this is the only way one becomes declared.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "skill_id": {"type": "string"},
                    "reviewed_at": {"type": "string", "description": "ISO date; defaults to now"}
                },
                "required": ["skill_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "skill_report",
            "description": "Skill governance for the calling harness: states, trigger conflicts, reference resolution. Pass harness to inspect another catalogue.",
            "inputSchema": {
                "type": "object",
                "properties": {"harness": {"type": "string"}},
                "additionalProperties": false
            }
        },
        {
            "name": "skill_for_knowledge",
            "description": "Skills whose references resolve to this knowledge object — the bridge between what something is and how to operate it.",
            "inputSchema": {
                "type": "object",
                "properties": {"knowledge_id": {"type": "string"}},
                "required": ["knowledge_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "quality_report",
            "description": "Self-management view of the reading projection: document count and per-quality breakdown.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "organize_diagnostics",
            "description": "Detect knowledge-base degradation: duplicate titles, revisions lacking evidence, and orphan objects.",
            "inputSchema": {
                "type": "object",
                "properties": {"limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 20}},
                "additionalProperties": false
            }
        },
        {
            "name": "audit_status",
            "description": "Read an immutable audit manifest by operation ID.",
            "inputSchema": {
                "type": "object",
                "properties": {"operation_id": {"type": "string"}},
                "required": ["operation_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "canonical_get",
            "description": "Read a Canonical object at its current head revision.",
            "inputSchema": {
                "type": "object",
                "properties": {"knowledge_id": {"type": "string"}},
                "required": ["knowledge_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "legacy_import_status",
            "description": "Read raw legacy import counts without mutating the source.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "knowledge_mine",
            "description": "Build an evidence packet, active-learning pair hints, cleaning diagnostics and quality metrics for autonomous LLM relation mining. Read-only; test split is hidden unless evaluation_mode=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 24, "default": 12},
                    "evaluation_mode": {"type": "boolean", "default": false}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "knowledge_propose",
            "description": "Submit model-generated relation, cleaning and summary candidates. Every candidate is deduplicated, quality-gated and assigned a deterministic train/validation/test split. This does not write Canonical knowledge.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "model": {"type": "string", "minLength": 1},
                    "actor": {"type": "string", "minLength": 1},
                    "relations": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "subject_id": {"type": "string"},
                                "object_id": {"type": "string"},
                                "predicate_id": {"type": "string"},
                                "rationale": {"type": "string"},
                                "confidence": {"type": "number", "minimum": 0, "maximum": 1},
                                "evidence_ids": {"type": "array", "items": {"type": "string"}}
                            },
                            "required": ["subject_id", "object_id", "predicate_id", "rationale", "confidence", "evidence_ids"],
                            "additionalProperties": false
                        }
                    },
                    "cleaning": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "action": {"type": "string", "enum": ["merge", "prune"]},
                                "survivor": {"type": "string"},
                                "merged": {"type": "string"},
                                "knowledge_id": {"type": "string"},
                                "expected_revision": {"type": "string"},
                                "mode": {"type": "string", "enum": ["retracted", "deprecated", "navigation_hidden"]},
                                "rationale": {"type": "string"},
                                "confidence": {"type": "number", "minimum": 0, "maximum": 1},
                                "evidence_ids": {"type": "array", "items": {"type": "string"}}
                            },
                            "required": ["action", "rationale", "confidence", "evidence_ids"],
                            "additionalProperties": false
                        }
                    },
                    "summaries": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "knowledge_id": {"type": "string"},
                                "expected_revision": {"type": "string"},
                                "summary": {"type": "string", "minLength": 8, "maxLength": 500},
                                "rationale": {"type": "string"},
                                "confidence": {"type": "number", "minimum": 0, "maximum": 1},
                                "evidence_ids": {"type": "array", "items": {"type": "string"}}
                            },
                            "required": ["knowledge_id", "expected_revision", "summary", "rationale", "confidence", "evidence_ids"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["model", "actor", "relations", "cleaning"],
                "additionalProperties": false
            }
        },
        {
            "name": "knowledge_review",
            "description": "Review proposal quality gates, validation errors, dataset splits, model evaluation metrics and organizer diagnostics.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {"type": "string", "enum": ["proposed", "needs_evidence", "rejected", "applied"]},
                    "kind": {"type": "string", "enum": ["relation", "merge", "prune", "summary"]},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 50},
                    "include_test": {"type": "boolean", "default": false}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "knowledge_apply",
            "description": "Idempotently publish an evidence-backed relation or summary revision, or apply a cleaning proposal. Requires confirmed=true and a current proposed status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "proposal_id": {"type": "string"},
                    "confirmed": {"type": "boolean"}
                },
                "required": ["proposal_id", "confirmed"],
                "additionalProperties": false
            }
        },
        {
            "name": "knowledge_reject",
            "description": "Reject a non-applied proposal with an explicit reason; Canonical knowledge is not changed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "proposal_id": {"type": "string"},
                    "reason": {"type": "string", "minLength": 1}
                },
                "required": ["proposal_id", "reason"],
                "additionalProperties": false
            }
        },
        {
            "name": "gswiki_capabilities",
            "description": "Return transport, tool and implementation boundaries.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }
    ])
}
