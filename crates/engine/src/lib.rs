#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

//! [修改内容→影响范围→验证方式]
//! 提供 SQLite 新库、只读旧库导入、内容寻址审计产物与认证账本。
//! 所有外部副作用均由调用方显式创建；不驻留全局连接、订阅或后台任务。

pub mod access;
pub mod activation;
pub mod agent;
pub mod agent_brain;
pub mod artifact;
pub mod asset;
pub mod candidate;
pub mod canonical;
pub mod capture;
pub mod cleaning;
pub mod connector;
pub mod consolidate;
pub mod dedupe;
pub mod derive;
pub mod dimension;
pub mod documents;
pub mod domain;
pub mod entity_link;
pub mod error;
pub mod eval;
pub mod evidence;
pub mod evidence_backfill;
pub mod execution;
pub mod feedback;
pub mod fs;
pub mod import_docs;
pub mod integrity;
pub mod job;
pub mod judge;
pub mod ledger;
pub mod legacy;
pub mod maintenance;
pub mod memory;
pub mod memory_context;
pub mod memory_event;
pub mod memory_inject;
pub mod memory_kind;
pub mod memory_staging;
pub mod migration;
pub mod mine;
pub mod model;
pub mod msp;
pub mod organizer;
pub mod outbox;
pub mod palace;
pub mod projection;
pub mod recall;
pub mod relation;
pub mod render_feedback;
pub mod retrieval;
pub mod search;
pub mod session;
pub mod signal;
pub mod skill;
pub mod store;
pub mod usage;
pub mod vector;
pub mod workshop;

pub use agent::{
    organize as organize_knowledge, recover_interrupted, run as run_agent_task, run_detail,
    AgentTask, OrganizeSummary, PublishPolicy, RunSummary, TaskBudget,
};
pub use artifact::*;
pub use asset::*;
pub use candidate::*;
pub use canonical::*;
pub use capture::*;
pub use connector::*;
pub use consolidate::*;
pub use derive::*;
pub use dimension::*;
pub use documents::*;
pub use domain::*;
pub use error::*;
pub use eval::{add_query, eval_runs, run_evaluation, seed as eval_seed, EvalMetrics};
pub use evidence::*;
pub use evidence_backfill::{backfill as backfill_evidence, EvidenceBackfillReport};
pub use execution::*;
pub use import_docs::{import_docs, ImportDocsReport};
pub use integrity::*;
pub use ledger::*;
pub use legacy::*;
pub use memory::*;
pub use memory_event::*;
pub use memory_inject::persist_render_manifest_for_inject;
pub use migration::*;
pub use model::*;
pub use msp::persist_event_render_manifest;
pub use organizer::*;
pub use outbox::*;
pub use projection::*;
pub use recall::*;
pub use relation::*;
pub use render_feedback::*;
pub use retrieval::{advance_retrieval_generation, retrieval_generation};
pub use search::*;
pub use signal::*;
pub use skill::{Skill, SkillHit, SkillState};
pub use store::*;
pub use vector::*;
pub use workshop::*;
