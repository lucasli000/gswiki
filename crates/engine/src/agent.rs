//! Knowledge management agent: bounded LLM tasks that produce reviewable
//! proposals.
//!
//! The graph already had the pieces — a mining packet that gathers evidence, a
//! proposal channel, and a quality gate that rejects fabricated evidence — but
//! nothing drove them. This module is that driver.
//!
//! Design constraints, each one learned from the corpus rather than assumed:
//!
//! - **No open tool loop.** Tasks are single-shot structured calls over a packet
//!   the engine prepared. A model free to decide its own next step cannot be
//!   budgeted, audited or reproduced, and on a CPU inference endpoint a runaway
//!   loop is an hours-long mistake.
//! - **Every run is recorded.** Calls, tokens, steps and outcomes land in
//!   `canonical_agent_run`, so cost is attributable and a crashed run is visible
//!   rather than silently missing.
//! - **The agent proposes, never writes.** Proposals go through the existing
//!   quality gate; fabricated evidence ids are rejected there, verified.
//! - **Prompts are code.** They embed the output schema and the evidence rules,
//!   so they are versioned and tested with the rest of the source.

use crate::model::{Chat, ChatMessage};
use crate::{EngineError, Result, Store};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Instant;

/// Prompt revision. Bumped whenever a prompt changes so stored runs can be
/// traced to the wording that produced them.
pub const PROMPT_VERSION: u32 = 1;

/// Which knowledge task to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTask {
    /// Propose semantic relations between objects that a mining packet surfaced.
    Relations,
    /// Write summaries for documents that have none.
    Summaries,
    /// Judge whether same-named objects are the same thing.
    Duplicates,
}

impl AgentTask {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Relations => "relations",
            Self::Summaries => "summaries",
            Self::Duplicates => "duplicates",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "relations" => Ok(Self::Relations),
            "summaries" => Ok(Self::Summaries),
            "duplicates" => Ok(Self::Duplicates),
            other => Err(EngineError::InvalidData(format!(
                "unknown agent task {other}"
            ))),
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Relations => "在挖掘包给出的对象间提出语义关系",
            Self::Summaries => "为缺少摘要的文档补写摘要",
            Self::Duplicates => "判断同名对象是否指同一事物",
        }
    }
}

/// Hard limits for one run. All three are enforced independently: call count
/// alone lets a long input blow the token budget, and tokens alone let a slow
/// endpoint run for hours.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TaskBudget {
    pub max_calls: u32,
    pub max_tokens: u64,
    pub max_seconds: u64,
}

impl Default for TaskBudget {
    fn default() -> Self {
        Self {
            max_calls: 40,
            max_tokens: 400_000,
            max_seconds: 1_800,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Completed,
    /// Stop condition reached: budget exhausted or nothing left to do.
    Bounded,
    Failed,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Bounded => "bounded",
            Self::Failed => "failed",
        }
    }
}

/// Outcome of one task run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub run_id: String,
    pub task: String,
    pub state: String,
    pub calls: u32,
    pub tokens: u64,
    pub proposals_created: u32,
    pub proposals_rejected: u32,
    /// Items the task wanted to process but could not due to budget.
    pub items_skipped: u32,
    pub elapsed_ms: u64,
    pub notes: Vec<String>,
}

/// One prepared unit of work handed to the model.
#[derive(Debug)]
struct WorkItem {
    /// Human-readable label, used for step records and diagnostics.
    label: String,
    prompt: String,
    /// Objects the model may reference, for post-validation. For summaries the
    /// first entry is the target `knowledge_id`.
    allowed_ids: Vec<String>,
    /// Evidence ids that actually exist, for post-validation. For summaries,
    /// real evidence ids linked to the target knowledge object.
    allowed_evidence: Vec<String>,
    /// Target canonical object for summary proposals (None for other tasks).
    target_knowledge_id: Option<String>,
}

/// Run one agent task.
///
/// `limit` bounds how many work items are prepared, independent of the budget,
/// so a caller can request a small sample without changing budget semantics.
pub fn run(
    store: &mut Store,
    chat: &dyn Chat,
    task: AgentTask,
    budget: TaskBudget,
    limit: u32,
) -> Result<RunSummary> {
    let started = Instant::now();
    let run_id = format!(
        "run_{}",
        &hex::encode(Sha256::digest(
            format!(
                "{}-{}-{}",
                task.as_str(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
                std::process::id()
            )
            .as_bytes()
        ))[..24]
    );
    let started_at = chrono::Utc::now().to_rfc3339();
    store.connection().execute(
        "INSERT INTO canonical_agent_run(
            run_id, task, state, budget_calls, budget_tokens, calls_used, tokens_used,
            proposals_created, proposals_rejected, started_at
         ) VALUES (?1,?2,'running',?3,?4,0,0,0,0,?5)",
        params![
            run_id,
            task.as_str(),
            budget.max_calls as i64,
            budget.max_tokens as i64,
            started_at
        ],
    )?;

    let items = prepare_items(store, task, limit)?;
    let notes = Vec::new();
    let mut summary = RunSummary {
        run_id: run_id.clone(),
        task: task.as_str().to_owned(),
        state: RunState::Running.as_str().to_owned(),
        calls: 0,
        tokens: 0,
        proposals_created: 0,
        proposals_rejected: 0,
        items_skipped: 0,
        elapsed_ms: 0,
        notes,
    };

    let mut step = 0_i64;
    let mut items_skipped = 0_u32;
    for item in items {
        if summary.calls >= budget.max_calls {
            summary.notes.push(format!(
                "stopped at {} calls (budget {})",
                summary.calls, budget.max_calls
            ));
            items_skipped += 1;
            continue;
        }
        if summary.tokens >= budget.max_tokens {
            summary.notes.push(format!(
                "stopped at {} tokens (budget {})",
                summary.tokens, budget.max_tokens
            ));
            items_skipped += 1;
            continue;
        }
        if started.elapsed().as_secs() >= budget.max_seconds {
            summary.notes.push(format!(
                "stopped after {}s (budget {}s)",
                started.elapsed().as_secs(),
                budget.max_seconds
            ));
            items_skipped += 1;
            continue;
        }

        let prompt_digest = digest(&item.prompt);
        let outcome = call_model(chat, task, &item);
        summary.calls += 1;
        step += 1;
        match outcome {
            Ok((text, tokens)) => {
                summary.tokens += tokens;
                let output_digest = digest(&text);
                let recorded = record_proposal(store, task, chat.model(), &item, &text);
                match recorded {
                    Ok(outcome) => {
                        summary.proposals_created += outcome.created();
                        summary.proposals_rejected += outcome.rejected + outcome.duplicates;
                        record_step(
                            store,
                            StepRecord {
                                run_id: &run_id,
                                seq: step,
                                kind: "propose",
                                prompt_digest: Some(&prompt_digest),
                                tokens,
                                output_digest: Some(&output_digest),
                                error: None,
                            },
                        )?;
                    }
                    Err(error) => {
                        summary.proposals_rejected += 1;
                        record_step(
                            store,
                            StepRecord {
                                run_id: &run_id,
                                seq: step,
                                kind: "propose",
                                prompt_digest: Some(&prompt_digest),
                                tokens,
                                output_digest: Some(&output_digest),
                                error: Some(&error.to_string()),
                            },
                        )?;
                    }
                }
            }
            Err(error) => {
                summary.proposals_rejected += 1;
                record_step(
                    store,
                    StepRecord {
                        run_id: &run_id,
                        seq: step,
                        kind: "call",
                        prompt_digest: Some(&prompt_digest),
                        tokens: tokens_for(&item.prompt, 0),
                        output_digest: None,
                        error: Some(&error.to_string()),
                    },
                )?;
                summary.notes.push(format!("{}: {error}", item.label));
            }
        }
    }

    // Persist the terminal state before returning.
    summary.items_skipped = items_skipped;
    summary.elapsed_ms = started.elapsed().as_millis() as u64;
    // Anything left unprocessed means the run stopped because of a limit rather
    // than because it finished; either way the state must say so.
    summary.state = if items_skipped > 0 {
        RunState::Bounded.as_str().to_owned()
    } else {
        RunState::Completed.as_str().to_owned()
    };
    store.connection().execute(
        "UPDATE canonical_agent_run SET
            state=?2, calls_used=?3, tokens_used=?4, proposals_created=?5,
            proposals_rejected=?6, finished_at=?7
         WHERE run_id=?1",
        params![
            run_id,
            summary.state,
            summary.calls as i64,
            summary.tokens as i64,
            summary.proposals_created as i64,
            summary.proposals_rejected as i64,
            chrono::Utc::now().to_rfc3339()
        ],
    )?;
    Ok(summary)
}

