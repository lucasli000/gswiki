//! [修改内容→影响范围→验证方式]
//! 第三档 `agent-native` 五工具门面：recall / verify / propose / feedback / trace。
//! 所有输出均为紧凑 JSON 对象且受 `max_chars` 硬顶约束；不调用远端 LLM Chat，不自动发布提案。
//! 验证：mcp::agent_native_tests 覆盖预算、确定性、权限、审核门控与真实 SQL 审计字段。

use super::*;
use gswiki_domain::{CanonicalPayload, KnowledgeId};
use gswiki_engine::{MemoryScope, RelationProposal, SummaryProposal};
use rusqlite::{params, OptionalExtension};
use serde_json::{Map, Value};

const AGENT_PROPOSAL_MODEL: &str = "agent-native-mcp";
const CAPTURE_KINDS: [&str; 5] = ["preference", "decision", "gotcha", "fact", "reference"];
const PROPOSAL_NOTE: &str = "submitted_for_review_not_published";

const GUIDE_CURRENT: &str = "Current head revision; check evidence_count before relying on it.";
const GUIDE_STALE: &str = "Expected revision is stale; use current_revision content instead.";
const GUIDE_INACTIVE: &str = "Object is inactive; do not cite it as current knowledge.";
const GUIDE_NOT_FOUND: &str = "No matching knowledge found; do not assume unverified facts.";

impl<'a> McpService<'a> {
    pub(super) fn agent_recall(&mut self, arguments: Value) -> std::result::Result<Value, String> {
        let budget = budget_arg(&arguments, "max_chars", 1800, 256, 6000).unwrap_or(1800);
        match self.recall_value(&arguments) {
            Ok(value) => {
                let mut fallback = json!({"cards": [], "truncated": true});
                if let Some(op) = value.get("operation_id").cloned() {
                    fallback["operation_id"] = op;
                }
                if let Some(dec) = value.get("decision_id").cloned() {
                    fallback["decision_id"] = dec;
                }
                Ok(tool_json_ok(value, budget, fallback))
            }
            Err(message) => Ok(tool_json_err("invalid_argument", &message, budget)),
        }
    }

    pub(super) fn agent_verify(&mut self, arguments: Value) -> std::result::Result<Value, String> {
        let budget = budget_arg(&arguments, "max_chars", 1200, 256, 2000).unwrap_or(1200);
        match self.verify_value(&arguments) {
            Ok(value) => {
                let fallback = json!({
                    "status": value.get("status").cloned().unwrap_or_else(|| json!("unknown")),
                    "truncated": true
                });
                Ok(tool_json_ok(value, budget, fallback))
            }
            Err(message) => Ok(tool_json_err("invalid_argument", &message, budget)),
        }
    }

    pub(super) fn agent_propose(&mut self, arguments: Value) -> std::result::Result<Value, String> {
        let budget = budget_arg(&arguments, "max_chars", 1200, 256, 2000).unwrap_or(1200);
        match self.propose_value(&arguments) {
            Ok(value) => Ok(tool_json_ok(
                value,
                budget,
                json!({"note": PROPOSAL_NOTE, "truncated": true}),
            )),
            Err(message) => Ok(tool_json_err("invalid_argument", &message, budget)),
        }
    }

    pub(super) fn agent_feedback(
        &mut self,
        arguments: Value,
    ) -> std::result::Result<Value, String> {
        let budget = budget_arg(&arguments, "max_chars", 1200, 256, 2000).unwrap_or(1200);
        match self.feedback_value(&arguments) {
            Ok(value) => Ok(tool_json_ok(
                value,
                budget,
                json!({"recorded": true, "truncated": true}),
            )),
            Err(message) => Ok(tool_json_err("invalid_argument", &message, budget)),
        }
    }

    pub(super) fn agent_trace(&mut self, arguments: Value) -> std::result::Result<Value, String> {
        let budget = budget_arg(&arguments, "max_chars", 1800, 256, 4000).unwrap_or(1800);
        match self.trace_value(&arguments) {
            Ok(value) => {
                let fallback = json!({
                    "state": value.get("state").cloned().unwrap_or(Value::Null),
                    "truncated": true
                });
                Ok(tool_json_ok(value, budget, fallback))
            }
            Err(message) => Ok(tool_json_err("invalid_argument", &message, budget)),
        }
    }

