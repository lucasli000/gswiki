#![recursion_limit = "512"]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

//! [修改内容→影响范围→验证方式]
//! 将 Canonical 应用服务暴露为 MCP stdio；每个进程拥有一个 Store，无全局状态。
//! stdout 仅输出 JSON-RPC，日志只写 stderr；单元测试覆盖工具与错误边界。

pub mod budget;
pub mod capability;
pub mod engine_state;
pub mod http;
mod mcp;
pub mod security;
pub mod settings;

pub(crate) use mcp::{mcp_tool_names, successor};
pub use mcp::{McpService, McpSurface};