fn digest(text: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(text.as_bytes())))
}

struct StepRecord<'a> {
    run_id: &'a str,
    seq: i64,
    kind: &'a str,
    prompt_digest: Option<&'a str>,
    tokens: u64,
    output_digest: Option<&'a str>,
    error: Option<&'a str>,
}

fn record_step(store: &Store, step: StepRecord<'_>) -> Result<()> {
    let StepRecord {
        run_id,
        seq,
        kind,
        prompt_digest,
        tokens,
        output_digest,
        error,
    } = step;
    store.connection().execute(
        "INSERT OR REPLACE INTO canonical_agent_step(
            run_id, seq, kind, prompt_digest, tokens_used, output_digest, error, created_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            run_id,
            seq,
            kind,
            prompt_digest,
            tokens as i64,
            output_digest,
            error,
            chrono::Utc::now().to_rfc3339()
        ],
    )?;
    Ok(())
}

/// Rough token estimate: characters / 2.5 is close enough for budgeting and
/// avoids shipping a tokeniser for three languages.
fn tokens_for(text: &str, output_tokens: u64) -> u64 {
    (text.chars().count() as f64 / 2.5) as u64 + output_tokens
}

fn call_model(chat: &dyn Chat, task: AgentTask, item: &WorkItem) -> Result<(String, u64)> {
    let system = system_prompt(task);
    let messages = vec![
        ChatMessage::system(system),
        ChatMessage::user(item.prompt.clone()),
    ];
    let text = chat.complete(&messages, 1_200)?;
    let tokens = tokens_for(&item.prompt, tokens_for(&text, 0));
    Ok((text, tokens))
}

fn system_prompt(task: AgentTask) -> &'static str {
    match task {
        AgentTask::Relations => RELATION_SYSTEM_PROMPT,
        AgentTask::Summaries => SUMMARY_SYSTEM_PROMPT,
        AgentTask::Duplicates => DUPLICATE_SYSTEM_PROMPT,
    }
}

const RELATION_SYSTEM_PROMPT: &str = "你是知识图谱编辑。你会收到一组知识对象及其证据。\
只依据给出的证据判断两个对象之间是否存在明确语义关系。\
输出严格的 JSON：{\"relations\":[{\"subject_id\":\"...\",\"object_id\":\"...\",\"predicate\":\"UPPER_SNAKE_CASE\",\"rationale\":\"一句话理由\",\"confidence\":0.0,\"evidence_ids\":[\"evi_...\"]}]}。\
规则：subject_id 与 object_id 必须来自给定的对象 id；evidence_ids 必须来自给定的证据 id，禁止编造；\
没有充分证据时返回 {\"relations\":[]}；相似不等于有关系；不要输出 JSON 以外的任何文字。";

const SUMMARY_SYSTEM_PROMPT: &str = "你是知识库编辑。你会收到一份文档的标题与若干章节片段。\
为它写一段 40 到 80 字的中文摘要，说明这份文档解决什么问题、覆盖哪些内容。\
输出严格的 JSON：{\"summary\":\"...\"}。不要输出 JSON 以外的任何文字。";

const DUPLICATE_SYSTEM_PROMPT: &str = "你是知识库清理员。你会收到两个同名或近名的知识对象及其描述。\
判断它们是否指同一个事物。输出严格的 JSON：{\"same\":true|false,\"reason\":\"一句话理由\"}。\
只依据给出的描述判断；含义不同、抽象层级不同、适用范围不同都算不同事物。不要输出 JSON 以外的任何文字。";

// ---------------------------------------------------------------------------
// Work preparation
// ---------------------------------------------------------------------------

fn prepare_items(store: &mut Store, task: AgentTask, limit: u32) -> Result<Vec<WorkItem>> {
    match task {
        AgentTask::Relations => prepare_relation_items(store, limit),
        AgentTask::Summaries => prepare_summary_items(store, limit),
        AgentTask::Duplicates => prepare_duplicate_items(store, limit),
    }
}