    fn recall_value(&mut self, args: &Value) -> SResult<Value> {
        let query = req_string(args, "query")?;
        if query.is_empty() {
            return Err("query must be a non-empty string".into());
        }
        let limit: u32 = match args.get("limit").filter(|v| !v.is_null()) {
            Some(value) => value
                .as_u64()
                .ok_or_else(|| "limit must be a non-negative integer".to_owned())?
                .clamp(1, 8) as u32,
            None => 3,
        };
        let include_evidence = opt_bool(args, "include_evidence", false)?;
        let scope = parse_scope(args)?;

        // Drain pending outbox only when non-empty (same freshness contract as HTTP /search),
        // avoiding an unconditional writer transaction on every concurrent recall.
        let outbox = gswiki_engine::outbox::OutboxWorker::new(&*self.store);
        let pending = outbox.health().map_err(|error| error.to_string())?.pending;
        if pending > 0 {
            outbox
                .process_pending()
                .map_err(|error| error.to_string())?;
        }
        let spec = QuerySpec::for_text(&query, limit);
        let mut search = SearchService::new(self.store);
        if let Some(embedder) = self.embedder.as_ref() {
            search = search.with_embedder(embedder.as_ref());
        }
        if let Some(scope) = scope.clone() {
            search = search
                .with_memory_scope(scope)
                .map_err(|error| error.to_string())?;
        }
        // Pure compute + short audit persist (same pattern as HTTP /search) avoids running
        // OutboxWorker::process_pending() inside every concurrent recall on a write transaction.
        let outcome = match search.search_compute(spec.clone()) {
            Ok((outcome, audit)) => {
                SearchService::persist_audit(self.store, audit)
                    .map_err(|error| error.to_string())?;
                outcome
            }
            Err(gswiki_engine::EngineError::InvalidState(message))
                if message == SearchService::NEEDS_INDEX_REBUILD =>
            {
                search.search(spec).map_err(|error| error.to_string())?
            }
            Err(error) => return Err(error.to_string()),
        };
        let operation_id = outcome.operation_id.as_str().to_owned();
        let decision_id = outcome.decision_id.as_ref().map(|d| d.as_str().to_owned());
        let rank_state_epoch = outcome.rank_state_epoch;

        let mut cards = Vec::new();
        for item in outcome.slice.items.iter().take(limit as usize) {
            let state: Option<String> = self
                .store
                .connection()
                .query_row(
                    "SELECT state FROM knowledge_object WHERE knowledge_id=?1",
                    [item.knowledge_id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            if state.as_deref() != Some("active") {
                continue;
            }
            let mut card = json!({
                "id": item.knowledge_id.as_str(),
                "rev": item.revision_id.as_str(),
                "kind": item.kind,
                "title": item.title,
                "summary": item.summary,
                "grounding": item.grounding,
            });
            if include_evidence {
                let evidence = self.evidence_rows(item.knowledge_id.as_str(), 3)?;
                card["evidence"] = Value::Array(evidence);
            }
            cards.push(card);
        }
        // Mark ONLY the cards actually returned to the model as exposed, so feedback
        // opened/applied on them is valid while unreturned slice tails stay unexposed.
        // Exposure bookkeeping never fails the read.
        let card_ids: Vec<String> = cards
            .iter()
            .filter_map(|c| c.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        if !card_ids.is_empty() {
            if let Err(error) = gswiki_engine::render_feedback::record_search_slice_exposed(
                self.store,
                &operation_id,
                scope.as_ref(),
                &card_ids,
                None,
            ) {
                eprintln!("agent-native recall exposure record warning: {error}");
            }
        }
        let mut out = json!({
            "cards": cards,
            "truncated": false,
            "operation_id": operation_id,
        });
        if let Some(decision_id) = decision_id {
            out["decision_id"] = Value::String(decision_id);
        }
        if let Some(epoch) = rank_state_epoch {
            out["rank_state_epoch"] = json!(epoch);
        }
        Ok(out)
    }

    fn evidence_rows(&self, knowledge_id: &str, limit: u32) -> SResult<Vec<Value>> {
        let mut statement = self
            .store
            .connection()
            .prepare(
                "SELECT DISTINCT ce.evidence_id, ce.locator, ce.excerpt
                 FROM canonical_evidence_link el
                 JOIN canonical_evidence ce ON ce.evidence_id=el.evidence_id
                 WHERE el.subject_id=?1
                 ORDER BY ce.evidence_id LIMIT ?2",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![knowledge_id, limit], |row| {
                Ok(json!({
                    "evidence_id": row.get::<_, String>(0)?,
                    "locator": row.get::<_, String>(1)?,
                    "excerpt": row.get::<_, String>(2)?,
                }))
            })
            .map_err(|error| error.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| error.to_string())?);
        }
        Ok(out)
    }

    fn verify_value(&mut self, args: &Value) -> SResult<Value> {
        let knowledge_id = opt_string(args, "knowledge_id")?;
        let query = opt_string(args, "query")?;
        let expected = opt_string(args, "expected_revision")?;
        if let Some(id) = knowledge_id.filter(|v| !v.trim().is_empty()) {
            let mut value = self.verify_by_id(id.trim(), expected.as_deref())?;
            self.record_verify_open(&mut value);
            return Ok(value);
        }
        if let Some(text) = query.filter(|v| !v.trim().is_empty()) {
            let mut spec = QuerySpec::for_text(text.trim(), 1);
            spec.max_depth = 0;
            let mut search = SearchService::new(self.store);
            if let Some(embedder) = self.embedder.as_ref() {
                search = search.with_embedder(embedder.as_ref());
            }
            let outcome = search.search(spec).map_err(|error| error.to_string())?;
            if let Some(first) = outcome.slice.items.first() {
                let mut value =
                    self.verify_by_id(first.knowledge_id.as_str(), expected.as_deref())?;
                value["matched_by"] = json!("query");
                self.record_verify_open(&mut value);
                return Ok(value);
            }
            return Ok(json!({
                "status": "not_found",
                "matched_by": "query",
                "guidance": GUIDE_NOT_FOUND
            }));
        }
        Err("provide knowledge_id or query".into())
    }

