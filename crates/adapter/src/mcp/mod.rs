//! MCP 面：将 Canonical 应用服务暴露为 MCP stdio；每个进程一个 Store，无全局状态。
//! stdout 仅输出 JSON-RPC，日志只写 stderr。

mod agent_native;
#[cfg(test)]
mod agent_native_tests;
mod catalog;
mod dispatch;
mod helpers;
mod memory_legacy;
#[cfg(test)]
mod tests;

use catalog::*;
pub(crate) use catalog::{mcp_tool_names, successor};
use helpers::*;
use memory_legacy::*;

pub(crate) use anyhow::Result;
pub(crate) use gswiki_domain::{KnowledgeId, OperationId, QuerySpec, SnapshotId, SnapshotSelector};
pub(crate) use gswiki_engine::{
    CanonicalEngine, MemoryService, OrganizerService, ProposalBatchInput, ProposalStatus,
    SearchService, Store, WorkshopKind, WorkshopService,
};
pub(crate) use serde::Serialize;
pub(crate) use serde_json::{json, Value};
pub(crate) use std::io::{BufRead, Write};

const DEFAULT_PROTOCOL: &str = "2024-11-05";
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Which tool surface a connection advertises.
///
/// `Core` is the six-verb surface — read, list, write, search, exec, state — that a
/// harness can learn once. `Full` adds the 43 specialised tools with a deprecation
/// prefix so existing callers keep working for one release. `AgentNative` advertises
/// five task-facing verbs (recall, verify, propose, feedback, trace).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpSurface {
    Core,
    Full,
    AgentNative,
}

impl McpSurface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Full => "full",
            Self::AgentNative => "agent-native",
        }
    }

    /// Parse an explicit surface label (for example an HTTP header value).
    pub fn from_label(value: &str) -> Option<Self> {
        match value {
            "core" => Some(Self::Core),
            "full" => Some(Self::Full),
            "agent-native" => Some(Self::AgentNative),
            _ => None,
        }
    }

    pub fn from_env() -> Self {
        parse_surface(std::env::var("GSWIKI_MCP_SURFACE").ok().as_deref())
    }
}

/// Only explicit labels narrow or change the surface. A typo must not silently drop
/// tools, so unknown values warn on stderr and fall back to `full`.
fn parse_surface(value: Option<&str>) -> McpSurface {
    if let Some(label) = value {
        if let Some(surface) = McpSurface::from_label(label) {
            return surface;
        }
        eprintln!("gswiki: unknown GSWIKI_MCP_SURFACE={label}; using full");
    }
    McpSurface::Full
}

fn instructions_for(surface: McpSurface) -> &'static str {
    match surface {
        McpSurface::AgentNative => {
            "At task start, use recall to fetch current, verified rules for the active scope. Before a high-impact action, use verify to confirm a rule is still active and at the expected revision; never treat single-source or unverified memories as fact. Submit new experience with propose, which enters candidate review rather than publishing directly. Report outcome or review signals with feedback, and inspect provenance with trace."
        }
        McpSurface::Core => {
            "Use search to find active knowledge, read/list to inspect objects and directories, write to stage proposal markdown for review, state for health, and exec only for bounded long tasks. Write and exec never bypass review gates."
        }
        McpSurface::Full => {
            "Use knowledge_mine to collect evidence and pair hints, knowledge_propose to submit grounded candidates, knowledge_review to inspect quality gates, and knowledge_apply only after explicit confirmation. Similarity is never a Canonical Relation."
        }
    }
}

const AGENT_NATIVE_NAMES: [&str; 5] = ["recall", "verify", "propose", "feedback", "trace"];

pub struct McpService<'a> {
    store: &'a mut Store,
    /// Harness that owns this connection. Skills are harness-private: a procedure
    /// written for one harness is not callable from another, so the catalogue is
    /// scoped to the caller rather than merged across harnesses.
    harness: String,
    /// Provider for the query embedding. Without it the semantic channel is skipped,
    /// so a connection that has one must pass it or search silently degrades to
    /// lexical-only.
    embedder: Option<std::sync::Arc<dyn gswiki_engine::model::Embedder>>,
    /// Tool surface advertised by `tools/list`. Dispatch keeps every legacy name.
    surface: McpSurface,
    /// Chat provider for `exec action=agent`. A transport that has none must say so
    /// instead of pretending the long task ran.
    chat: Option<std::sync::Arc<dyn gswiki_engine::model::Chat>>,
    /// Who is calling. Stdio connections are the local owner; HTTP connections inherit the
    /// principal the authorization layer resolved. Tools are filtered and enforced by it,
    /// so a read-only token cannot reach a publishing tool by guessing its name.
    principal: crate::security::Principal,
}

