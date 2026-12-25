//! 工具分发：按名称路由到各工具实现，含主体权限检查。

use super::*;

impl<'a> McpService<'a> {
    pub(super) fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> std::result::Result<Value, String> {
        // The advertised list is filtered by principal, but the check has to happen at
        // dispatch too: a caller can name a tool it was never shown.
        let required = crate::security::tool_capability(name);
        if !self.principal.allows(required) {
            return Err(format!(
                "EPERM: this principal lacks the '{}' capability required by {name}",
                required.as_str()
            ));
        }
        match name {
            "recall" => self.agent_recall(arguments),
            "verify" => self.agent_verify(arguments),
            "propose" => self.agent_propose(arguments),
            "feedback" => self.agent_feedback(arguments),
            "trace" => self.agent_trace(arguments),
            // -----------------------------------------------------------------
            // Core surface: six verbs. Every legacy name below stays dispatchable,
            // so narrowing the advertised list is a discovery change, not an API
            // break. `tool_list_for` decides which names get advertised.
            // -----------------------------------------------------------------
            "read" => {
                let path = required_string(&arguments, "path")?;
                let parsed =
                    gswiki_engine::fs::parse(&path).map_err(|error| error.code().to_owned())?;
                match parsed {
                    gswiki_engine::fs::FsPath::Object(id) => {
                        match gswiki_engine::fs::read(self.store, &id) {
                            Ok(Ok(content)) => {
                                tool_success(&json!({"path": path, "content": content}))
                            }
                            Ok(Err(error)) => Err(error.code().to_owned()),
                            Err(error) => Err(error.to_string()),
                        }
                    }
                    gswiki_engine::fs::FsPath::Evidence(id) => {
                        match gswiki_engine::fs::read_evidence(self.store, &id) {
                            Ok(Ok(content)) => {
                                tool_success(&json!({"path": path, "content": content}))
                            }
                            Ok(Err(error)) => Err(error.code().to_owned()),
                            Err(error) => Err(error.to_string()),
                        }
                    }
                    gswiki_engine::fs::FsPath::Proposal(name) => {
                        match gswiki_engine::fs::read_proposal(self.store, &name) {
                            Ok(Some(view)) => tool_success(&json!({
                                "path": path,
                                "proposal_id": view.proposal_id,
                                "status": view.status,
                                "content": view.content,
                                "result": view.result
                            })),
                            Ok(None) => Err("ENOENT".to_owned()),
                            Err(error) => Err(error.to_string()),
                        }
                    }
                    directory => match gswiki_engine::fs::list(self.store, &directory) {
                        Ok(Ok(listing)) => tool_success(&json!({
                            "path": path,
                            "entries": listing.entries,
                            "truncated": listing.truncated
                        })),
                        Ok(Err(error)) => Err(error.code().to_owned()),
                        Err(error) => Err(error.to_string()),
                    },
                }
            }
            "list" => {
                let raw = arguments
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .trim()
                    .to_owned();
                let path = if raw.is_empty() { "/".to_owned() } else { raw };
                let limit = arguments
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100);
                let limit = u32::try_from(limit)
                    .map_err(|_| "limit exceeds u32".to_owned())?
                    .clamp(1, 200);
                if path == "/" {
                    return tool_success(&json!({
                        "path": "/",
                        "entries": [
                            {"name": "index", "kind": "dir"},
                            {"name": "domains", "kind": "dir"},
                            {"name": "relations", "kind": "dir"},
                            {"name": "evidence", "kind": "dir"},
                            {"name": "q", "kind": "dir"},
                            {"name": "proposals", "kind": "dir"}
                        ]
                    }));
                }
                if path.trim_start_matches('/').trim_end_matches('/') == "proposals" {
                    let submissions = gswiki_engine::fs::submissions(self.store, limit)
                        .map_err(|error| error.to_string())?;
                    let entries: Vec<Value> = submissions
                        .into_iter()
                        .map(|(proposal_id, path, status)| {
                            json!({"proposal_id": proposal_id, "path": path, "status": status})
                        })
                        .collect();
                    return tool_success(&json!({"path": "/proposals", "entries": entries}));
                }
                let parsed =
                    gswiki_engine::fs::parse(&path).map_err(|error| error.code().to_owned())?;
                if matches!(
                    parsed,
                    gswiki_engine::fs::FsPath::Object(_)
                        | gswiki_engine::fs::FsPath::Evidence(_)
                        | gswiki_engine::fs::FsPath::Proposal(_)
                ) {
                    return Err(format!("EISDIR: {path} is a file; use read"));
                }
                match gswiki_engine::fs::list(self.store, &parsed) {
                    Ok(Ok(listing)) => tool_success(&listing),
                    Ok(Err(error)) => Err(error.code().to_owned()),
                    Err(error) => Err(error.to_string()),
                }
            }
            "write" => {
                let path = required_string(&arguments, "path")?;
                let content = required_string(&arguments, "content")?;
                let parsed =
                    gswiki_engine::fs::parse(&path).map_err(|error| error.code().to_owned())?;
                match gswiki_engine::fs::write(self.store, &parsed, &content) {
                    Ok(Ok(submitted)) => tool_success(&submitted),
                    Ok(Err(error)) => Err(error.code().to_owned()),
                    Err(error) => Err(error.to_string()),
                }
            }
            "search" => self.call_tool("canonical_search", arguments),
            "exec" => {
                let action = required_string(&arguments, "action")?;
                match action.as_str() {
                    "eval" => {
                        let split = arguments
                            .get("split")
                            .and_then(Value::as_str)
                            .unwrap_or("frozen");
                        let limit = optional_u32(&arguments, "limit")?.unwrap_or(50);
                        // The ranker is process configuration, so it belongs in the
                        // variant name: two runs are only comparable when both match.
                        let ranker = gswiki_engine::Ranker::from_env();
                        let variant = format!("mcp-eval-{}-{}", self.channel(), ranker.as_str());
                        let metrics = gswiki_engine::eval::run_evaluation(
                            self.store,
                            self.embedder.as_ref().map(|value| value.as_ref()),
                            &variant,
                            split,
                            limit,
                        )
                        .map_err(|error| error.to_string())?;
                        tool_success(&metrics)
                    }
                    "agent" => {
                        let Some(chat) = self.chat.clone() else {
                            return Err("exec agent requires a chat provider; this transport did not attach one".to_owned());
                        };
                        let task = gswiki_engine::AgentTask::parse(
                            arguments
                                .get("task")
                                .and_then(Value::as_str)
                                .unwrap_or("relations"),
                        )
                        .map_err(|error| error.to_string())?;
                        let budget = gswiki_engine::TaskBudget {
                            max_calls: optional_u32(&arguments, "max_calls")?.unwrap_or(40),
                            max_tokens: arguments
                                .get("max_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(400_000),
                            max_seconds: arguments
                                .get("max_seconds")
                                .and_then(Value::as_u64)
                                .unwrap_or(1_800),
                        };
                        let limit = optional_u32(&arguments, "limit")?.unwrap_or(8);
                        let summary = gswiki_engine::agent::run(
                            self.store,
                            chat.as_ref(),
                            task,
                            budget,
                            limit,
                        )
                        .map_err(|error| error.to_string())?;
                        tool_success(&summary)
                    }
                    other => Err(format!("unknown exec action {other}; use agent or eval")),
                }
            }
            "state" => {
                let kind = arguments
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("stats");
                match kind {
                    "stats" => {
                        let captures = gswiki_engine::capture_report(self.store)
                            .map_err(|error| error.to_string())?;
                        let quality = gswiki_engine::quality_report(self.store)
                            .map_err(|error| error.to_string())?;
                        tool_success(&json!({"captures": captures, "quality": quality}))
                    }
                    "capabilities" => tool_success(&capabilities()),
                    "coverage" => self.call_tool("kb_coverage", json!({})),
                    "dimensions" => tool_success(&dimension_report(self.store)?),
                    other => Err(format!(
                        "unknown state kind {other}; use stats, capabilities, coverage or dimensions"
                    )),
                }
            }
            "canonical_search" => {
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "query is required".to_owned())?;
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(10);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let mut spec = QuerySpec::for_text(query, limit);
                if let Some(snapshot) = arguments.get("snapshot").and_then(Value::as_str) {
                    spec.snapshot = SnapshotSelector::At(
                        SnapshotId::from_value(snapshot).map_err(|error| error.to_string())?,
                    );
                }
                spec.cursor = arguments
                    .get("cursor")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mut service = SearchService::new(self.store);
                if let Some(embedder) = self.embedder.as_ref() {
                    service = service.with_embedder(embedder.as_ref());
                }
                if let Some(raw_scope) = arguments
                    .get("memory_scope")
                    .filter(|value| !value.is_null())
                {
                    let scope: gswiki_engine::MemoryScope =
                        serde_json::from_value(raw_scope.clone())
                            .map_err(|error| format!("invalid memory_scope: {error}"))?;
                    service = service
                        .with_memory_scope(scope)
                        .map_err(|error| error.to_string())?;
                }
                let outcome = service.search(spec).map_err(|error| error.to_string())?;
                record_recall_access(self.store, &outcome, "mcp:canonical_search");
                tool_success(&outcome)
            }
            "memory_access" => {
                use gswiki_engine::render_feedback::{
                    record_render_feedback, RenderFeedbackAction, RenderFeedbackRequest,
                };
                let action = match required_string(&arguments, "action")?.as_str() {
                    "exposed" => RenderFeedbackAction::Exposed,
                    "opened" => RenderFeedbackAction::Opened,
                    "applied" => RenderFeedbackAction::Applied,
                    other => {
                        return Err(format!(
                            "unknown memory_access action {other}; use exposed, opened or applied"
                        ));
                    }
                };
                let operation_id = required_string(&arguments, "operation_id")?;
                let decision_id = arguments
                    .get("decision_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "decision_id is required and must be non-empty".to_owned())?
                    .to_owned();
                let memory_scope = match arguments
                    .get("memory_scope")
                    .filter(|value| !value.is_null())
                {
                    Some(raw) => {
                        let scope: gswiki_engine::MemoryScope = serde_json::from_value(raw.clone())
                            .map_err(|error| format!("invalid memory_scope: {error}"))?;
                        Some(
                            gswiki_engine::MemoryScope::new(scope.scope_type, &scope.scope_id)
                                .map_err(|error| error.to_string())?,
                        )
                    }
                    None => None,
                };
                let knowledge_ids = match arguments
                    .get("knowledge_ids")
                    .filter(|value| !value.is_null())
                {
                    Some(value) => value
                        .as_array()
                        .ok_or_else(|| "knowledge_ids must be an array of strings".to_owned())?
                        .iter()
                        .map(|item| {
                            item.as_str()
                                .map(str::to_owned)
                                .ok_or_else(|| "knowledge_ids must contain only strings".to_owned())
                        })
                        .collect::<std::result::Result<Vec<_>, _>>()?,
                    None => Vec::new(),
                };
                if knowledge_ids.is_empty() {
                    return Err("knowledge_ids must be a non-empty array".to_owned());
                }
                let request = RenderFeedbackRequest {
                    action,
                    operation_id,
                    decision_id: Some(decision_id),
                    rank_state_epoch: match arguments
                        .get("rank_state_epoch")
                        .filter(|value| !value.is_null())
                    {
                        Some(value) => Some(value.as_u64().ok_or_else(|| {
                            "rank_state_epoch must be a non-negative integer".to_owned()
                        })?),
                        None => None,
                    },
                    memory_scope,
                    knowledge_ids,
                    event_id: arguments
                        .get("event_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    occurred_at: arguments
                        .get("occurred_at")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                };
                let outcome = record_render_feedback(self.store, &request)
                    .map_err(|error| error.to_string())?;
                tool_success(&outcome)
            }
            "audit_status" => {
                let operation = required_string(&arguments, "operation_id")?;
                let operation = OperationId::from_value(operation)?;
                let manifest = self
                    .store
                    .load_manifest(&operation)
                    .map_err(|error| error.to_string())?;
                tool_success(&manifest)
            }
            "canonical_get" => {
                let knowledge = required_string(&arguments, "knowledge_id")?;
                let knowledge = KnowledgeId::from_value(knowledge)?;
                let object = CanonicalEngine::new(self.store)
                    .load(&knowledge)
                    .map_err(|error| error.to_string())?;
                let _ = gswiki_engine::record_access(
                    self.store,
                    std::slice::from_ref(&knowledge),
                    "mcp:canonical_get",
                );
                tool_success(&object)
            }
            "canonical_recall" => {
                let query = required_string(&arguments, "query")?;
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(10);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let spec = QuerySpec::for_text(query, limit);
                let outcome = gswiki_engine::recall_scoped(
                    self.store,
                    self.harness.as_str(),
                    self.embedder.as_ref().map(|value| value.as_ref()),
                    spec,
                    arguments
                        .get("memory_limit")
                        .and_then(Value::as_u64)
                        .map(|value| value as u32)
                        .unwrap_or(5),
                    arguments
                        .get("include_diagnostics")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    arguments
                        .get("max_context_chars")
                        .and_then(Value::as_u64)
                        .map(|value| value as u32)
                        .unwrap_or(6_000),
                )
                .map_err(|error| error.to_string())?;
                record_recall_access(self.store, &outcome.search, "mcp:canonical_recall");
                tool_success(&outcome)
            }
            "document_list" => {
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(60);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let documents = match arguments.get("query").and_then(Value::as_str) {
                    Some(query) if !query.trim().is_empty() => {
                        gswiki_engine::search_documents(self.store, query, limit)
                    }
                    _ => gswiki_engine::list_documents(self.store, limit),
                }
                .map_err(|error| error.to_string())?;
                tool_success(&documents)
            }
            "document_get" => {
                let document_id = required_string(&arguments, "document_id")?;
                let document = gswiki_engine::load_document(self.store, &document_id)
                    .map_err(|error| error.to_string())?;
                tool_success(&document)
            }
            "memory_due" => {
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(10);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let due = MemoryService::new(&*self.store)
                    .due(limit)
                    .map_err(|error| error.to_string())?;
                tool_success(&due)
            }
            "memory_review" => {
                let knowledge = arguments
                    .get("knowledge_id")
                    .or_else(|| arguments.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "knowledge_id (or id) is required".to_owned())?
                    .to_owned();
                let knowledge = KnowledgeId::from_value(knowledge)?;
                let quality = arguments
                    .get("quality")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "quality is required".to_owned())?;
                let quality = u8::try_from(quality).map_err(|_| "quality exceeds u8".to_owned())?;
                let harness = arguments
                    .get("harness_id")
                    .and_then(Value::as_str)
                    .unwrap_or("mcp");
                let importance = arguments.get("importance").and_then(Value::as_f64);
                let event_id = arguments
                    .get("event_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let state = if let Some(event_id) = event_id {
                    let scope = match arguments
                        .get("memory_scope")
                        .filter(|value| !value.is_null())
                    {
                        Some(value) => {
                            let parsed: gswiki_engine::MemoryScope =
                                serde_json::from_value(value.clone())
                                    .map_err(|error| error.to_string())?;
                            gswiki_engine::MemoryScope::new(parsed.scope_type, &parsed.scope_id)
                                .map_err(|error| error.to_string())?
                        }
                        None => gswiki_engine::MemoryScope::harness(harness)
                            .map_err(|error| error.to_string())?,
                    };
                    let meta = gswiki_engine::ReviewMemoryMeta {
                        event_id: Some(event_id.to_owned()),
                        occurred_at: Some(match arguments
                            .get("occurred_at")
                            .and_then(Value::as_str)
                        {
                            Some(value) => value.to_owned(),
                            None => {
                                use rusqlite::OptionalExtension;
                                self.store
                                    .connection()
                                    .query_row(
                                        "SELECT occurred_at FROM canonical_memory_event_log WHERE event_id=?1",
                                        [event_id],
                                        |row| row.get::<_, Option<String>>(0),
                                    )
                                    .optional()
                                    .map_err(|error| error.to_string())?
                                    .flatten()
                                    .unwrap_or_else(|| chrono::Utc::now().to_rfc3339())
                            }
                        }),
                        scope: Some(scope),
                        decision_id: None,
                    };
                    gswiki_engine::review_memory_with_meta(
                        self.store, &knowledge, quality, harness, importance, &meta,
                    )
                } else {
                    gswiki_engine::review_memory(
                        self.store, &knowledge, quality, harness, importance,
                    )
                }
                .map_err(|error| error.to_string())?;
                tool_success(&state)
            }
            // -----------------------------------------------------------------
            // Palace-compatible tool surface.
            //
            // These names are what the memory palace MCP server exposed and what
            // skills, hooks and prompts call. They are implemented here so the
            // switch does not depend on a renaming shim: each one is backed by
            // GS Wiki data, with the same input contract.
            // -----------------------------------------------------------------
            "memory_retrieve" => {
                let query = required_string(&arguments, "query")?;
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(10);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let kind_filter = arguments.get("type").and_then(Value::as_str);
                let mut spec = QuerySpec::for_text(&query, limit.clamp(1, 50));
                spec.max_depth = 1;
                let mut service = gswiki_engine::SearchService::new(self.store);
                if let Some(embedder) = self.embedder.as_ref() {
                    service = service.with_embedder(embedder.as_ref());
                }
                if let Some(raw_scope) = arguments
                    .get("memory_scope")
                    .filter(|value| !value.is_null())
                {
                    let scope: gswiki_engine::MemoryScope =
                        serde_json::from_value(raw_scope.clone())
                            .map_err(|error| format!("invalid memory_scope: {error}"))?;
                    service = service
                        .with_memory_scope(scope)
                        .map_err(|error| error.to_string())?;
                }
                let outcome = service.search(spec).map_err(|error| error.to_string())?;
                let items: Vec<Value> = outcome
                    .slice
                    .items
                    .iter()
                    .filter(|item| match kind_filter {
                        Some(filter) => format!("{:?}", item.kind).to_ascii_lowercase() == filter,
                        None => true,
                    })
                    .map(|item| {
                        json!({
                            "id": item.knowledge_id.as_str(),
                            "revision_id": item.revision_id.as_str(),
                            "type": format!("{:?}", item.kind).to_ascii_lowercase(),
                            "content": item.summary,
                            "title": item.title,
                            "grounding": item.grounding,
                            "usability": item.usability,
                            "domains": item.domains,
                        })
                    })
                    .collect();
                tool_success(&json!({
                    "query": query,
                    "count": items.len(),
                    "results": items,
                    "operation_id": outcome.operation_id,
                    "decision_id": outcome.decision_id,
                    "rank_state_epoch": outcome.rank_state_epoch,
                    "memory_scope": outcome.memory_scope,
                }))
            }
            "search_by_entity" => {
                let entity = required_string(&arguments, "entity")?;
                let rows =
                    entity_memories(self.store, &entity, 50).map_err(|error| error.to_string())?;
                tool_success(&json!({
                    "entity": entity,
                    "count": rows.len(),
                    "memories": rows
                }))
            }
            "find_relations" => {
                let entity1 = required_string(&arguments, "entity1")?;
                let entity2 = arguments.get("entity2").and_then(Value::as_str);
                let rows = entity_relations(self.store, &entity1, entity2)
                    .map_err(|error| error.to_string())?;
                tool_success(&json!({
                    "entity1": entity1,
                    "entity2": entity2,
                    "count": rows.len(),
                    "relations": rows
                }))
            }
            "memory_write" => {
                let content = required_string(&arguments, "content")?;
                let kind = required_string(&arguments, "type")?;
                let tags: Vec<String> = arguments
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let entities: Vec<String> = arguments
                    .get("entities")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                // The palace wrote straight into a palace table. GS Wiki keeps the
                // staging-then-promote path, so this captures and then promotes the
                // single capture, which is what "write" meant to callers.
                let outcome = write_memory(
                    self.store,
                    &content,
                    &kind,
                    &tags,
                    &entities,
                    "memory_write",
                )
                .map_err(|error| error.to_string())?;
                tool_success(&outcome)
            }
            "memory_batch_import" => {
                let items = arguments
                    .get("items")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "items is required".to_owned())?;
                let mut accepted = 0_u32;
                let mut failed = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    let content = item.get("content").and_then(Value::as_str).unwrap_or("");
                    let kind = item
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("knowledge");
                    let tags: Vec<String> = item
                        .get("tags")
                        .and_then(Value::as_array)
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let entities: Vec<String> = item
                        .get("entities")
                        .and_then(Value::as_array)
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    match write_memory(
                        self.store,
                        content,
                        kind,
                        &tags,
                        &entities,
                        "memory_batch_import",
                    ) {
                        Ok(_) => accepted += 1,
                        Err(error) => {
                            failed.push(json!({"index": index, "error": error.to_string()}))
                        }
                    }
                }
                tool_success(&json!({
                    "accepted": accepted,
                    "failed": failed,
                    "total": items.len()
                }))
            }
            "memory_graph_stats" => {
                let memory =
                    gswiki_engine::quality_report(self.store).map_err(|error| error.to_string())?;
                let counts = store_counts(self.store).map_err(|error| error.to_string())?;
                tool_success(&json!({"graph": counts, "memory": memory}))
            }
            "memory_adaptive_status" => {
                // MCP has no provider handle, so report the stored lifecycle rather
                // than the live one; the HTTP settings endpoint reports both.
                let vectors = gswiki_engine::vector::state(self.store, None)
                    .map_err(|error| error.to_string())?;
                let domains = gswiki_engine::domain::domain_report(self.store)
                    .map_err(|error| error.to_string())?;
                let integrity = gswiki_engine::integrity::report(self.store)
                    .map_err(|error| error.to_string())?;
                tool_success(&json!({
                    "vectors": vectors,
                    "domains": domains,
                    "integrity": integrity,
                }))
            }
            "hybrid_search" => {
                let query = required_string(&arguments, "query")?;
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(10);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let mut spec = QuerySpec::for_text(&query, limit.clamp(1, 50));
                spec.max_depth = 1;
                let mut service = gswiki_engine::SearchService::new(self.store);
                if let Some(embedder) = self.embedder.as_ref() {
                    service = service.with_embedder(embedder.as_ref());
                }
                let outcome = service.search(spec).map_err(|error| error.to_string())?;
                let results: Vec<Value> = outcome
                    .slice
                    .items
                    .iter()
                    .map(|item| {
                        json!({
                            "id": item.knowledge_id.as_str(),
                            "title": item.title,
                            "content": item.summary,
                            "kind": format!("{:?}", item.kind).to_ascii_lowercase(),
                            "grounding": item.grounding,
                            "domains": item.domains,
                        })
                    })
                    .collect();
                tool_success(&json!({"query": query, "count": results.len(), "results": results}))
            }
            "kb_coverage" => {
                let coverage = gswiki_engine::vector::VectorIndex::new(self.store)
                    .coverage()
                    .map_err(|error| error.to_string())?;
                let quality =
                    gswiki_engine::quality_report(self.store).map_err(|error| error.to_string())?;
                tool_success(&json!({"vectors": coverage, "quality": quality}))
            }
            "kb_refresh" => {
                let rebuilt = gswiki_engine::vector::VectorIndex::new(self.store)
                    .rebuild_units()
                    .map_err(|error| error.to_string())?;
                tool_success(&json!({
                    "units_rebuilt": rebuilt,
                    "note": "units rebuilt; run POST /api/v1/models/vectors/rebuild to embed pending objects"
                }))
            }
            // -----------------------------------------------------------------
            // Skill catalogue.
            //
            // Search returns metadata and a path, never a body: instructions
            // attached to a result are a prompt-injection surface, and a body
            // read is a deliberate action (`skill_get` with include_body).
            // -----------------------------------------------------------------
            "fs_read" => {
                let path = required_string(&arguments, "path")?;
                let parsed =
                    gswiki_engine::fs::parse(&path).map_err(|error| error.code().to_owned())?;
                let gswiki_engine::fs::FsPath::Object(id) = parsed else {
                    return Err("EISDIR: use fs_list for directories".to_owned());
                };
                match gswiki_engine::fs::read(self.store, &id) {
                    Ok(Ok(content)) => tool_success(&json!({"path": path, "content": content})),
                    Ok(Err(error)) => Err(error.code().to_owned()),
                    Err(error) => Err(error.to_string()),
                }
            }
            "fs_write" => {
                let path = required_string(&arguments, "path")?;
                let content = required_string(&arguments, "content")?;
                let parsed =
                    gswiki_engine::fs::parse(&path).map_err(|error| error.code().to_owned())?;
                match gswiki_engine::fs::write(self.store, &parsed, &content) {
                    Ok(Ok(submitted)) => tool_success(&submitted),
                    Ok(Err(error)) => Err(error.code().to_owned()),
                    Err(error) => Err(error.to_string()),
                }
            }
            "fs_list" => {
                let path = required_string(&arguments, "path")?;
                let parsed =
                    gswiki_engine::fs::parse(&path).map_err(|error| error.code().to_owned())?;
                match gswiki_engine::fs::list(self.store, &parsed) {
                    Ok(Ok(listing)) => tool_success(&listing),
                    Ok(Err(error)) => Err(error.code().to_owned()),
                    Err(error) => Err(error.to_string()),
                }
            }
            "skill_search" => {
                let query = required_string(&arguments, "query")?;
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(10);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                // A harness only ever sees its own skills unless it explicitly
                // asks for another: procedures are not portable between harnesses.
                let harness = arguments
                    .get("harness")
                    .and_then(Value::as_str)
                    .unwrap_or(self.harness.as_str());
                let domain = arguments.get("domain").and_then(Value::as_str);
                let hits = gswiki_engine::skill::search_filtered(
                    self.store,
                    &query,
                    limit,
                    Some(harness),
                    domain,
                )
                .map_err(|error| error.to_string())?;
                tool_success(&json!({
                    "query": query,
                    "harness": harness,
                    "domain": domain,
                    "count": hits.len(),
                    "skills": hits
                }))
            }
            "skill_get" => {
                let skill_id = required_string(&arguments, "skill_id")?;
                let include_body = arguments
                    .get("include_body")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let skills = gswiki_engine::skill::list(self.store, false)
                    .map_err(|error| error.to_string())?;
                let Some(skill) = skills.into_iter().find(|item| item.skill_id == skill_id) else {
                    return Err(format!("skill {skill_id} not found"));
                };
                // Skills are not cross-callable: another harness asking for this id
                // is a mistake, not a permission question.
                if skill.harness_id != self.harness {
                    return Err(format!(
                        "skill {skill_id} belongs to harness {} and is not callable from {}",
                        skill.harness_id, self.harness
                    ));
                }
                let mut payload = json!({
                    "skill_id": skill.skill_id,
                    "harness_id": skill.harness_id,
                    "name": skill.name,
                    "description": skill.description,
                    "path": skill.path,
                    "body_chars": skill.body_chars,
                    "triggers": skill.triggers,
                    "state": gswiki_engine::skill::state_for(self.store, &skill.skill_id)
                        .map_err(|error| error.to_string())?,
                });
                if include_body {
                    let (_, body) = gswiki_engine::skill::read_body(self.store, &skill_id)
                        .map_err(|error| error.to_string())?;
                    payload["body"] = Value::String(body);
                }
                tool_success(&payload)
            }
            "skill_declare_review" => {
                let skill_id = required_string(&arguments, "skill_id")?;
                let reviewed_at = arguments
                    .get("reviewed_at")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                gswiki_engine::skill::declare_review(self.store, &skill_id, reviewed_at.as_deref())
                    .map_err(|error| error.to_string())?;
                let state = gswiki_engine::skill::state_for(self.store, &skill_id)
                    .map_err(|error| error.to_string())?;
                tool_success(&json!({"skill_id": skill_id, "state": state}))
            }
            "skill_in_domain" => {
                let domain = required_string(&arguments, "domain")?;
                let mut hits = gswiki_engine::skill::in_domain(self.store, &domain)
                    .map_err(|error| error.to_string())?;
                // Harness ids are domains too, but a business-domain query still
                // only returns procedures the caller can actually invoke.
                if !domain.contains('-') && domain != self.harness {
                    hits.retain(|hit| hit.harness_id == self.harness);
                }
                tool_success(&json!({"domain": domain, "count": hits.len(), "skills": hits}))
            }
            "skill_report" => {
                // Defaults to the caller's own catalogue. `harness` names another
                // one explicitly, which is a diagnostic action, not discovery.
                let harness = arguments
                    .get("harness")
                    .and_then(Value::as_str)
                    .unwrap_or(self.harness.as_str());
                let report = gswiki_engine::skill::report_for_harness(self.store, harness)
                    .map_err(|error| error.to_string())?;
                tool_success(&report)
            }
            "skill_for_knowledge" => {
                let knowledge = required_string(&arguments, "knowledge_id")?;
                let mut skills = gswiki_engine::skill::skills_for_knowledge(self.store, &knowledge)
                    .map_err(|error| error.to_string())?;
                // Same rule as every other skill surface: only the caller's own
                // harness is visible.
                skills.retain(|skill| skill.harness_id == self.harness);
                tool_success(&json!({"knowledge_id": knowledge, "skills": skills}))
            }
            "quality_report" => {
                let report =
                    gswiki_engine::quality_report(self.store).map_err(|error| error.to_string())?;
                tool_success(&report)
            }
            "organize_diagnostics" => {
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(20);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let report = OrganizerService::new(self.store)
                    .diagnose(limit)
                    .map_err(|error| error.to_string())?;
                tool_success(&report)
            }
            "knowledge_timeline" => {
                let at = arguments
                    .get("at")
                    .and_then(Value::as_str)
                    .map(|value| {
                        chrono::DateTime::parse_from_rfc3339(value)
                            .map(|timestamp| timestamp.with_timezone(&chrono::Utc))
                            .map_err(|error| format!("invalid at: {error}"))
                    })
                    .transpose()?
                    .unwrap_or_else(chrono::Utc::now);
                let limit = arguments
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let signals = gswiki_engine::timeline(self.store, at, limit)
                    .map_err(|error| error.to_string())?;
                tool_success(&json!({"at": at.to_rfc3339(), "signals": signals}))
            }
            "knowledge_signal" => {
                let knowledge = required_string(&arguments, "knowledge_id")?;
                let (resolved, redirected) =
                    gswiki_engine::resolve_identity(self.store, &knowledge)
                        .map_err(|error| error.to_string())?;
                let signal = gswiki_engine::load_signal(self.store, &resolved)
                    .map_err(|error| error.to_string())?;
                tool_success(&json!({
                    "requested": knowledge,
                    "resolved": resolved,
                    "redirected": redirected,
                    "signal": signal
                }))
            }
            "knowledge_dimensions" => {
                let report = dimension_report(self.store)?;
                tool_success(&report)
            }
            "memory_capture" => {
                let content = required_string(&arguments, "content")?;
                let kind = arguments
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("fact");
                let input = gswiki_engine::CaptureInput {
                    harness_id: arguments
                        .get("harness_id")
                        .and_then(Value::as_str)
                        .unwrap_or("mcp")
                        .to_owned(),
                    session_id: arguments
                        .get("session_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    kind: gswiki_engine::CaptureKind::parse(kind)
                        .map_err(|error| error.to_string())?,
                    content,
                    subject: arguments
                        .get("subject")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    tags: arguments
                        .get("tags")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default(),
                    source_ref: arguments
                        .get("source_ref")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    confidence: arguments.get("confidence").and_then(Value::as_f64),
                };
                let result =
                    gswiki_engine::capture(self.store, input).map_err(|error| error.to_string())?;
                tool_success(&result)
            }
            "memory_captures" => {
                let harness = arguments.get("harness_id").and_then(Value::as_str);
                let status = arguments.get("status").and_then(Value::as_str);
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(50);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let captures = gswiki_engine::list_captures(self.store, harness, status, limit)
                    .map_err(|error| error.to_string())?;
                tool_success(&captures)
            }
            "memory_consolidate" => {
                let dry_run = arguments
                    .get("dry_run")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let report = gswiki_engine::consolidate(self.store, dry_run)
                    .map_err(|error| error.to_string())?;
                tool_success(&report)
            }
            "legacy_import_status" => {
                let (nodes, relations, quarantined) = self
                    .store
                    .legacy_counts()
                    .map_err(|error| error.to_string())?;
                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&json!({
                            "nodes": nodes,
                            "relations": relations,
                            "quarantined": quarantined
                        })).map_err(|error| error.to_string())?
                    }]
                }))
            }
            "knowledge_mine" => {
                let query = required_string(&arguments, "query")?;
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(12);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let evaluation_mode = arguments
                    .get("evaluation_mode")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let context = WorkshopService::new(self.store)
                    .mine(&query, limit, evaluation_mode)
                    .map_err(|error| error.to_string())?;
                tool_success(&context)
            }
            "knowledge_propose" => {
                let mut input: ProposalBatchInput = serde_json::from_value(arguments)
                    .map_err(|error| format!("invalid proposal batch: {error}"))?;
                input.actor = self.principal.actor();
                let outcome = WorkshopService::new(self.store)
                    .propose(input)
                    .map_err(|error| error.to_string())?;
                tool_success(&outcome)
            }
            "knowledge_review" => {
                let status = arguments
                    .get("status")
                    .cloned()
                    .map(serde_json::from_value::<ProposalStatus>)
                    .transpose()
                    .map_err(|error| error.to_string())?;
                let kind = arguments
                    .get("kind")
                    .cloned()
                    .map(serde_json::from_value::<WorkshopKind>)
                    .transpose()
                    .map_err(|error| error.to_string())?;
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(50);
                let limit = u32::try_from(limit).map_err(|_| "limit exceeds u32".to_owned())?;
                let include_test = arguments
                    .get("include_test")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let diagnostics = OrganizerService::new(self.store)
                    .diagnose(20)
                    .map_err(|error| error.to_string())?;
                let service = WorkshopService::new(self.store);
                let proposals = service
                    .list(status, kind, limit)
                    .map_err(|error| error.to_string())?;
                let evaluations = service
                    .evaluations(include_test)
                    .map_err(|error| error.to_string())?;
                tool_success(&json!({
                    "proposals": proposals,
                    "evaluations": evaluations,
                    "diagnostics": diagnostics
                }))
            }
            "knowledge_apply" => {
                let proposal_id = required_string(&arguments, "proposal_id")?;
                let confirmed = arguments
                    .get("confirmed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let reviewer = self.principal.actor();
                let record = WorkshopService::new(self.store)
                    .apply_reviewed(&proposal_id, confirmed, &reviewer)
                    .map_err(|error| error.to_string())?;
                tool_success(&record)
            }
            "knowledge_reject" => {
                let proposal_id = required_string(&arguments, "proposal_id")?;
                let reason = required_string(&arguments, "reason")?;
                let record = WorkshopService::new(self.store)
                    .reject(&proposal_id, &reason)
                    .map_err(|error| error.to_string())?;
                tool_success(&record)
            }
            "gswiki_capabilities" => tool_success(&capabilities()),
            _ => Err(format!("unknown tool {name}")),
        }
    }
}