    /// Close the feedback loop honestly: when an agent calls `verify` on a knowledge item
    /// that was previously delivered in a recall render, that is a factual `opened` action.
    /// Reuse `feedback_access` (which routes through `call_tool("memory_access", ...)` so all
    /// capability/read-only and exposure gates are enforced). Best-effort: never fails verify.
    fn record_verify_open(&mut self, value: &mut Value) {
        if value.get("status").and_then(Value::as_str) != Some("current") {
            return;
        }
        let Some(kid) = value.get("id").and_then(Value::as_str).map(str::to_owned) else {
            return;
        };
        let render: Option<(String, String, Option<String>, Option<String>)> = self
            .store
            .connection()
            .query_row(
                "SELECT o.operation_id, o.decision_id, o.scope_type, o.scope_id
                 FROM canonical_memory_render_item i
                 JOIN canonical_memory_render_operation o ON o.operation_id=i.operation_id
                 WHERE i.knowledge_id=?1
                 ORDER BY o.rowid DESC LIMIT 1",
                [&kid],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((operation_id, decision_id, scope_type, scope_id)) = render else {
            return;
        };
        let mut fb_args = json!({
            "mode": "access",
            "action": "opened",
            "operation_id": operation_id,
            "decision_id": decision_id,
            "knowledge_ids": [kid],
        });
        if let Some(st) = scope_type {
            fb_args["memory_scope"] = json!({
                "scope_type": st,
                "scope_id": scope_id.unwrap_or_default(),
            });
        }
        // Permission pre-check: read-only principals never trigger a writer connection.
        if !self
            .principal
            .allows(crate::security::tool_capability("memory_access"))
        {
            value["feedback_opened"] = json!("skipped");
            return;
        }
        let query_only: i64 = self
            .store
            .connection()
            .query_row("PRAGMA query_only", [], |r| r.get(0))
            .unwrap_or(1);
        let result = if query_only != 0 {
            // HTTP ReadPool runs verify on PRAGMA query_only=ON connections; use a separate
            // short-lived writable Store for the feedback row so the read pool stays pure,
            // carrying the exact caller principal/harness into full permission checks.
            let db_file: String = self
                .store
                .connection()
                .query_row(
                    "SELECT file FROM pragma_database_list WHERE name='main'",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or_default();
            if db_file.is_empty() {
                self.feedback_access(&fb_args)
            } else {
                let root_dir = std::path::Path::new(&db_file)
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_default();
                match gswiki_engine::Store::open(root_dir) {
                    Ok(mut rw_store) => {
                        let mut tmp = McpService::new(&mut rw_store)
                            .with_harness(self.harness.clone())
                            .with_surface(self.surface)
                            .with_principal(self.principal.clone());
                        tmp.feedback_access(&fb_args)
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
        } else {
            self.feedback_access(&fb_args)
        };
        let status = match result {
            Ok(res) => {
                let inserted = res.get("inserted").and_then(Value::as_u64).unwrap_or(0);
                let duplicate = res.get("duplicate").and_then(Value::as_u64).unwrap_or(0);
                if inserted > 0 {
                    "recorded"
                } else if duplicate > 0 {
                    "duplicate"
                } else {
                    "not_attributed"
                }
            }
            Err(_) => "skipped",
        };
        value["feedback_opened"] = json!(status);
    }

    fn verify_by_id(&self, knowledge_id: &str, expected: Option<&str>) -> SResult<Value> {
        let row: Option<(String, String, Option<String>)> = self
            .store
            .connection()
            .query_row(
                "SELECT kind, state, head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [knowledge_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((_kind, state, head)) = row else {
            return Ok(json!({
                "status": "not_found",
                "id": knowledge_id,
                "guidance": GUIDE_NOT_FOUND
            }));
        };
        if state != "active" {
            let (resolved, redirected) = gswiki_engine::resolve_identity(self.store, knowledge_id)
                .map_err(|error| error.to_string())?;
            let mut out = json!({
                "status": "inactive",
                "id": knowledge_id,
                "state": state,
                "guidance": GUIDE_INACTIVE
            });
            if redirected || (state == "merged" && resolved != knowledge_id) {
                out["redirected_to"] = json!(resolved);
            }
            return Ok(out);
        }
        let Some(head_revision) = head else {
            return Ok(json!({
                "status": "not_found",
                "id": knowledge_id,
                "guidance": GUIDE_NOT_FOUND
            }));
        };
        let (title, summary) = self.object_text(&head_revision)?;
        let evidence_count: i64 = self
            .store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_evidence_link WHERE subject_id=?1",
                [knowledge_id],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if expected.is_some_and(|value| value != head_revision) {
            return Ok(json!({
                "status": "stale",
                "id": knowledge_id,
                "current_revision": head_revision,
                "title": title,
                "summary": summary,
                "evidence_count": evidence_count,
                "guidance": GUIDE_STALE
            }));
        }
        Ok(json!({
            "status": "current",
            "id": knowledge_id,
            "current_revision": head_revision,
            "title": title,
            "summary": summary,
            "evidence_count": evidence_count,
            "guidance": GUIDE_CURRENT
        }))
    }

    fn object_text(&self, revision_id: &str) -> SResult<(String, String)> {
        let payload_json: Option<String> = self
            .store
            .connection()
            .query_row(
                "SELECT payload_json FROM knowledge_revision WHERE revision_id=?1",
                [revision_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(raw) = payload_json else {
            return Ok((String::new(), String::new()));
        };
        let payload: CanonicalPayload =
            serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        Ok(match &payload {
            CanonicalPayload::Concept { name, summary, .. } => (name.clone(), summary.clone()),
            CanonicalPayload::Topic { name, description } => (name.clone(), description.clone()),
            CanonicalPayload::Assertion(assertion) => {
                let summary = assertion
                    .claim_text
                    .clone()
                    .or_else(|| {
                        assertion
                            .relation
                            .as_ref()
                            .map(|relation| relation.predicate_id.clone())
                    })
                    .unwrap_or_default();
                let title = summary.chars().take(80).collect::<String>();
                (title, summary)
            }
            CanonicalPayload::Procedure(p) => {
                let summary = p
                    .steps
                    .iter()
                    .map(|step| format!("{}: {}", step.name, step.instruction))
                    .collect::<Vec<_>>()
                    .join("\n");
                let summary = if summary.is_empty() {
                    p.title.clone()
                } else {
                    summary
                };
                (p.title.clone(), summary)
            }
            CanonicalPayload::Policy(p) => (p.title.clone(), p.statement.clone()),
            CanonicalPayload::Episode(p) => {
                let summary = if p.key_actions_summary.is_empty() {
                    p.task_signature.clone()
                } else {
                    p.key_actions_summary.join("；")
                };
                (p.task_signature.clone(), summary)
            }
            CanonicalPayload::FailurePattern(p) => (
                p.title.clone(),
                format!("{}\n纠正：{}", p.bad_outcome, p.correction),
            ),
            CanonicalPayload::Inquiry(p) => (p.question.clone(), p.question.clone()),
        })
    }

    fn propose_value(&mut self, args: &Value) -> SResult<Value> {
        let mode = opt_string(args, "mode")?.unwrap_or_else(|| "capture".to_owned());
        match mode.as_str() {
            "capture" => self.propose_capture(args),
            "relation" => self.propose_relation(args),
            "summary" => self.propose_summary(args),
            other => Err(format!(
                "unknown propose mode {other}; use capture, relation or summary"
            )),
        }
    }

    fn propose_capture(&mut self, args: &Value) -> SResult<Value> {
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| "content is required for capture mode".to_owned())?;
        let chars = content.trim().chars().count();
        if !(8..=4_000).contains(&chars) {
            return Err("capture content must contain 8..=4000 characters".into());
        }
        let kind = opt_string(args, "kind")?.unwrap_or_else(|| "fact".to_owned());
        if !CAPTURE_KINDS.contains(&kind.as_str()) {
            return Err(format!(
                "invalid capture kind {kind}; use preference, decision, gotcha, fact or reference"
            ));
        }
        let mut mapped = Map::new();
        mapped.insert("content".into(), json!(content));
        mapped.insert("kind".into(), json!(kind));
        mapped.insert("harness_id".into(), json!(self.harness));
        if let Some(subject) = opt_string(args, "subject")? {
            mapped.insert("subject".into(), json!(subject));
        }
        if let Some(source_ref) = opt_string(args, "source_ref")? {
            mapped.insert("source_ref".into(), json!(source_ref));
        }
        let untrusted = opt_bool(args, "untrusted", false)?;
        if let Some(tags) = args.get("tags").filter(|v| !v.is_null()) {
            let mut tags = parse_string_items(tags, "tags")?;
            if untrusted && !tags.iter().any(|t| t.as_str() == Some("untrusted-source")) {
                tags.push(json!("untrusted-source"));
            }
            mapped.insert("tags".into(), Value::Array(tags));
        } else if untrusted {
            mapped.insert("tags".into(), json!(["untrusted-source"]));
        }
        let result = self
            .call_tool("memory_capture", Value::Object(mapped))
            .map_err(|error| format!("capture failed: {error}"))?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(inner_text(&result));
        }
        let inner = inner_json(&result)?;
        let mut out = json!({
            "mode": "capture",
            "captured": true,
            "id": inner.get("capture_id").cloned().unwrap_or(Value::Null),
            "status": inner.get("status").cloned().unwrap_or(Value::Null),
        });
        if untrusted {
            out["trust"] = json!("untrusted_staging_only");
        }
        Ok(out)
    }

    fn propose_relation(&mut self, args: &Value) -> SResult<Value> {
        let subject_id = req_string(args, "subject_id")?;
        let object_id = req_string(args, "object_id")?;
        let predicate_id = req_string(args, "predicate_id")?;
        let rationale = req_string(args, "rationale")?;
        if rationale.chars().count() > 1_200 {
            return Err("rationale must be at most 1200 characters".into());
        }
        let evidence = args
            .get("evidence_ids")
            .ok_or_else(|| "evidence_ids must be a non-empty array of strings".to_owned())?;
        let evidence_ids = non_empty_strings(evidence, "evidence_ids")?;
        let confidence = confidence_arg(args)?;
        let relation = RelationProposal {
            subject_id: KnowledgeId::from_value(&subject_id)?,
            object_id: KnowledgeId::from_value(&object_id)?,
            predicate_id,
            rationale,
            confidence,
            evidence_ids: serde_json::from_value::<Vec<gswiki_domain::EvidenceId>>(json!(
                evidence_ids
            ))
            .map_err(|error| format!("invalid evidence_ids: {error}"))?,
        };
        let input = ProposalBatchInput {
            model: AGENT_PROPOSAL_MODEL.to_owned(),
            // Dispatch of legacy `knowledge_propose` rebinds actor to principal.actor(),
            // which would make a local owner its own reviewer. Bind an explicit agent
            // author here after the same WriteProposal capability check so review
            // separation (`author != reviewer`) holds for human reviewers.
            actor: format!("agent:{}", self.harness),
            relations: vec![relation],
            cleaning: vec![],
            summaries: vec![],
        };
        self.submit_workshop(input, "relation")
    }

    fn propose_summary(&mut self, args: &Value) -> SResult<Value> {
        let knowledge_id = req_string(args, "knowledge_id")?;
        let summary = args
            .get("summary")
            .and_then(Value::as_str)
            .ok_or_else(|| "summary is required for summary mode".to_owned())?
            .to_owned();
        let summary_len = summary.trim().chars().count();
        if !(8..=500).contains(&summary_len) {
            return Err("summary must contain 8..=500 characters".into());
        }
        let rationale = req_string(args, "rationale")?;
        if rationale.chars().count() > 1_200 {
            return Err("rationale must be at most 1200 characters".into());
        }
        let evidence = args
            .get("evidence_ids")
            .ok_or_else(|| "evidence_ids must be a non-empty array of strings".to_owned())?;
        let evidence_ids = non_empty_strings(evidence, "evidence_ids")?;
        let confidence = confidence_arg(args)?;
        let expected = match opt_string(args, "expected_revision")? {
            Some(value) if !value.trim().is_empty() => value,
            _ => self
                .store
                .connection()
                .query_row(
                    "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1 AND state='active'",
                    [knowledge_id.as_str()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
                .flatten()
                .ok_or_else(|| format!("active knowledge object {knowledge_id} has no head revision"))?,
        };
        let proposal = SummaryProposal {
            knowledge_id: KnowledgeId::from_value(&knowledge_id)?,
            expected_revision: gswiki_domain::RevisionId::from_value(&expected)?,
            summary,
            rationale,
            confidence,
            evidence_ids: serde_json::from_value::<Vec<gswiki_domain::EvidenceId>>(json!(
                evidence_ids
            ))
            .map_err(|error| format!("invalid evidence_ids: {error}"))?,
        };
        let input = ProposalBatchInput {
            model: AGENT_PROPOSAL_MODEL.to_owned(),
            actor: format!("agent:{}", self.harness),
            relations: vec![],
            cleaning: vec![],
            summaries: vec![proposal],
        };
        self.submit_workshop(input, "summary")
    }

    fn submit_workshop(&mut self, input: ProposalBatchInput, mode: &str) -> SResult<Value> {
        if !self
            .principal
            .allows(crate::security::Capability::WriteProposal)
        {
            return Err("EPERM: WriteProposal capability is required".into());
        }
        let outcome = WorkshopService::new(self.store)
            .propose(input)
            .map_err(|error| error.to_string())?;
        let mut proposal_ids = Vec::new();
        let mut statuses = Vec::new();
        for item in &outcome.items {
            proposal_ids.push(json!(item.proposal_id));
            statuses.push(json!(item.status));
        }
        let status = statuses
            .first()
            .cloned()
            .unwrap_or_else(|| json!("duplicate"));
        Ok(json!({
            "mode": mode,
            "proposal_ids": proposal_ids,
            "status": status,
            "statuses": statuses,
            "note": PROPOSAL_NOTE
        }))
    }

    /// Record real render-access outcomes (`memory_access`), SM-2 review scheduling
    /// (`memory_review`), or reversible scoped recall suppression (`retire_recall` /
    /// `restore_recall`). We deliberately do not call MSP `signal.feedback`:
    /// `docs/MSP.md` specifies that `signal.feedback` only lands in the opinion mailbox
    /// and never changes ranking, whereas render access and review update the real
    /// feedback/scheduler state with server-side idempotency and exposure gates.
    fn feedback_value(&mut self, args: &Value) -> SResult<Value> {
        let mode = opt_string(args, "mode")?.unwrap_or_else(|| "access".to_owned());
        match mode.as_str() {
            "access" => self.feedback_access(args),
            "review" => self.feedback_review(args),
            "signal" => self.feedback_signal(args),
            other => Err(format!(
                "unknown feedback mode {other}; use access, review or signal"
            )),
        }
    }

    fn feedback_signal(&mut self, args: &Value) -> SResult<Value> {
        let verdict = req_string(args, "verdict")?;
        let (target_kind, is_retire) = match verdict.as_str() {
            "unhelpful" | "wrong" => ("retired", true),
            "restore" => ("restored", false),
            other => {
                return Err(format!(
                    "verdict must be unhelpful, wrong or restore; got {other}"
                ))
            }
        };
        const MISSING_SCOPE_MSG: &str = "memory_scope is required for signal feedback so suppression never leaks across agents/sessions";
        let scope = parse_scope(args)?.ok_or_else(|| MISSING_SCOPE_MSG.to_owned())?;
        let knowledge_id = KnowledgeId::from_value(&req_string(args, "knowledge_id")?)?;
        let mut effective_occurred_at = opt_string(args, "occurred_at")?;
        let scope_type = scope.scope_type.as_str().to_owned();

        // retire_recall deduplicates on event_id + request hash (which includes
        // occurred_at and event_kind, not revision). A static (verdict, knowledge_id,
        // scope) key would swallow a second post-restore retire as a replay, so
        // derive new transition keys from the previous recall-axis event_id, and
        // reuse that last recall-axis event when already in the target kind. Query
        // the event log rather than access_state.last_event_id, because intervening
        // recall exposure events overwrite last_event_id.
        let last_recall_event: Option<(String, String, Option<String>)> = self
            .store
            .connection()
            .query_row(
                "SELECT event_id, event_kind, occurred_at FROM canonical_memory_event_log
                 WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3
                   AND event_kind IN ('retired','restored')
                 ORDER BY event_seq DESC LIMIT 1",
                params![
                    knowledge_id.as_str(),
                    scope_type.as_str(),
                    scope.scope_id.as_str()
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;

        let event_id = match opt_string(args, "event_id")? {
            Some(id) if !id.trim().is_empty() => id.trim().to_owned(),
            Some(_) => return Err("event_id must be a non-empty string".into()),
            None => match &last_recall_event {
                Some((prev_id, prev_kind, prev_time)) if prev_kind == target_kind => {
                    effective_occurred_at = prev_time.clone();
                    prev_id.clone()
                }
                _ => derive_signal_event_id(
                    &verdict,
                    knowledge_id.as_str(),
                    &scope,
                    last_recall_event.as_ref().map(|(id, _, _)| id.as_str()),
                ),
            },
        };

        let result = if is_retire {
            gswiki_engine::retire_recall(
                &*self.store,
                &knowledge_id,
                &scope,
                &event_id,
                effective_occurred_at.as_deref(),
            )
        } else {
            gswiki_engine::restore_recall(
                &*self.store,
                &knowledge_id,
                &scope,
                &event_id,
                effective_occurred_at.as_deref(),
            )
        };
        result.map_err(|error| error.to_string())?;

        Ok(json!({
            "mode": "signal",
            "verdict": verdict,
            "knowledge_id": knowledge_id.as_str(),
            "scope": scope,
            "applied": true,
            "note": "reversible_scoped_recall_change"
        }))
    }

    fn feedback_access(&mut self, args: &Value) -> SResult<Value> {
        let action = req_string(args, "action")?;
        if !["exposed", "opened", "applied"].contains(&action.as_str()) {
            return Err("action must be exposed, opened or applied".into());
        }
        let operation_id = req_string(args, "operation_id")?;
        let decision_id = req_string(args, "decision_id")?;
        let ids_value = args
            .get("knowledge_ids")
            .ok_or_else(|| "knowledge_ids must be a non-empty array".to_owned())?;
        let knowledge_ids = non_empty_strings(ids_value, "knowledge_ids")?;
        let mut mapped = Map::new();
        mapped.insert("action".into(), json!(action));
        mapped.insert("operation_id".into(), json!(operation_id));
        mapped.insert("decision_id".into(), json!(decision_id));
        mapped.insert("knowledge_ids".into(), json!(knowledge_ids));
        if let Some(scope) = parse_scope(args)? {
            mapped.insert(
                "memory_scope".into(),
                serde_json::to_value(scope).map_err(|error| error.to_string())?,
            );
        }
        if let Some(epoch) = args.get("rank_state_epoch").filter(|v| !v.is_null()) {
            let epoch = epoch
                .as_u64()
                .ok_or_else(|| "rank_state_epoch must be a non-negative integer".to_owned())?;
            mapped.insert("rank_state_epoch".into(), json!(epoch));
        }
        for key in ["event_id", "occurred_at"] {
            if let Some(value) = opt_string(args, key)? {
                mapped.insert(key.to_owned(), json!(value));
            }
        }
        // Model ergonomics: opened/applied require non-empty event_id & occurred_at in engine.
        // Derive a deterministic event_id from (operation, action, sorted ids, scope) when omitted
        // so identical model retries deduplicate; default occurred_at to server clock.
        if !mapped.contains_key("event_id") {
            use std::hash::{Hash, Hasher};
            let mut sorted = knowledge_ids.clone();
            sorted.sort();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            format!(
                "{operation_id}|{action}|{sorted:?}|{}",
                mapped
                    .get("memory_scope")
                    .map(|v| v.to_string())
                    .unwrap_or_default()
            )
            .hash(&mut hasher);
            mapped.insert(
                "event_id".into(),
                json!(format!("fb_{}_{:016x}", action, hasher.finish())),
            );
        }
        if action != "exposed" && !mapped.contains_key("occurred_at") {
            // Engine derives stored event_id per (base_event_id, knowledge_id); reuse the
            // stored occurred_at of the first item on retry so request_hash matches.
            let base_id = mapped
                .get("event_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let first_id = knowledge_ids.iter().min().cloned().unwrap_or_default();
            let identity = serde_json::to_vec(&(base_id.trim(), first_id.as_str()))
                .map_err(|error| error.to_string())?;
            let stored_event_id = format!(
                "mev_feedback_{}",
                gswiki_domain::ContentHash::from_bytes(&identity).hex_suffix()
            );
            let existing_time: Option<String> = self
                .store
                .connection()
                .query_row(
                    "SELECT occurred_at FROM canonical_memory_event_log WHERE event_id=?1",
                    [&stored_event_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            mapped.insert(
                "occurred_at".into(),
                json!(existing_time.unwrap_or_else(|| chrono::Utc::now().to_rfc3339())),
            );
        }
        let result = self
            .call_tool("memory_access", Value::Object(mapped))
            .map_err(|error| error.to_string())?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(inner_text(&result));
        }
        let inner = inner_json(&result)?;
        Ok(json!({
            "mode": "access",
            "inserted": inner.get("inserted").cloned().unwrap_or(json!(0)),
            "duplicate": inner.get("duplicate").cloned().unwrap_or(json!(0)),
            "ignored_unrendered": inner.get("ignored_unrendered").cloned().unwrap_or(json!(0)),
        }))
    }

    fn feedback_review(&mut self, args: &Value) -> SResult<Value> {
        let knowledge_id = req_string(args, "knowledge_id")?;
        let quality = args
            .get("quality")
            .and_then(Value::as_u64)
            .ok_or_else(|| "quality must be an integer in 0..=5".to_owned())?;
        if quality > 5 {
            return Err("quality must be an integer in 0..=5".into());
        }
        let mut mapped = Map::new();
        mapped.insert("knowledge_id".into(), json!(knowledge_id));
        mapped.insert("quality".into(), json!(quality));
        mapped.insert("harness_id".into(), json!(self.harness));
        if let Some(scope) = parse_scope(args)? {
            mapped.insert(
                "memory_scope".into(),
                serde_json::to_value(scope).map_err(|error| error.to_string())?,
            );
        }
        for key in ["event_id", "occurred_at"] {
            if let Some(value) = opt_string(args, key)? {
                mapped.insert(key.to_owned(), json!(value));
            }
        }
        if let Some(importance) = args.get("importance").filter(|v| !v.is_null()) {
            let value = importance
                .as_f64()
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                .ok_or_else(|| "importance must be a number in 0..=1".to_owned())?;
            mapped.insert("importance".into(), json!(value));
        }
        let result = self
            .call_tool("memory_review", Value::Object(mapped))
            .map_err(|error| error.to_string())?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(inner_text(&result));
        }
        let inner = inner_json(&result)?;
        Ok(json!({
            "mode": "review",
            "knowledge_id": inner.get("knowledge_id").cloned().unwrap_or(Value::Null),
            "interval_days": inner.get("interval_days").cloned().unwrap_or(Value::Null),
            "repetitions": inner.get("repetitions").cloned().unwrap_or(Value::Null),
            "due_at": inner.get("due_at").cloned().unwrap_or(Value::Null),
            "review_count": inner.get("review_count").cloned().unwrap_or(Value::Null),
        }))
    }

    fn trace_value(&mut self, args: &Value) -> SResult<Value> {
        let knowledge_id = req_string(args, "knowledge_id")?;
        let row: Option<(String, Option<String>)> = self
            .store
            .connection()
            .query_row(
                "SELECT state, head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [knowledge_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((state, head)) = row else {
            return Ok(json!({"status": "not_found"}));
        };
        let (resolved, redirected) =
            gswiki_engine::resolve_identity(self.store, knowledge_id.as_str())
                .map_err(|error| error.to_string())?;
        let mut out = json!({
            "knowledge_id": knowledge_id.as_str(),
            "state": state,
            "head_revision": head,
            "revisions": self.recent_revisions(knowledge_id.as_str())?,
            "evidence": self.trace_evidence(knowledge_id.as_str())?,
            "proposals": self.recent_proposals(knowledge_id.as_str())?,
        });
        if redirected {
            out["redirected_to"] = json!(resolved);
        }
        Ok(out)
    }

    fn recent_revisions(&self, knowledge_id: &str) -> SResult<Vec<Value>> {
        // `knowledge_revision` stores its timestamp as `recorded_from` (not `created_at`).
        let mut statement = self
            .store
            .connection()
            .prepare(
                "SELECT revision_id, recorded_from FROM knowledge_revision
                 WHERE knowledge_id=?1 ORDER BY revision_no DESC LIMIT 4",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([knowledge_id], |row| {
                Ok(json!({
                    "revision_id": row.get::<_, String>(0)?,
                    "created_at": row.get::<_, String>(1)?,
                }))
            })
            .map_err(|error| error.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| error.to_string())?);
        }
        Ok(out)
    }

    fn trace_evidence(&self, knowledge_id: &str) -> SResult<Vec<Value>> {
        let mut statement = self
            .store
            .connection()
            .prepare(
                "SELECT DISTINCT ce.evidence_id, ce.locator
                 FROM canonical_evidence_link el
                 JOIN canonical_evidence ce ON ce.evidence_id=el.evidence_id
                 WHERE el.subject_id=?1
                 ORDER BY ce.evidence_id LIMIT 5",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([knowledge_id], |row| {
                Ok(json!({
                    "evidence_id": row.get::<_, String>(0)?,
                    "locator": row.get::<_, String>(1)?,
                }))
            })
            .map_err(|error| error.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| error.to_string())?);
        }
        Ok(out)
    }

    fn recent_proposals(&self, knowledge_id: &str) -> SResult<Vec<Value>> {
        let mut statement = self
            .store
            .connection()
            .prepare(
                "SELECT proposal_id, kind, status FROM canonical_workshop_proposal
                 WHERE json_extract(payload_json,'$.knowledge_id')=?1
                    OR json_extract(payload_json,'$.subject_id')=?1
                    OR json_extract(payload_json,'$.object_id')=?1
                 ORDER BY created_at DESC, proposal_id DESC LIMIT 2",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([knowledge_id], |row| {
                Ok(json!({
                    "proposal_id": row.get::<_, String>(0)?,
                    "kind": row.get::<_, String>(1)?,
                    "status": row.get::<_, String>(2)?,
                }))
            })
            .map_err(|error| error.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| error.to_string())?);
        }
        Ok(out)
    }
}

type SResult<T> = std::result::Result<T, String>;

fn req_string(args: &Value, key: &str) -> std::result::Result<String, String> {
    opt_string(args, key)?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{key} is required and must be a non-empty string"))
}

fn opt_string(args: &Value, key: &str) -> std::result::Result<Option<String>, String> {
    match args.get(key).filter(|v| !v.is_null()) {
        Some(value) => value
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| format!("{key} must be a string")),
        None => Ok(None),
    }
}