impl std::fmt::Debug for McpService<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpService")
            .field("harness", &self.harness)
            .field("has_embedder", &self.embedder.is_some())
            .field("principal", &self.principal)
            .field("surface", &self.surface.as_str())
            .field("has_chat", &self.chat.is_some())
            .finish()
    }
}

impl<'a> McpService<'a> {
    pub fn new(store: &'a mut Store) -> Self {
        Self {
            store,
            harness: std::env::var("GSWIKI_HARNESS")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "dsh".to_owned()),
            embedder: None,
            surface: McpSurface::from_env(),
            chat: None,
            // A stdio MCP server is launched by the user's own client on the user's own
            // machine, so it is the local owner rather than an anonymous local caller.
            principal: crate::security::Principal::local_owner(),
        }
    }

    /// Attach the query embedder so the semantic channel participates.
    pub fn with_embedder(
        mut self,
        embedder: Option<std::sync::Arc<dyn gswiki_engine::model::Embedder>>,
    ) -> Self {
        self.embedder = embedder;
        self
    }

    /// Override the harness for this connection.
    pub fn with_harness(mut self, harness: impl Into<String>) -> Self {
        self.harness = harness.into();
        self
    }

    /// Pin the surface explicitly instead of reading the environment.
    pub fn with_surface(mut self, surface: McpSurface) -> Self {
        self.surface = surface;
        self
    }

    /// Attach the chat provider that `exec action=agent` needs.
    pub fn with_chat(
        mut self,
        chat: Option<std::sync::Arc<dyn gswiki_engine::model::Chat>>,
    ) -> Self {
        self.chat = chat;
        self
    }

    /// Attach the caller's principal; the local owner is the default for stdio.
    pub fn with_principal(mut self, principal: crate::security::Principal) -> Self {
        self.principal = principal;
        self
    }

    /// Which retrieval channel this connection runs. Recorded in evaluation variants so
    /// a lexical-only run is never compared against a hybrid one.
    fn channel(&self) -> &'static str {
        if self.embedder.is_some() {
            "hybrid"
        } else {
            "lexical"
        }
    }

    pub fn run_stdio(&mut self) -> Result<()> {
        eprintln!("gswiki MCP stdio up");
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout().lock();
        for line in stdin.lock().lines() {
            let line = line?;
            if line.len() > MAX_LINE_BYTES {
                write_response(
                    &mut stdout,
                    &rpc_error(Value::Null, -32600, "request line too large"),
                )?;
                continue;
            }
            let request: Value = match serde_json::from_str(&line) {
                Ok(value) => value,
                Err(error) => {
                    write_response(
                        &mut stdout,
                        &rpc_error(Value::Null, -32700, &format!("parse error: {error}")),
                    )?;
                    continue;
                }
            };
            if let Some(response) = self.handle(request) {
                write_response(&mut stdout, &response)?;
            }
        }
        Ok(())
    }

    pub fn handle(&mut self, request: Value) -> Option<Value> {
        let id = request.get("id").cloned();
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        if method == "notifications/initialized" || (method == "initialized" && id.is_none()) {
            return None;
        }
        let id = id?;
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let response = match method {
            "initialize" => rpc_result(
                id,
                json!({
                    "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(DEFAULT_PROTOCOL),
                    "capabilities": {
                        "tools": {"listChanged": false},
                        "resources": {"subscribe": false, "listChanged": false},
                        "prompts": {"listChanged": false}
                    },
                    "serverInfo": {"name": "gswiki", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": instructions_for(self.surface)
                }),
            ),
            "ping" => rpc_result(id, json!({})),
            "tools/list" => rpc_result(
                id,
                json!({
                    "tools": crate::security::filter_tools(
                        tool_list_for(self.surface),
                        &self.principal
                    )
                }),
            ),
            "resources/list" => rpc_result(id, json!({"resources": resource_list()})),
            "resources/templates/list" => {
                rpc_result(id, json!({"resourceTemplates": resource_templates()}))
            }
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
                match self.read_resource(uri) {
                    Ok(contents) => rpc_result(id, json!({"contents": contents})),
                    Err(error) => rpc_result(id, tool_error(&error)),
                }
            }
            "prompts/list" => rpc_result(id, json!({"prompts": prompt_list()})),
            "prompts/get" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match self.get_prompt(name, arguments) {
                    Ok(prompt) => rpc_result(id, prompt),
                    Err(error) => rpc_result(id, tool_error(&error)),
                }
            }
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match self.call_tool(name, arguments) {
                    Ok(result) => rpc_result(id, result),
                    Err(error)
                        if self.surface == McpSurface::AgentNative
                            && AGENT_NATIVE_NAMES.contains(&name) =>
                    {
                        let message: String = error.chars().take(300).collect();
                        rpc_result(
                            id,
                            json!({
                                "content": [{
                                    "type": "text",
                                    "text": json!({"error": {"code": "tool_error", "message": message}}).to_string()
                                }],
                                "isError": true
                            }),
                        )
                    }
                    Err(error) => rpc_result(id, tool_error(&error)),
                }
            }
            _ => rpc_error(id, -32601, "method not found"),
        };
        Some(response)
    }

    /// Resources are the push side of MCP: a Harness can read these without
    /// knowing what to search for, which is how context gets injected rather
    /// than always pulled.
    fn read_resource(&mut self, uri: &str) -> std::result::Result<Vec<Value>, String> {
        let text = match uri {
            "gswiki://memory/working" => {
                let captures = gswiki_engine::list_captures(self.store, None, None, 20)
                    .map_err(|error| error.to_string())?;
                let due = MemoryService::new(&*self.store)
                    .due(5)
                    .map_err(|error| error.to_string())?;
                render_working_context(&captures, &due)
            }
            "gswiki://documents" => {
                let documents = gswiki_engine::list_documents(self.store, 200)
                    .map_err(|error| error.to_string())?;
                let mut out = String::from("# 知识库文档\n\n");
                for document in documents {
                    out.push_str(&format!(
                        "- **{}** — {} 节，{} 字：{}\n",
                        document.title,
                        document.section_count,
                        document.char_count,
                        document.summary
                    ));
                }
                out
            }
            "gswiki://stats" => {
                let report =
                    gswiki_engine::capture_report(self.store).map_err(|error| error.to_string())?;
                let quality =
                    gswiki_engine::quality_report(self.store).map_err(|error| error.to_string())?;
                serde_json::to_string_pretty(&json!({
                    "capture": report,
                    "reading_projection": quality,
                }))
                .map_err(|error| error.to_string())?
            }
            other => return Err(format!("unknown resource {other}")),
        };
        Ok(vec![json!({
            "uri": uri,
            "mimeType": "text/markdown",
            "text": text
        })])
    }

    /// Prompt templates. A Harness calls these to get a ready-made instruction
    /// block with the recall already embedded, instead of hand-assembling one.
    fn get_prompt(&mut self, name: &str, arguments: Value) -> std::result::Result<Value, String> {
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let (description, text) = match name {
            "recall_for_task" => {
                if query.trim().is_empty() {
                    return Err("query is required".into());
                }
                let spec = QuerySpec::for_text(&query, 10);
                let outcome = gswiki_engine::recall(
                    self.store,
                    self.embedder.as_ref().map(|value| value.as_ref()),
                    spec,
                    5,
                    false,
                    6_000,
                )
                .map_err(|error| error.to_string())?;
                (
                    format!("Recall context for task: {query}"),
                    format!(
                        "Use the following local knowledge while answering. Cite knowledge IDs when a claim depends on it.\n\n{}",
                        outcome.context_markdown
                    ),
                )
            }
            "capture_session" => {
                let digest = arguments
                    .get("digest")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                (
                    "Record what this session learned".to_owned(),
                    format!(
                        "Review the session below and record durable observations with the `memory_capture` tool: preferences, decisions, gotchas, facts. Record only what will still matter next session. Then call `memory_consolidate` if enough corroboration exists.\n\nSession digest:\n{digest}"
                    ),
                )
            }
            other => return Err(format!("unknown prompt {other}")),
        };
        Ok(json!({
            "description": description,
            "messages": [{
                "role": "user",
                "content": {"type": "text", "text": text}
            }]
        }))
    }
}
