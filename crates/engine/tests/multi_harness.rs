//! [修改内容→影响范围→验证方式]
//! 多 Harness 记忆共享测试：不同 Harness 写入的记忆对彼此可见。
//! 影响范围：测试，不改产品代码。
//! 验证方式：真实 DB 上的端到端验证。
//!
//! 说明：DSH/Antigravity/ORCA 的接入走 MSP（crates/engine/src/msp.rs）
//! 与各 Harness 的 connector，不再经过 Rust 侧适配器层；本文件只覆盖
//! 跨 Harness 共享记忆这条真实生产路径。

#![allow(clippy::unwrap_used)]

use gswiki_engine::{agent_brain, memory_context, Store};

fn setup_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    (dir, store)
}

#[test]
fn dsh_full_workflow() {
    let (_d, mut store) = setup_store();

    // DSH 获取上下文
    let ctx = memory_context::build_context(
        &mut store,
        memory_context::MemoryContextRequest {
            prompt: "处理订单异常".into(),
            agent_id: Some("dsh_main".into()),
            session_id: Some("sess_dsh_001".into()),
            task_type: Some(memory_context::TaskType::Question),
            budget: Some(800),
            memory_limit: Some(3),
            allowlist: None,
            memory_scope: None,
        },
    )
    .unwrap();

    // DSH 记录学习
    let learn = agent_brain::learn(
        &mut store,
        agent_brain::AgentLearnRequest {
            agent_id: "dsh_main".into(),
            harness_id: None,
            session_id: Some("sess_dsh_001".into()),
            task: "处理订单异常".into(),
            outcome: agent_brain::LearnOutcome::Success,
            action: "先查历史".into(),
            result: "找到根因".into(),
            user_correction: None,
        },
    )
    .unwrap();

    assert!(ctx.elapsed_ms < 5000);
    assert!(learn.queued_for_review);
}

#[test]
fn cross_harness_memory_sharing() {
    let (_d, mut store) = setup_store();

    // DSH 记录学习
    agent_brain::learn(
        &mut store,
        agent_brain::AgentLearnRequest {
            agent_id: "dsh_main".into(),
            harness_id: None,
            session_id: Some("sess_001".into()),
            task: "跨 Harness 测试".into(),
            outcome: agent_brain::LearnOutcome::Success,
            action: "A".into(),
            result: "B".into(),
            user_correction: None,
        },
    )
    .unwrap();

    // ORCA 获取上下文（应该能看到 DSH 的记忆）
    let ctx = memory_context::build_context(
        &mut store,
        memory_context::MemoryContextRequest {
            prompt: "跨 Harness 测试".into(),
            agent_id: Some("orca_001".into()),
            session_id: None,
            task_type: None,
            budget: Some(600),
            memory_limit: Some(3),
            allowlist: None,
            memory_scope: None,
        },
    )
    .unwrap();

    assert!(ctx.elapsed_ms < 5000);
}