fn opt_bool(args: &Value, key: &str, default: bool) -> std::result::Result<bool, String> {
    match args.get(key).filter(|v| !v.is_null()) {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| format!("{key} must be a boolean")),
        None => Ok(default),
    }
}

fn derive_signal_event_id(
    verdict: &str,
    knowledge_id: &str,
    scope: &MemoryScope,
    last_event_id: Option<&str>,
) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (
        verdict,
        knowledge_id,
        scope.scope_type.as_str(),
        scope.scope_id.as_str(),
        last_event_id,
    )
        .hash(&mut hasher);
    format!("fb_sig_{verdict}_{:016x}", hasher.finish())
}

fn budget_arg(
    args: &Value,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> std::result::Result<usize, String> {
    match args.get(key).filter(|v| !v.is_null()) {
        Some(value) => {
            let raw = value
                .as_u64()
                .ok_or_else(|| format!("{key} must be a non-negative integer"))?;
            Ok(raw.clamp(min as u64, max as u64) as usize)
        }
        None => Ok(default),
    }
}

fn parse_scope(args: &Value) -> std::result::Result<Option<MemoryScope>, String> {
    let Some(raw) = args.get("memory_scope").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if !raw.is_object() {
        return Err("memory_scope must be an object with scope_type and scope_id".into());
    }
    let mut normalized = raw.clone();
    if let Some(obj) = normalized.as_object_mut() {
        // Model ergonomics: global scope is frequently sent as scope_id "global" or omitted;
        // normalize only these harmless spellings to canonical empty scope_id.
        if obj.get("scope_type").and_then(Value::as_str) == Some("global")
            && obj
                .get("scope_id")
                .map(|v| v.is_null() || v.as_str().is_some_and(|s| s.is_empty() || s == "global"))
                .unwrap_or(true)
        {
            obj.insert("scope_id".into(), json!(""));
        }
    }
    let parsed: MemoryScope = serde_json::from_value(normalized)
        .map_err(|error| format!("invalid memory_scope: {error}"))?;
    let valid = MemoryScope::new(parsed.scope_type, &parsed.scope_id)
        .map_err(|error| format!("invalid memory_scope: {error}"))?;
    Ok(Some(valid))
}

fn parse_string_items(value: &Value, label: &str) -> std::result::Result<Vec<Value>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| format!("{label} must be an array of strings"))?;
    items
        .iter()
        .map(|item| {
            let text = item
                .as_str()
                .ok_or_else(|| format!("{label} must contain only strings"))?;
            Ok(json!(text))
        })
        .collect()
}