/// Relations: run the existing mining packet over a few seed queries and hand
/// the model the bounded evidence set it produced.
fn prepare_relation_items(store: &mut Store, limit: u32) -> Result<Vec<WorkItem>> {
    let seeds = relation_seed_queries(store, limit.max(1) as usize)?;
    let mut items = Vec::new();
    for seed in seeds {
        let mut service = crate::workshop::WorkshopService::new(store);
        let context = match service.mine(&seed, 8, false) {
            Ok(context) => context,
            Err(_) => continue,
        };
        if context.pair_hints.is_empty() {
            continue;
        }
        let mut prompt = String::new();
        prompt.push_str("查询：");
        prompt.push_str(&seed);
        prompt.push_str("\n\n对象：\n");
        let mut allowed_ids = Vec::new();
        let mut allowed_evidence = Vec::new();
        for node in &context.nodes {
            let item = &node.item;
            prompt.push_str(&format!(
                "- id={} kind={} title={} summary={}\n",
                item.knowledge_id.as_str(),
                format!("{:?}", item.kind).to_ascii_lowercase(),
                item.title,
                item.summary.chars().take(120).collect::<String>()
            ));
            allowed_ids.push(item.knowledge_id.as_str().to_owned());
            for chain in &node.evidence {
                for evidence in &chain.evidence {
                    allowed_evidence.push(evidence.evidence_id.as_str().to_owned());
                }
            }
        }
        prompt.push_str("\n候选对（仅提示，不是结论）：\n");
        for hint in context.pair_hints.iter().take(12) {
            prompt.push_str(&format!(
                "- {} ≈ {} 共享词={:?} 语义分={:?}\n",
                hint.subject_id.as_str(),
                hint.object_id.as_str(),
                hint.shared_terms.iter().take(4).collect::<Vec<_>>(),
                hint.semantic_score
                    .map(|value| (value * 100.0).round() / 100.0)
            ));
        }
        prompt.push_str("\n证据：\n");
        for node in &context.nodes {
            for chain in &node.evidence {
                for evidence in &chain.evidence {
                    prompt.push_str(&format!(
                        "- id={} locator={} excerpt={}\n",
                        evidence.evidence_id.as_str(),
                        evidence.locator,
                        evidence.excerpt.chars().take(160).collect::<String>()
                    ));
                }
            }
        }
        items.push(WorkItem {
            label: format!("relations:{seed}"),
            prompt,
            allowed_ids,
            allowed_evidence,
            target_knowledge_id: None,
        });
    }
    Ok(items)
}

/// Seed queries: object titles with the most chainable relations, which are the
/// places where a semantic relation is most likely to matter.
fn relation_seed_queries(store: &Store, limit: usize) -> Result<Vec<String>> {
    // [修改内容→影响范围→验证方式] Rotate a bounded deterministic pool of 2000
    // seeds by relations run count instead of repeating the top N every run;
    // run() inserts the current run row before prepare_items, so runs_done
    // already includes this run (run 1 has runs_done=1 -> page 1 offset 0).
    let mut statement = store.connection().prepare(
        "SELECT COALESCE(
                    json_extract(kr.payload_json,'$.value.name'),
                    json_extract(kr.payload_json,'$.value.title'),
                    substr(json_extract(kr.payload_json,'$.value.claim_text'),1,60))
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.state='active' AND ko.kind IN ('concept','topic')
         ORDER BY (
             SELECT COUNT(*) FROM canonical_relation_dim d
             WHERE d.subject_id = ko.knowledge_id AND d.chainable=1
         ) DESC, ko.knowledge_id
         LIMIT 2000",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, Option<String>>(0))?;
    let mut seeds = Vec::new();
    for row in rows {
        if let Some(seed) = row? {
            if seed.trim().chars().count() >= 2 {
                seeds.push(seed);
            }
        }
    }
    let pool_len = seeds.len();
    if limit == 0 || pool_len <= limit {
        return Ok(seeds);
    }
    let runs_done: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_agent_run WHERE task='relations'",
        [],
        |row| row.get(0),
    )?;
    let completed_runs = runs_done.max(1) as usize - 1;
    let offset = (completed_runs * limit) % pool_len;
    Ok(seeds
        .iter()
        .cycle()
        .skip(offset)
        .take(limit)
        .cloned()
        .collect())
}

