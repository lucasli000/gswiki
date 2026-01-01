#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

//! [修改内容→影响范围→验证方式]
//! 定义跨 MCP/HTTP/CLI 共享的稳定契约；不执行 I/O，不保存渲染或凭据状态。
//! 通过纯单元测试验证 ID、时间区间、预算与审计状态机。

pub mod audit;
pub mod contract;
pub mod dimension;
pub mod hash;
pub mod id;
pub mod knowledge;

pub use audit::*;
pub use contract::*;
pub use dimension::*;
pub use hash::*;
pub use id::*;
pub use knowledge::*;