fn non_empty_strings(value: &Value, label: &str) -> std::result::Result<Vec<String>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| format!("{label} must be a non-empty array of strings"))?;
    if items.is_empty() {
        return Err(format!("{label} must be a non-empty array of strings"));
    }
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("{label} items must be non-empty strings"))
        })
        .collect()
}

fn confidence_arg(args: &Value) -> std::result::Result<f64, String> {
    match args.get("confidence").filter(|v| !v.is_null()) {
        Some(value) => {
            let number = value
                .as_f64()
                .filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
                .ok_or_else(|| "confidence must be a number within 0..=1".to_owned())?;
            Ok(number)
        }
        None => Ok(0.7),
    }
}

fn inner_json(response: &Value) -> std::result::Result<Value, String> {
    serde_json::from_str(&inner_text(response))
        .map_err(|error| format!("inner tool returned non-JSON payload: {error}"))
}

fn inner_text(response: &Value) -> String {
    response
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("inner tool failed")
        .to_owned()
}

fn tool_json_ok(value: Value, budget: usize, fallback: Value) -> Value {
    let text = fit_value(value, budget, fallback);
    json!({"content": [{"type": "text", "text": text}]})
}

fn tool_json_err(code: &str, message: &str, budget: usize) -> Value {
    let budget = budget.max(256);
    let short: String = message.chars().take(360).collect();
    let value = json!({"error": {"code": code, "message": short}});
    let text = fit_value(value, budget, json!({"error": {"code": code}}));
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": true
    })
}