/// Summaries: active concept/topic objects whose canonical summary field is
/// empty, with linked evidence and outside the 7-day proposal cooldown.
fn prepare_summary_items(store: &mut Store, limit: u32) -> Result<Vec<WorkItem>> {
    // [修改内容→影响范围→验证方式] Select canonical objects (Concept.summary,
    // Topic.description — matching workshop::canonical_summary) with linked
    // evidence and 7-day cooldown exclusion so applied summaries self-clear;
    // verified by summary_candidates_self_clear_and_have_linked_evidence.
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339();
    let mut statement = store.connection().prepare(
        "SELECT ko.knowledge_id, ko.kind,
                COALESCE(json_extract(kr.payload_json,'$.value.name'),'') AS name
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.state='active' AND ko.kind IN ('concept','topic')
           AND (
               (ko.kind='concept' AND TRIM(COALESCE(json_extract(kr.payload_json,'$.value.summary'),'')) = '')
               OR (ko.kind='topic' AND TRIM(COALESCE(json_extract(kr.payload_json,'$.value.description'),'')) = '')
           )
           AND EXISTS (
               SELECT 1 FROM canonical_evidence_link cel
               JOIN canonical_evidence ce ON ce.evidence_id = cel.evidence_id
               WHERE cel.subject_id = ko.knowledge_id
           )
           AND NOT EXISTS (
               SELECT 1 FROM canonical_workshop_proposal p
               WHERE p.kind='summary'
                 AND p.created_at >= ?2
                 AND json_extract(p.payload_json,'$.knowledge_id') = ko.knowledge_id
           )
         ORDER BY ko.created_at ASC, ko.knowledge_id ASC
         LIMIT ?1",
    )?;
    let rows = statement.query_map(params![limit.max(1) as i64, cutoff], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut items = Vec::new();
    for row in rows {
        let (knowledge_id, kind, name) = row?;
        let mut evidence_stmt = store.connection().prepare(
            "SELECT DISTINCT cel.evidence_id, ce.excerpt
             FROM canonical_evidence_link cel
             JOIN canonical_evidence ce ON ce.evidence_id = cel.evidence_id
             WHERE cel.subject_id=?1
             ORDER BY cel.evidence_id LIMIT 20",
        )?;
        let evidence_rows = evidence_stmt.query_map([&knowledge_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut allowed_evidence = Vec::new();
        let mut prompt = format!(
            "请为以下知识对象撰写一段 30–200 字的中文摘要，概括其核心含义与关键要点。\n\
             对象 id：{knowledge_id}\n类型（kind）：{kind}\n名称：{name}\n可用 evidence_ids：\n"
        );
        for evidence in evidence_rows {
            let (evidence_id, excerpt) = evidence?;
            prompt.push_str(&format!(
                "- id={evidence_id} excerpt={}\n",
                excerpt.chars().take(300).collect::<String>()
            ));
            allowed_evidence.push(evidence_id);
        }
        if allowed_evidence.is_empty() {
            continue;
        }
        prompt.push_str(
            "\n只依据上述对象信息撰写摘要，输出严格 JSON：{\"summary\":\"...\"}，不要输出其他文字。",
        );
        items.push(WorkItem {
            label: format!("summaries:{knowledge_id}"),
            prompt,
            allowed_ids: vec![knowledge_id.clone()],
            allowed_evidence,
            target_knowledge_id: Some(knowledge_id),
        });
    }
    Ok(items)
}

/// Duplicates: same-name groups, which the integrity layer already identified.
fn prepare_duplicate_items(store: &mut Store, limit: u32) -> Result<Vec<WorkItem>> {
    let mut statement = store.connection().prepare(
        "SELECT name, COUNT(*) FROM (
            SELECT json_extract(kr.payload_json,'$.value.name') AS name
            FROM knowledge_object ko
            JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
            WHERE ko.state='active' AND ko.kind IN ('concept','topic')
              AND json_extract(kr.payload_json,'$.value.name') IS NOT NULL
         ) GROUP BY name HAVING COUNT(*) > 1 ORDER BY COUNT(*) DESC LIMIT ?1",
    )?;
    let rows = statement.query_map([limit.max(1) as i64], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut items = Vec::new();
    for row in rows {
        let (name, count) = row?;
        let mut detail = store.connection().prepare(
            "SELECT ko.knowledge_id, ko.kind,
                    COALESCE(json_extract(kr.payload_json,'$.value.summary'),
                             json_extract(kr.payload_json,'$.value.description'),
                             json_extract(kr.payload_json,'$.value.claim_text'),'')
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state='active' AND ko.kind IN ('concept','topic')
               AND json_extract(kr.payload_json,'$.value.name') = ?1",
        )?;
        let objects = detail.query_map([&name], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut prompt = format!("名称：{name}（共 {count} 个对象）\n\n");
        let mut allowed_ids = Vec::new();
        for object in objects {
            let (knowledge_id, kind, description) = object?;
            prompt.push_str(&format!(
                "- id={knowledge_id} kind={kind} 描述={}\n",
                description.chars().take(200).collect::<String>()
            ));
            allowed_ids.push(knowledge_id);
        }
        items.push(WorkItem {
            label: format!("duplicates:{name}"),
            prompt,
            allowed_ids,
            allowed_evidence: Vec::new(),
            target_knowledge_id: None,
        });
    }
    Ok(items)
}

// ---------------------------------------------------------------------------
// Proposal construction
// ---------------------------------------------------------------------------

/// What a single model call produced, split by whether the gate accepted it.
///
/// Counting raw submissions overstated output: a proposal whose fingerprint
/// already existed, or one the quality gate rejected, was reported as created and
/// then never published, which read as a silent failure.
#[derive(Debug, Clone, Copy, Default)]
struct ProposalOutcome {
    accepted: u32,
    rejected: u32,
    duplicates: u32,
}

impl ProposalOutcome {
    fn from_batch(outcome: &crate::workshop::ProposalBatchOutcome) -> Self {
        let accepted = outcome
            .items
            .iter()
            .filter(|record| record.status == crate::workshop::ProposalStatus::Proposed)
            .count() as u32;
        let rejected = outcome.items.len() as u32 - accepted;
        Self {
            accepted,
            rejected,
            duplicates: outcome.duplicates as u32,
        }
    }

    fn created(&self) -> u32 {
        self.accepted
    }
}

/// Parse the model's JSON and turn it into proposals.
///
/// Everything the model claims is validated against the ids the engine actually
/// supplied: a fabricated id is dropped here rather than becoming a proposal that
/// fails review an hour later.
fn record_proposal(
    store: &mut Store,
    task: AgentTask,
    model: &str,
    item: &WorkItem,
    output: &str,
) -> Result<ProposalOutcome> {
    let json = extract_json(output)?;
    match task {
        AgentTask::Relations => {
            let relations = json
                .get("relations")
                .and_then(|value| value.as_array())
                .cloned()
                .unwrap_or_default();
            let mut proposals = Vec::new();
            for relation in relations {
                let Some(subject) = relation.get("subject_id").and_then(|value| value.as_str())
                else {
                    continue;
                };
                let Some(object) = relation.get("object_id").and_then(|value| value.as_str())
                else {
                    continue;
                };
                let Some(predicate) = relation.get("predicate").and_then(|value| value.as_str())
                else {
                    continue;
                };
                if !item.allowed_ids.iter().any(|id| id == subject)
                    || !item.allowed_ids.iter().any(|id| id == object)
                {
                    continue;
                }
                if crate::relation::validate_predicate_for_proposal(predicate).is_err() {
                    continue;
                }
                let evidence: Vec<String> = relation
                    .get("evidence_ids")
                    .and_then(|value| value.as_array())
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(|value| value.as_str())
                            .filter(|value| item.allowed_evidence.iter().any(|id| id == value))
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if evidence.is_empty() {
                    continue;
                }
                let Ok(subject_id) = gswiki_domain::KnowledgeId::from_value(subject.to_owned())
                else {
                    continue;
                };
                let Ok(object_id) = gswiki_domain::KnowledgeId::from_value(object.to_owned())
                else {
                    continue;
                };
                let Ok(evidence_ids) = evidence
                    .into_iter()
                    .map(gswiki_domain::EvidenceId::from_value)
                    .collect::<std::result::Result<Vec<_>, _>>()
                else {
                    continue;
                };
                proposals.push(crate::workshop::RelationProposal {
                    subject_id,
                    object_id,
                    predicate_id: predicate.to_ascii_uppercase(),
                    rationale: relation
                        .get("rationale")
                        .and_then(|value| value.as_str())
                        .unwrap_or("model-proposed relation")
                        .chars()
                        .take(400)
                        .collect(),
                    confidence: relation
                        .get("confidence")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.5)
                        .clamp(0.0, 1.0),
                    evidence_ids,
                });
            }
            if proposals.is_empty() {
                return Ok(ProposalOutcome::default());
            }
            let mut service = crate::workshop::WorkshopService::new(store);
            let outcome = service.propose(crate::workshop::ProposalBatchInput {
                model: model.to_owned(),
                actor: "agent".into(),
                relations: proposals,
                cleaning: Vec::new(),
                summaries: Vec::new(),
            })?;
            Ok(ProposalOutcome::from_batch(&outcome))
        }
        AgentTask::Summaries => {
            // [修改内容→影响范围→验证方式] Use the engine-selected target
            // knowledge_id and its linked allowed_evidence directly (never the
            // model's invented evidence ids) so validate_summary's target,
            // revision and evidence-link gates pass; covered by the self-clear test.
            let Some(summary) = json.get("summary").and_then(|value| value.as_str()) else {
                return Ok(ProposalOutcome::default());
            };
            let summary = summary.trim();
            if summary.chars().count() < 8 {
                return Ok(ProposalOutcome::default());
            }
            let Some(target) = item.target_knowledge_id.as_deref() else {
                return Ok(ProposalOutcome::default());
            };
            let Ok(knowledge_id) = gswiki_domain::KnowledgeId::from_value(target.to_owned()) else {
                return Ok(ProposalOutcome::default());
            };
            let Some(revision_id) = head_revision(store, target)? else {
                return Ok(ProposalOutcome::default());
            };
            let evidence_ids: Vec<gswiki_domain::EvidenceId> = item
                .allowed_evidence
                .iter()
                .take(20)
                .filter_map(|id| gswiki_domain::EvidenceId::from_value(id.clone()).ok())
                .collect();
            if evidence_ids.is_empty() {
                return Ok(ProposalOutcome::default());
            }
            let mut service = crate::workshop::WorkshopService::new(store);
            let outcome = service.propose(crate::workshop::ProposalBatchInput {
                model: model.to_owned(),
                actor: "agent".into(),
                relations: Vec::new(),
                cleaning: Vec::new(),
                summaries: vec![crate::workshop::SummaryProposal {
                    knowledge_id,
                    expected_revision: revision_id,
                    summary: summary.chars().take(500).collect(),
                    rationale: "agent-generated summary from linked object evidence".into(),
                    confidence: 0.6,
                    evidence_ids,
                }],
            })?;
            Ok(ProposalOutcome::from_batch(&outcome))
        }
        AgentTask::Duplicates => {
            let same = json
                .get("same")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            if !same || item.allowed_ids.len() < 2 {
                return Ok(ProposalOutcome::default());
            }
            let reason = json
                .get("reason")
                .and_then(|value| value.as_str())
                .unwrap_or("same-name objects judged identical")
                .to_owned();
            let Ok(survivor) = gswiki_domain::KnowledgeId::from_value(item.allowed_ids[0].clone())
            else {
                return Ok(ProposalOutcome::default());
            };
            let Some(merged) = item.allowed_ids[1..]
                .iter()
                .find_map(|id| gswiki_domain::KnowledgeId::from_value(id.clone()).ok())
            else {
                return Ok(ProposalOutcome::default());
            };
            let Some(merged_revision) = head_revision(store, merged.as_str())? else {
                return Ok(ProposalOutcome::default());
            };
            let Some(evidence_id) = first_evidence_for(store, survivor.as_str())? else {
                return Ok(ProposalOutcome::default());
            };
            let mut service = crate::workshop::WorkshopService::new(store);
            let outcome = service.propose(crate::workshop::ProposalBatchInput {
                model: model.to_owned(),
                actor: "agent".into(),
                relations: Vec::new(),
                cleaning: vec![crate::workshop::CleaningProposal {
                    action: crate::workshop::CleaningAction::Merge {
                        survivor: survivor.clone(),
                        merged,
                        expected_revision: merged_revision,
                    },
                    rationale: reason,
                    confidence: 0.55,
                    evidence_ids: vec![evidence_id],
                }],
                summaries: Vec::new(),
            })?;
            Ok(ProposalOutcome::from_batch(&outcome))
        }
    }
}

fn head_revision(store: &Store, knowledge_id: &str) -> Result<Option<gswiki_domain::RevisionId>> {
    let revision: Option<String> = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [knowledge_id],
            |row| row.get(0),
        )
        .ok();
    match revision {
        Some(value) => Ok(Some(
            gswiki_domain::RevisionId::from_value(value).map_err(EngineError::InvalidData)?,
        )),
        None => Ok(None),
    }
}

fn first_evidence_for(
    store: &Store,
    knowledge_id: &str,
) -> Result<Option<gswiki_domain::EvidenceId>> {
    let evidence: Option<String> = store
        .connection()
        .query_row(
            "SELECT evidence_id FROM canonical_evidence_link WHERE subject_id=?1 LIMIT 1",
            [knowledge_id],
            |row| row.get(0),
        )
        .ok();
    match evidence {
        Some(value) => Ok(Some(
            gswiki_domain::EvidenceId::from_value(value).map_err(EngineError::InvalidData)?,
        )),
        None => Ok(None),
    }
}

/// Extract a JSON object from model output, tolerating a code fence.
fn extract_json(output: &str) -> Result<serde_json::Value> {
    let trimmed = output.trim();
    let cleaned = trimmed
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    serde_json::from_str(cleaned).map_err(|error| {
        EngineError::InvalidData(format!("model output was not valid JSON: {error}"))
    })
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------

pub fn runs(store: &Store, limit: u32) -> Result<Vec<serde_json::Value>> {
    let mut statement = store.connection().prepare(
        "SELECT run_id, task, state, calls_used, tokens_used, proposals_created,
                proposals_rejected, error, started_at, finished_at
         FROM canonical_agent_run ORDER BY started_at DESC LIMIT ?1",
    )?;
    let rows = statement.query_map([limit.min(200) as i64], |row| {
        Ok(serde_json::json!({
            "run_id": row.get::<_, String>(0)?,
            "task": row.get::<_, String>(1)?,
            "state": row.get::<_, String>(2)?,
            "calls": row.get::<_, i64>(3)?,
            "tokens": row.get::<_, i64>(4)?,
            "proposals_created": row.get::<_, i64>(5)?,
            "proposals_rejected": row.get::<_, i64>(6)?,
            "error": row.get::<_, Option<String>>(7)?,
            "started_at": row.get::<_, String>(8)?,
            "finished_at": row.get::<_, Option<String>>(9)?
        }))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

pub fn run_detail(store: &Store, run_id: &str) -> Result<serde_json::Value> {
    let record = store
        .connection()
        .query_row(
            "SELECT run_id, task, state, budget_calls, budget_tokens, calls_used,
                    tokens_used, proposals_created, proposals_rejected, error,
                    started_at, finished_at
             FROM canonical_agent_run WHERE run_id=?1",
            [run_id],
            |row| {
                Ok(serde_json::json!({
                    "run_id": row.get::<_, String>(0)?,
                    "task": row.get::<_, String>(1)?,
                    "state": row.get::<_, String>(2)?,
                    "budget_calls": row.get::<_, i64>(3)?,
                    "budget_tokens": row.get::<_, i64>(4)?,
                    "calls": row.get::<_, i64>(5)?,
                    "tokens": row.get::<_, i64>(6)?,
                    "proposals_created": row.get::<_, i64>(7)?,
                    "proposals_rejected": row.get::<_, i64>(8)?,
                    "error": row.get::<_, Option<String>>(9)?,
                    "started_at": row.get::<_, String>(10)?,
                    "finished_at": row.get::<_, Option<String>>(11)?
                }))
            },
        )
        .map_err(|_| EngineError::NotFound(format!("agent run {run_id}")))?;
    let mut statement = store.connection().prepare(
        "SELECT seq, kind, tokens_used, output_digest, error, created_at
         FROM canonical_agent_step WHERE run_id=?1 ORDER BY seq",
    )?;
    let rows = statement.query_map([run_id], |row| {
        Ok(serde_json::json!({
            "seq": row.get::<_, i64>(0)?,
            "kind": row.get::<_, String>(1)?,
            "tokens": row.get::<_, i64>(2)?,
            "output_digest": row.get::<_, Option<String>>(3)?,
            "error": row.get::<_, Option<String>>(4)?,
            "created_at": row.get::<_, String>(5)?
        }))
    })?;
    let steps: Vec<serde_json::Value> = rows.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(serde_json::json!({"run": record, "steps": steps}))
}

/// Mark runs abandoned by a crash so they are not mistaken for in-flight work.
pub fn recover_interrupted(store: &Store) -> Result<u64> {
    let updated = store.connection().execute(
        "UPDATE canonical_agent_run SET state='failed', error='interrupted by restart',
                finished_at=?1
         WHERE state='running'",
        [chrono::Utc::now().to_rfc3339()],
    )?;
    Ok(updated as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoChat;

    impl Chat for NoChat {
        fn complete(&self, _messages: &[ChatMessage], _max_tokens: u32) -> Result<String> {
            panic!("an empty task list must not call the model")
        }

        fn model(&self) -> &str {
            "no-chat"
        }
    }

    struct RelationChat {
        subject: String,
        object: String,
        evidence: String,
    }

    impl Chat for RelationChat {
        fn complete(&self, _messages: &[ChatMessage], _max_tokens: u32) -> Result<String> {
            Ok(serde_json::json!({
                "relations": [{
                    "subject_id": self.subject,
                    "object_id": self.object,
                    "predicate": "PROJECTS_TO",
                    "rationale": "The linked evidence explicitly supports this relation",
                    "confidence": 0.99,
                    "evidence_ids": [self.evidence],
                }]
            })
            .to_string())
        }

        fn model(&self) -> &str {
            "agent-publish-test"
        }
    }

    #[test]
    fn task_parsing_is_case_insensitive() {
        assert_eq!(AgentTask::parse("Relations").unwrap(), AgentTask::Relations);
        assert!(AgentTask::parse("nonsense").is_err());
    }

    #[test]
    fn json_extraction_tolerates_code_fence() {
        let value = extract_json("```json\n{\"relations\":[]}\n```").unwrap();
        assert!(value.get("relations").is_some());
    }

    #[test]
    fn invalid_json_is_rejected() {
        assert!(extract_json("I think these are related.").is_err());
    }

    #[test]
    fn token_estimate_scales_with_length() {
        assert!(tokens_for("short", 0) < tokens_for(&"x".repeat(1_000), 0));
    }

    #[test]
    fn publish_policy_is_dry_run_by_default() {
        assert!(!PublishPolicy::default().publish);
    }

    #[test]
    fn optional_publish_policy_defaults_to_dry_run() {
        assert!(!PublishPolicy::from_options(None, None).publish);
    }

    #[test]
    fn optional_publish_policy_accepts_explicit_opt_in() {
        assert!(PublishPolicy::from_options(Some(true), None).publish);
    }

    #[test]
    fn optional_publish_policy_honours_explicit_false() {
        assert!(!PublishPolicy::from_options(Some(false), None).publish);
    }

    #[test]
    fn explicit_publish_requires_a_reviewer_before_work_starts() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();

        for policy in [
            PublishPolicy::from_options(Some(true), None),
            PublishPolicy::from_options(Some(true), None).with_reviewer("  "),
        ] {
            let error =
                organize(&mut store, &NoChat, &[], TaskBudget::default(), 5, policy).unwrap_err();
            assert!(error.to_string().contains("reviewer"), "{error}");
        }
    }

    #[test]
    fn dry_run_does_not_require_a_reviewer() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();

        let summary = organize(
            &mut store,
            &NoChat,
            &[],
            TaskBudget::default(),
            5,
            PublishPolicy::from_options(None, None),
        )
        .unwrap();

        assert!(!summary.publishing);
    }

    #[test]
    fn explicit_publish_accepts_a_named_reviewer() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let policy = PublishPolicy::from_options(Some(true), None).with_reviewer("cli:local");

        let summary = organize(&mut store, &NoChat, &[], TaskBudget::default(), 5, policy).unwrap();

        assert!(summary.publishing);
    }

    fn seed_concept(
        store: &mut Store,
        name: &str,
        summary: &str,
        with_evidence: bool,
    ) -> gswiki_domain::KnowledgeId {
        use gswiki_domain::{
            CanonicalPayload, EvidenceId, KnowledgeId, SourceId, SourceRevisionId,
        };
        let id = KnowledgeId::new();
        let revision = crate::CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: summary.into(),
                },
                None,
                crate::CommandControl::new(
                    "fixture",
                    id.as_str(),
                    &format!("seed-concept-{}", id.as_str()),
                ),
            )
            .unwrap()
            .head_revisions[0]
            .revision_id
            .clone();
        if with_evidence {
            let evidence = EvidenceId::new();
            let source = SourceId::new();
            let source_revision = SourceRevisionId::new();
            let evidence_service = crate::EvidenceService::new(store);
            evidence_service
                .register_source(&source, "test", &format!("src-{}", id.as_str()))
                .unwrap();
            evidence_service
                .register_source_revision(
                    &source_revision,
                    &source,
                    Some("1"),
                    "hash",
                    "2026-01-01T00:00:00Z",
                )
                .unwrap();
            evidence_service
                .register_evidence(&crate::RegisterEvidenceInput {
                    evidence_id: &evidence,
                    source_revision_id: &source_revision,
                    locator: "paragraph 1",
                    excerpt: "Object evidence excerpt describing the concept in detail",
                    content_hash: "excerpt-hash",
                    subject_id: &id,
                    subject_revision: &revision,
                    effect: "supports",
                })
                .unwrap();
        }
        id
    }

    #[test]
    fn summary_candidates_self_clear_and_have_linked_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let c1 = seed_concept(&mut store, "概念甲", "", true);
        let c2 = seed_concept(&mut store, "概念乙", "", true);
        let c3 = seed_concept(&mut store, "概念丙", "已有的摘要内容不需要再补写", true);
        let c4 = seed_concept(&mut store, "概念丁无证据", "", false);

        let items = prepare_summary_items(&mut store, 10).unwrap();
        assert_eq!(items.len(), 2, "only c1 and c2 qualify, got {items:?}");
        let mut target_ids: Vec<&str> = items
            .iter()
            .map(|item| item.allowed_ids[0].as_str())
            .collect();
        target_ids.sort_unstable();
        let mut expected = [c1.as_str().to_owned(), c2.as_str().to_owned()];
        expected.sort_unstable();
        assert_eq!(target_ids, expected);
        assert!(items.iter().all(|item| !item.allowed_evidence.is_empty()));
        assert!(items
            .iter()
            .all(|item| !item.allowed_ids.contains(&c3.as_str().to_owned())
                && !item.allowed_ids.contains(&c4.as_str().to_owned())));

        // Generate a proposal for the first item via the real record_proposal path.
        let first_target = target_ids[0].to_owned();
        let item = items
            .iter()
            .find(|item| item.allowed_ids[0] == first_target)
            .unwrap();
        let summary_text = "这是为概念甲撰写的中文摘要，覆盖定义、边界条件与主要用途。";
        let outcome = record_proposal(
            &mut store,
            AgentTask::Summaries,
            "test-model",
            item,
            &serde_json::json!({"summary": summary_text}).to_string(),
        )
        .unwrap();
        assert_eq!(
            outcome.accepted, 1,
            "summary must pass quality gate: {outcome:?}"
        );

        // Cooldown: a recent proposed summary proposal excludes the same target,
        // while the untouched candidate is still selected.
        let during_cooldown = prepare_summary_items(&mut store, 10).unwrap();
        assert_eq!(during_cooldown.len(), 1, "proposed target must cool down");
        assert_ne!(during_cooldown[0].allowed_ids[0], first_target);

        // Apply with a reviewer different from author 'agent'.
        let proposal = crate::WorkshopService::new(&mut store)
            .list(
                Some(crate::ProposalStatus::Proposed),
                Some(crate::WorkshopKind::Summary),
                10,
            )
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let applied = crate::WorkshopService::new(&mut store)
            .apply_reviewed(&proposal.proposal_id, true, "human-reviewer")
            .unwrap();
        assert_eq!(applied.status, crate::ProposalStatus::Applied);

        // Age out BOTH cooldown records (>7 days) so only self-clearing (non-empty
        // canonical summary) can keep the applied object out of the next batch.
        let old = (chrono::Utc::now() - chrono::Duration::days(8)).to_rfc3339();
        store
            .connection()
            .execute(
                "UPDATE canonical_workshop_proposal SET created_at=?1",
                [&old],
            )
            .unwrap();
        let after_apply = prepare_summary_items(&mut store, 10).unwrap();
        assert_eq!(
            after_apply.len(),
            1,
            "applied target self-clears via summary field"
        );
        assert_ne!(after_apply[0].allowed_ids[0], first_target);
    }

    #[test]
    fn relation_seed_queries_rotate_across_runs() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        for name in ["种子甲", "种子乙", "种子丙", "种子丁", "种子戊", "种子己"] {
            seed_concept(&mut store, name, "已有摘要", false);
        }
        let sorted_seeds: Vec<String> = {
            let mut stmt = store
                .connection()
                .prepare(
                    "SELECT json_extract(kr.payload_json,'$.value.name')
                     FROM knowledge_object ko
                     JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                     WHERE ko.state='active' AND ko.kind='concept'
                     ORDER BY ko.knowledge_id",
                )
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<std::result::Result<Vec<String>, _>>()
                .unwrap()
        };
        assert_eq!(sorted_seeds.len(), 6);

        // Mirror run(): insert the current canonical_agent_run row BEFORE prepare.
        let run_page = |limit: usize| -> Vec<String> {
            let run_id = format!("run_fixture_{}", uuid_simple());
            store
                .connection()
                .execute(
                    "INSERT INTO canonical_agent_run(
                        run_id, task, state, budget_calls, budget_tokens, calls_used,
                        tokens_used, proposals_created, proposals_rejected, started_at
                     ) VALUES (?1,'relations','running',40,400000,0,0,0,0,?2)",
                    rusqlite::params![run_id, chrono::Utc::now().to_rfc3339()],
                )
                .unwrap();
            relation_seed_queries(&store, limit).unwrap()
        };

        let page1 = run_page(4);
        let page2 = run_page(4);
        assert_ne!(page1, page2, "second run must not repeat the first page");
        assert_eq!(page1, sorted_seeds[0..4].to_vec());
        // Pool has 6 items; page 2 starts at index 4 and wraps around to 0,1.
        assert_eq!(
            page2,
            vec![
                sorted_seeds[4].clone(),
                sorted_seeds[5].clone(),
                sorted_seeds[0].clone(),
                sorted_seeds[1].clone(),
            ]
        );
        // Walk further until wrap-around cycle returns to page 1 (offsets 2, 0).
        let page3 = run_page(4);
        let page4 = run_page(4);
        assert_eq!(page3, sorted_seeds[2..6].to_vec());
        assert_eq!(
            page4, page1,
            "after one full rotation cycle seeds return to page 1"
        );
    }

    fn uuid_simple() -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(
            format!("{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)).as_bytes(),
        ))[..16]
            .to_owned()
    }

    #[test]
    fn automatic_publish_applies_a_new_bound_agent_proposal() {
        use gswiki_domain::{
            CanonicalPayload, ContentHash, EvidenceId, KnowledgeId, SourceId, SourceRevisionId,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let next_visible_id = || loop {
            let id = KnowledgeId::new();
            let hash = ContentHash::from_bytes(id.as_str().as_bytes());
            let hex = hash.as_str().strip_prefix("sha256:").unwrap();
            let bucket = u8::from_str_radix(&hex[..2], 16).unwrap() % 100;
            if bucket < 85 {
                return id;
            }
        };
        let subject = next_visible_id();
        let object = next_visible_id();
        let revision = crate::CanonicalEngine::new(&mut store)
            .publish(
                subject.clone(),
                CanonicalPayload::Concept {
                    name: "Agent Publish Shared Concept".into(),
                    aliases: vec![],
                    summary: "Shared evidence supports an automatic publish relation".into(),
                },
                None,
                crate::CommandControl::new("fixture", "subject", "agent-publish-subject"),
            )
            .unwrap()
            .head_revisions[0]
            .revision_id
            .clone();
        crate::CanonicalEngine::new(&mut store)
            .publish(
                object.clone(),
                CanonicalPayload::Concept {
                    name: "Agent Publish Shared Concept".into(),
                    aliases: vec![],
                    summary: "Shared evidence supports an automatic publish relation".into(),
                },
                None,
                crate::CommandControl::new("fixture", "object", "agent-publish-object"),
            )
            .unwrap();
        let evidence = EvidenceId::new();
        let source = SourceId::new();
        let source_revision = SourceRevisionId::new();
        let evidence_service = crate::EvidenceService::new(&store);
        evidence_service
            .register_source(&source, "test", "agent-publish-source")
            .unwrap();
        evidence_service
            .register_source_revision(
                &source_revision,
                &source,
                Some("1"),
                "hash",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        evidence_service
            .register_evidence(&crate::RegisterEvidenceInput {
                evidence_id: &evidence,
                source_revision_id: &source_revision,
                locator: "paragraph 1",
                excerpt: "The shared concept explicitly projects to its counterpart",
                content_hash: "excerpt-hash",
                subject_id: &subject,
                subject_revision: &revision,
                effect: "supports",
            })
            .unwrap();
        crate::SearchService::new(&mut store)
            .ensure_index()
            .unwrap();
        let chat = RelationChat {
            subject: subject.as_str().to_owned(),
            object: object.as_str().to_owned(),
            evidence: evidence.as_str().to_owned(),
        };

        let summary = organize(
            &mut store,
            &chat,
            &[AgentTask::Relations],
            TaskBudget {
                max_calls: 1,
                ..TaskBudget::default()
            },
            1,
            PublishPolicy::from_options(Some(true), None).with_reviewer("remote:reviewer"),
        )
        .unwrap();

        assert_eq!(summary.runs[0].proposals_created, 1, "{summary:?}");
        assert_eq!(summary.published, 1, "{summary:?}");
        assert_eq!(summary.items[0].outcome, "applied");
        let proposal = crate::WorkshopService::new(&mut store)
            .get(&summary.items[0].proposal_id)
            .unwrap();
        assert_eq!(proposal.status, crate::ProposalStatus::Applied);
        let actor: String = store
            .connection()
            .query_row(
                "SELECT actor FROM cleaning_changeset WHERE idempotency_key=?1",
                [format!("workshop:{}", proposal.proposal_id)],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(actor, "remote:reviewer");
    }
}

// ---------------------------------------------------------------------------
// Organise and publish
// ---------------------------------------------------------------------------

/// Policy controlling what an organise run may publish without a second review.
///
/// The default is dry-run. Publishing requires an explicit `publish=true`; what
/// the run may then do is still bounded by the quality gate — a proposal that
/// failed validation is never published — and by this policy, which keeps
/// destructive operations off unless explicitly allowed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishPolicy {
    /// Opt in to applying proposals instead of leaving them for review.
    pub publish: bool,
    /// Allow merge and prune. Off by default: a wrong merge loses the
    /// distinction between two concepts and there is no undo beyond a changeset.
    pub allow_destructive: bool,
    /// Minimum quality-gate score required to publish.
    pub min_score: f64,
    /// Authenticated identity recorded as the changeset actor. Publishing fails
    /// closed when this is absent; dry-run policies do not need it.
    #[serde(default)]
    pub reviewer: Option<String>,
}

impl Default for PublishPolicy {
    fn default() -> Self {
        Self {
            // [修改内容→影响范围→验证方式] Default organise runs to dry-run;
            // explicit publishers are unchanged, covered by the policy unit test.
            publish: false,
            allow_destructive: false,
            min_score: 0.8,
            reviewer: None,
        }
    }
}

impl PublishPolicy {
    /// [修改内容→影响范围→验证方式] Build entry-point policy with dry-run as
    /// the default; only Some(true) opts in, covered by all three option tests.
    pub fn from_options(publish: Option<bool>, allow_destructive: Option<bool>) -> Self {
        Self {
            publish: publish.unwrap_or(false),
            allow_destructive: allow_destructive.unwrap_or(false),
            ..Self::default()
        }
    }

    pub fn with_reviewer(mut self, reviewer: impl Into<String>) -> Self {
        self.reviewer = Some(reviewer.into());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishedItem {
    pub proposal_id: String,
    pub kind: String,
    /// `applied`, or the reason it was left alone.
    pub outcome: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrganizeSummary {
    pub runs: Vec<RunSummary>,
    pub publishing: bool,
    pub published: u32,
    pub skipped: u32,
    pub items: Vec<PublishedItem>,
    pub elapsed_ms: u64,
}

/// Run the selected tasks, then publish accepted proposals only when `publish=true`.
///
/// A single call does the whole loop because the point of the feature is that a
/// person asked for it once. Everything it publishes is recorded, and anything
/// that fails a rule is reported with the reason rather than dropped.
pub fn organize(
    store: &mut Store,
    chat: &dyn Chat,
    tasks: &[AgentTask],
    budget: TaskBudget,
    limit: u32,
    policy: PublishPolicy,
) -> Result<OrganizeSummary> {
    let reviewer = match (policy.publish, policy.reviewer.as_deref().map(str::trim)) {
        (true, Some(reviewer)) if !reviewer.is_empty() => Some(reviewer),
        (true, _) => {
            return Err(EngineError::InvalidData(
                "explicit publish requires a non-empty reviewer".into(),
            ))
        }
        _ => None,
    };
    let started = Instant::now();
    let mut runs = Vec::new();
    for task in tasks {
        runs.push(run(store, chat, *task, budget, limit)?);
    }

    let mut items = Vec::new();
    let mut published = 0_u32;
    let mut skipped = 0_u32;
    if let Some(reviewer) = reviewer {
        // Only proposals produced by this run are eligible: publishing older
        // pending proposals would exceed what the operator just asked for.
        let run_ids: Vec<&str> = runs.iter().map(|run| run.run_id.as_str()).collect();
        let candidates = proposals_from_runs(store, &run_ids)?;
        for candidate in candidates {
            let Candidate {
                proposal_id,
                kind,
                score,
            } = candidate;
            let destructive = matches!(kind.as_str(), "merge" | "prune");
            if destructive && !policy.allow_destructive {
                skipped += 1;
                items.push(PublishedItem {
                    proposal_id,
                    kind,
                    outcome: "skipped: destructive operations need allow_destructive".into(),
                    score,
                });
                continue;
            }
            if score < policy.min_score {
                skipped += 1;
                items.push(PublishedItem {
                    proposal_id,
                    kind,
                    outcome: format!("skipped: score {score:.3} below {}", policy.min_score),
                    score,
                });
                continue;
            }
            let mut service = crate::workshop::WorkshopService::new(store);
            match service.apply_reviewed(&proposal_id, true, reviewer) {
                Ok(_) => {
                    published += 1;
                    items.push(PublishedItem {
                        proposal_id,
                        kind,
                        outcome: "applied".into(),
                        score,
                    });
                }
                Err(error) => {
                    skipped += 1;
                    items.push(PublishedItem {
                        proposal_id,
                        kind,
                        outcome: format!("apply failed: {error}"),
                        score,
                    });
                }
            }
        }
    }

    Ok(OrganizeSummary {
        runs,
        publishing: policy.publish,
        published,
        skipped,
        items,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Proposals created by the given runs (via their model/actor marker), still in
/// `proposed` state, with their quality score.
struct Candidate {
    proposal_id: String,
    kind: String,
    score: f64,
}

fn proposals_from_runs(store: &Store, run_ids: &[&str]) -> Result<Vec<Candidate>> {
    let mut out = Vec::new();
    if run_ids.is_empty() {
        return Ok(out);
    }
    // Agent proposals carry actor='agent'; correlate by creation window of the run
    // because proposals do not store a run id.
    let placeholders = vec!["?"; run_ids.len()].join(",");
    let sql = format!(
        "SELECT p.proposal_id, p.kind,
                COALESCE(json_extract(p.validation_json,'$.quality.score'), 0.0)
         FROM canonical_workshop_proposal p
         WHERE p.actor = 'agent' AND p.status = 'proposed'
           AND p.created_at >= (SELECT MIN(started_at) FROM canonical_agent_run
                                WHERE run_id IN ({placeholders}))
         ORDER BY p.created_at"
    );
    let mut statement = store.connection().prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(run_ids.iter()), |row| {
        Ok(Candidate {
            proposal_id: row.get(0)?,
            kind: row.get(1)?,
            score: row.get(2)?,
        })
    })?;
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}