/// Deterministic character-budget fitter. Never slices raw JSON bytes: it shortens
/// summary/excerpt/locator text fields first, then drops trailing array cards, and
/// finally falls back to a tiny valid JSON object that always fits `budget`.
fn fit_value(mut value: Value, budget: usize, fallback: Value) -> String {
    if let Some(text) = fits(&value, budget) {
        return text;
    }
    if let Some(map) = value.as_object_mut() {
        if map.contains_key("truncated") {
            map.insert("truncated".into(), Value::Bool(true));
        }
    }
    for limit in [200, 96, 40, 16] {
        shorten_text_fields(&mut value, limit);
        if let Some(text) = fits(&value, budget) {
            return text;
        }
    }
    for key in ["cards", "proposals", "evidence", "revisions"] {
        loop {
            let popped = value
                .get_mut(key)
                .and_then(Value::as_array_mut)
                .and_then(|items| items.pop())
                .is_some();
            if !popped {
                break;
            }
            if let Some(map) = value.as_object_mut() {
                map.insert("truncated".into(), Value::Bool(true));
            }
            if let Some(text) = fits(&value, budget) {
                return text;
            }
        }
    }
    fits(&fallback, budget).unwrap_or_else(|| "{\"truncated\":true}".to_owned())
}

fn fits(value: &Value, budget: usize) -> Option<String> {
    let text = serde_json::to_string(value).ok()?;
    (text.chars().count() <= budget).then_some(text)
}

fn shorten_text_fields(value: &mut Value, limit: usize) {
    match value {
        Value::Object(map) => {
            for key in ["summary", "excerpt", "locator"] {
                if let Some(Value::String(text)) = map.get_mut(key) {
                    if text.chars().count() > limit {
                        *text = text.chars().take(limit).collect();
                    }
                }
            }
            for child in map.values_mut() {
                shorten_text_fields(child, limit);
            }
        }
        Value::Array(items) => {
            for item in items {
                shorten_text_fields(item, limit);
            }
        }
        _ => {}
    }
}
