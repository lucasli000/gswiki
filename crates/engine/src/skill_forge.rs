//! M4 procedural skill forge: draft registration, holdout sandbox replay, shadow compare, explicit promotion, guarded invoke.
//! Public signatures FIXED by lead for parallel implementation (takes root: &Path so callers never hold global writer lock across sandbox runs).
//!
//! [修改内容→影响范围→验证方式]
//! 实现 Procedure 草稿注册（AST 审计 + ArtifactStore 存码）、holdout/edge gate 回放、shadow 对比、显式审批 promote 与受守卫 invoke。
//! 所有函数自带 `Store::open(root)` 短事务，沙箱执行期间绝不持有事务或写锁；由本模块 `#[cfg(test)]` 真实沙箱测试覆盖。
use crate::canonical::{CanonicalEngine, CommandControl};
use crate::dependencies::list_stale_knowledge_ids;
use crate::sandbox::{audit_python_source, run_python_sandbox, SandboxLimits};
use crate::{EngineError, Result, Store};
use chrono::{SecondsFormat, Utc};
use gswiki_domain::{
    ArtifactRef, CanonicalPayload, KnowledgeId, OriginTrust, ProcedureMode, ProcedurePayload,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Instant;

const ARTIFACT_REF_PREFIX: &str = "artifact-json:";
const NUMERIC_EPS: f64 = 1e-9;

// replay/shadow/invoke 给 5s 墙钟与 CPU 预算，避免高负载机器冷启动误判超时（run_python_sandbox 自身超时精度由 sandbox 测试单独覆盖）。
fn forge_limits() -> SandboxLimits {
    SandboxLimits {
        timeout_ms: 5_000,
        cpu_secs: 5,
        ..SandboxLimits::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillCaseKind {
    Train,
    Holdout,
    Edge,
}
impl SkillCaseKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Train => "train",
            Self::Holdout => "holdout",
            Self::Edge => "edge",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcedureSummary {
    pub procedure_id: String,
    pub revision_id: String,
    pub title: String,
    pub state: String,
    pub pass_count: i64,
    pub fail_count: i64,
    pub shadow_match: i64,
    pub shadow_total: i64,
    pub param_schema: Value,
    pub code_hash: String,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayReport {
    pub procedure_id: String,
    pub state: String,
    pub total_cases: usize,
    pub passed_cases: usize,
    pub results: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvokeResult {
    pub ok: bool,
    pub procedure_id: String,
    pub state: String,
    pub output: Value,
    pub fallback_to_slow_path: bool,
    pub error: Option<String>,
    pub duration_ms: u64,
}

pub fn register_draft(
    root: &Path,
    title: &str,
    trigger_signals: &[String],
    code_python: &str,
    param_schema: &Value,
    cases: &[(SkillCaseKind, Value, Option<Value>)],
    origin_trust: OriginTrust,
) -> Result<ProcedureSummary> {
    audit_python_source(code_python)
        .map_err(|e| EngineError::InvalidData(format!("python audit rejected draft: {e}")))?;
    if title.trim().is_empty() {
        return Err(EngineError::InvalidData(
            "procedure title is required".into(),
        ));
    }
    if !param_schema.is_object() {
        return Err(EngineError::InvalidData(
            "executable procedure param_schema must be an object".into(),
        ));
    }

    let mut store = Store::open(root)?;
    let artifact_ref = store
        .artifact_store()?
        .put(code_python.as_bytes(), "text/x-python")?;
    let code_hash = sha256_hex(code_python.as_bytes());
    let verifier_ref = format!(
        "{ARTIFACT_REF_PREFIX}{}",
        serde_json::to_string(&artifact_ref)?
    );

    let payload = ProcedurePayload {
        title: title.to_string(),
        trigger_signals: trigger_signals.to_vec(),
        preconditions: Vec::new(),
        mode: ProcedureMode::Executable,
        steps: Vec::new(),
        param_schema: param_schema.clone(),
        divergence_rules: Vec::new(),
        verifier_ref: Some(verifier_ref),
        valid_env_hash: None,
    };
    payload.validate().map_err(EngineError::InvalidData)?;

    let kid = KnowledgeId::new();
    let idempotency = format!("skill-forge-register-{}", uuid::Uuid::new_v4().simple());
    let receipt = {
        let mut engine = CanonicalEngine::new(&mut store);
        engine.publish_with_trust(
            kid.clone(),
            CanonicalPayload::Procedure(payload),
            None,
            CommandControl::new(
                "skill_forge",
                "register executable procedure draft",
                &idempotency,
            ),
            origin_trust,
        )?
    };
    let revision_id = receipt
        .head_revisions
        .first()
        .map(|r| r.revision_id.as_str().to_string())
        .ok_or_else(|| EngineError::InvalidState("publish returned no head revision".into()))?;

    let now = now_ts();
    {
        let tx = store.connection().unchecked_transaction()?;
        tx.execute(
            "INSERT INTO procedure_states(
                procedure_id, revision_id, state, pass_count, fail_count, shadow_match,
                shadow_total, code_hash, last_error, created_at, updated_at
             ) VALUES (?1, ?2, 'draft', 0, 0, 0, 0, ?3, NULL, ?4, ?4)",
            params![kid.as_str(), revision_id, code_hash, now],
        )?;
        for (kind, input, expected) in cases {
            let case_id = format!("pc_{}", uuid::Uuid::new_v4().simple());
            let input_json = serde_json::to_string(input)?;
            let expected_json = expected.as_ref().map(serde_json::to_string).transpose()?;
            tx.execute(
                "INSERT INTO procedure_cases(
                    case_id, procedure_id, kind, input_json, expected_json, active, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                params![
                    case_id,
                    kid.as_str(),
                    kind.as_str(),
                    input_json,
                    expected_json,
                    now
                ],
            )?;
        }
        tx.commit()?;
    }

    load_head_summary(&store, kid.as_str())?
        .ok_or_else(|| EngineError::InvalidState("registered draft summary missing".into()))
}

pub fn add_case(
    root: &Path,
    procedure_id: &str,
    kind: SkillCaseKind,
    input: &Value,
    expected: Option<&Value>,
) -> Result<String> {
    let store = Store::open(root)?;
    let info = query_head_info(&store, procedure_id)?.ok_or_else(|| {
        EngineError::NotFound(format!("active procedure not found: {procedure_id}"))
    })?;
    let case_id = format!("pc_{}", uuid::Uuid::new_v4().simple());
    let now = now_ts();
    {
        let tx = store.connection().unchecked_transaction()?;
        tx.execute(
            "INSERT INTO procedure_cases(
                case_id, procedure_id, kind, input_json, expected_json, active, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
            params![
                case_id,
                procedure_id,
                kind.as_str(),
                serde_json::to_string(input)?,
                expected.map(serde_json::to_string).transpose()?,
                now
            ],
        )?;
        if let Some(ps) = info.ps.as_ref() {
            if ps.state == "sandbox_passed" || ps.state == "shadow" {
                tx.execute(
                    "UPDATE procedure_states SET state = 'draft', updated_at = ?1
                     WHERE procedure_id = ?2 AND revision_id = ?3",
                    params![now, procedure_id, info.head_revision],
                )?;
            }
        }
        tx.commit()?;
    }
    Ok(case_id)
}

pub fn list_procedures(root: &Path) -> Result<Vec<ProcedureSummary>> {
    let store = Store::open(root)?;
    let mut stmt = store.connection().prepare(
        "SELECT ps.procedure_id, ps.revision_id, ps.state, ps.pass_count, ps.fail_count,
                ps.shadow_match, ps.shadow_total, ps.code_hash, ps.last_error, kr.payload_json
         FROM procedure_states ps
         JOIN knowledge_object ko ON ko.knowledge_id = ps.procedure_id
             AND ko.state = 'active' AND ps.revision_id = ko.head_revision
         JOIN knowledge_revision kr ON kr.revision_id = ps.revision_id
             AND kr.knowledge_id = ps.procedure_id
         ORDER BY ps.updated_at DESC, ps.procedure_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        let payload_json: String = row.get(9)?;
        let (title, param_schema) = title_and_schema(&payload_json);
        Ok(ProcedureSummary {
            procedure_id: row.get(0)?,
            revision_id: row.get(1)?,
            state: row.get(2)?,
            pass_count: row.get(3)?,
            fail_count: row.get(4)?,
            shadow_match: row.get(5)?,
            shadow_total: row.get(6)?,
            code_hash: row.get(7)?,
            last_error: row.get(8)?,
            title,
            param_schema,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn run_sandbox_tests(root: &Path, procedure_id: &str) -> Result<ReplayReport> {
    let store = Store::open(root)?;
    let info = query_head_info(&store, procedure_id)?.ok_or_else(|| {
        EngineError::NotFound(format!("active procedure not found: {procedure_id}"))
    })?;
    if info.ps.is_none() {
        return Err(EngineError::InvalidState(
            "current head revision has no procedure_states row; register on this head first".into(),
        ));
    }
    let code = load_code_for_revision(&store, procedure_id, &info.head_revision)?;

    // Gate 集合仅含 active=1 的 holdout 与 edge，train 不进入 gate。
    // 先把用例读入内存并释放 Statement，再执行沙箱（沙箱期间不持有 DB 事务/锁）。
    let cases: Vec<(String, String, String, Option<String>)> = {
        let mut stmt = store.connection().prepare(
            "SELECT case_id, kind, input_json, expected_json
             FROM procedure_cases
             WHERE procedure_id = ?1 AND active = 1 AND kind IN ('holdout', 'edge')
             ORDER BY created_at ASC, case_id ASC",
        )?;
        let rows = stmt.query_map([procedure_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };

    let total_cases = cases.len();
    let gate_non_empty = total_cases > 0;
    let has_holdout = cases.iter().any(|(_, kind, _, _)| kind == "holdout");

    let mut results: Vec<Value> = Vec::with_capacity(total_cases);
    let mut run_rows: Vec<RunRecord> = Vec::with_capacity(total_cases);
    let mut passed_cases = 0_usize;
    let mut first_error: Option<String> = None;

    for (case_id, kind, input_json, expected_json) in &cases {
        let params_val: Value = serde_json::from_str(input_json)?;
        let res = run_python_sandbox(&code, &params_val, &forge_limits());
        let (passed, err_opt) = if !res.ok {
            (
                false,
                Some(
                    res.error
                        .clone()
                        .unwrap_or_else(|| "sandbox execution failed".to_string()),
                ),
            )
        } else if let Some(exp_raw) = expected_json {
            let expected_val: Value = serde_json::from_str(exp_raw)?;
            if values_equal_tol(&res.output, &expected_val, NUMERIC_EPS) {
                (true, None)
            } else {
                (
                    false,
                    Some(format!(
                        "output mismatch: expected {expected_val}, got {}",
                        res.output
                    )),
                )
            }
        } else {
            (true, None)
        };

        if passed {
            passed_cases += 1;
        } else if first_error.is_none() {
            first_error = err_opt.clone();
        }
        results.push(json!({
            "case_id": case_id,
            "kind": kind,
            "passed": passed,
            "error": err_opt,
            "output": res.output,
        }));
        run_rows.push(RunRecord {
            stage: "sandbox_test",
            passed,
            input_json: input_json.clone(),
            output_json: Some(res.output.to_string()),
            error: err_opt,
            duration_ms: res.duration_ms,
        });
    }

    let gate_passed = gate_non_empty && has_holdout && passed_cases == total_cases;
    let (new_state, last_error) = if gate_passed {
        ("sandbox_passed", None)
    } else {
        let reason = if !gate_non_empty {
            "gate requires at least one active holdout or edge case".to_string()
        } else if !has_holdout {
            "gate requires at least one active holdout case".to_string()
        } else {
            format!(
                "gate failed ({passed_cases}/{total_cases} passed): {}",
                first_error.unwrap_or_else(|| "unknown case failure".to_string())
            )
        };
        ("draft", Some(reason))
    };

    let now = now_ts();
    {
        let tx = store.connection().unchecked_transaction()?;
        insert_runs_tx(&tx, procedure_id, &info.head_revision, &run_rows, &now)?;
        if gate_passed {
            tx.execute(
                "UPDATE procedure_states
                 SET state = 'sandbox_passed', pass_count = pass_count + 1, last_error = NULL, updated_at = ?1
                 WHERE procedure_id = ?2 AND revision_id = ?3",
                params![now, procedure_id, info.head_revision],
            )?;
        } else {
            tx.execute(
                "UPDATE procedure_states
                 SET state = 'draft', fail_count = fail_count + 1, last_error = ?1, updated_at = ?2
                 WHERE procedure_id = ?3 AND revision_id = ?4",
                params![last_error, now, procedure_id, info.head_revision],
            )?;
        }
        tx.commit()?;
    }

    Ok(ReplayReport {
        procedure_id: procedure_id.to_string(),
        state: new_state.to_string(),
        total_cases,
        passed_cases,
        results,
    })
}

pub fn run_shadow_compare(
    root: &Path,
    procedure_id: &str,
    params: &Value,
    expected_output: &Value,
) -> Result<Value> {
    let store = Store::open(root)?;
    let info = query_head_info(&store, procedure_id)?.ok_or_else(|| {
        EngineError::NotFound(format!("active procedure not found: {procedure_id}"))
    })?;
    let ps = info.ps.as_ref().ok_or_else(|| {
        EngineError::InvalidState(
            "current head revision has no procedure_states row; cannot shadow compare".into(),
        )
    })?;
    let code = load_code_for_revision(&store, procedure_id, &info.head_revision)?;

    // 沙箱运行期间不持有任何事务或写锁。
    let res = run_python_sandbox(&code, params, &forge_limits());
    let matched = res.ok && values_equal_tol(&res.output, expected_output, NUMERIC_EPS);
    let new_match = ps.shadow_match + i64::from(matched);
    let new_total = ps.shadow_total + 1;
    let new_state = if ps.state == "sandbox_passed" {
        "shadow".to_string()
    } else {
        ps.state.clone()
    };
    let now = now_ts();
    let run_rows = vec![RunRecord {
        stage: "shadow_compare",
        passed: matched,
        input_json: serde_json::to_string(params)?,
        output_json: Some(res.output.to_string()),
        error: res.error.clone(),
        duration_ms: res.duration_ms,
    }];
    {
        let tx = store.connection().unchecked_transaction()?;
        insert_runs_tx(&tx, procedure_id, &info.head_revision, &run_rows, &now)?;
        tx.execute(
            "UPDATE procedure_states
             SET state = ?1, shadow_match = ?2, shadow_total = ?3, updated_at = ?4
             WHERE procedure_id = ?5 AND revision_id = ?6",
            params![
                new_state,
                new_match,
                new_total,
                now,
                procedure_id,
                info.head_revision
            ],
        )?;
        tx.commit()?;
    }

    Ok(json!({
        "matched": matched,
        "output": res.output,
        "shadow_match": new_match,
        "shadow_total": new_total,
        "state": new_state,
    }))
}

pub fn promote_compiled(
    root: &Path,
    procedure_id: &str,
    approved_by: &str,
) -> Result<ProcedureSummary> {
    let approver = approved_by.trim();
    if approver.is_empty() {
        return Err(EngineError::InvalidData("approved_by is required".into()));
    }
    let store = Store::open(root)?;
    let info = query_head_info(&store, procedure_id)?.ok_or_else(|| {
        EngineError::NotFound(format!("active procedure not found: {procedure_id}"))
    })?;
    let ps = info.ps.as_ref().ok_or_else(|| {
        EngineError::InvalidState(
            "current head has no procedure_states; replay before promote".into(),
        )
    })?;
    if ps.state != "sandbox_passed" && ps.state != "shadow" {
        return Err(EngineError::InvalidState(format!(
            "cannot promote from state '{}' (need sandbox_passed or shadow)",
            ps.state
        )));
    }
    if ps.shadow_total >= 3 && ps.shadow_match * 10 < ps.shadow_total * 8 {
        return Err(EngineError::InvalidState(format!(
            "shadow match ratio too low: {}/{} (< 80%)",
            ps.shadow_match, ps.shadow_total
        )));
    }

    // 不可变审批回执写入内容寻址 ArtifactStore。
    let receipt_json = serde_json::to_vec(&json!({
        "kind": "procedure_compiled_approval",
        "procedure_id": procedure_id,
        "revision_id": info.head_revision,
        "code_hash": ps.code_hash,
        "approved_by": approver,
        "approved_at": now_ts(),
        "previous_state": ps.state,
        "pass_count": ps.pass_count,
        "fail_count": ps.fail_count,
        "shadow_match": ps.shadow_match,
        "shadow_total": ps.shadow_total,
    }))?;
    let receipt_ref = store
        .artifact_store()?
        .put(&receipt_json, "application/json")?;

    let now = now_ts();
    store.connection().execute(
        "UPDATE procedure_states
         SET state = 'compiled', last_error = NULL, updated_at = ?1
         WHERE procedure_id = ?2 AND revision_id = ?3",
        params![now, procedure_id, info.head_revision],
    )?;
    // 审计回执 hash 计入 last_error 之外不破坏业务字段：验证工件确已落盘可取回。
    let verified = store.artifact_store()?.get(&receipt_ref)?;
    if verified != receipt_json {
        return Err(EngineError::InvalidData(
            "approval receipt artifact verification failed".into(),
        ));
    }

    load_head_summary(&store, procedure_id)?.ok_or_else(|| {
        EngineError::InvalidState("head revision changed concurrently during promote".into())
    })
}

pub fn invoke_skill(root: &Path, procedure_id: &str, params: &Value) -> Result<InvokeResult> {
    let started = Instant::now();
    let store = Store::open(root)?;
    let info = match query_head_info(&store, procedure_id)? {
        Some(i) => i,
        None => {
            return Ok(fallback_invoke(
                procedure_id,
                "uncompiled".to_string(),
                "procedure object not found".to_string(),
                0,
            ));
        }
    };
    let state_label = info
        .ps
        .as_ref()
        .map(|ps| ps.state.clone())
        .unwrap_or_else(|| "uncompiled".to_string());

    // 仅当前 head revision 的 procedure_states 存在且 state='compiled' 才允许执行；
    // 否则直接 fallback（不跑沙箱、不写 invoke run、不改状态）。
    if info.object_state != "active"
        || info.ps.as_ref().map(|ps| ps.state.as_str()) != Some("compiled")
    {
        return Ok(fallback_invoke(
            procedure_id,
            state_label,
            "current head is not a compiled procedure".to_string(),
            elapsed_ms(started),
        ));
    }

    // 认知依赖陈旧时直接 fallback，不执行也不处罚技能状态。
    let stale = list_stale_knowledge_ids(store.connection(), &[procedure_id.to_string()])?;
    if stale.contains(procedure_id) {
        return Ok(fallback_invoke(
            procedure_id,
            state_label,
            "procedure cognitive dependencies are stale".to_string(),
            elapsed_ms(started),
        ));
    }

    // 纯 Rust param_schema 校验：调用方传错参数不降级技能状态。
    if let Err(msg) = validate_params(&info.param_schema, params) {
        return Ok(fallback_invoke(
            procedure_id,
            state_label,
            format!("param_schema validation failed: {msg}"),
            elapsed_ms(started),
        ));
    }

    let code = match load_code_for_revision(&store, procedure_id, &info.head_revision) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("load compiled source failed: {e}");
            mark_degraded(&store, procedure_id, &info.head_revision, params, &msg, 0)?;
            return Ok(InvokeResult {
                ok: false,
                procedure_id: procedure_id.to_string(),
                state: "degraded".to_string(),
                output: Value::Null,
                fallback_to_slow_path: true,
                error: Some(msg),
                duration_ms: elapsed_ms(started),
            });
        }
    };

    // 沙箱运行期间不持有 DB 事务/写锁。
    let res = run_python_sandbox(&code, params, &forge_limits());
    if res.ok {
        store.connection().execute(
            "INSERT INTO procedure_runs(
                run_id, procedure_id, revision_id, stage, passed, input_json, output_json, error, duration_ms, created_at
             ) VALUES (?1, ?2, ?3, 'invoke', 1, ?4, ?5, NULL, ?6, ?7)",
            params![
                format!("prun_{}", uuid::Uuid::new_v4().simple()),
                procedure_id,
                info.head_revision,
                serde_json::to_string(params)?,
                serde_json::to_string(&res.output)?,
                to_i64(res.duration_ms),
                now_ts(),
            ],
        )?;
        return Ok(InvokeResult {
            ok: true,
            procedure_id: procedure_id.to_string(),
            state: "compiled".to_string(),
            output: res.output,
            fallback_to_slow_path: false,
            error: None,
            duration_ms: res.duration_ms,
        });
    }

    let err_msg = res
        .error
        .unwrap_or_else(|| "sandbox invoke execution failed".to_string());
    mark_degraded(
        &store,
        procedure_id,
        &info.head_revision,
        params,
        &err_msg,
        res.duration_ms,
    )?;
    Ok(InvokeResult {
        ok: false,
        procedure_id: procedure_id.to_string(),
        state: "degraded".to_string(),
        output: Value::Null,
        fallback_to_slow_path: true,
        error: Some(err_msg),
        duration_ms: res.duration_ms,
    })
}

struct StateInfo {
    state: String,
    pass_count: i64,
    fail_count: i64,
    shadow_match: i64,
    shadow_total: i64,
    code_hash: String,
    #[allow(dead_code)]
    last_error: Option<String>,
}

struct HeadInfo {
    head_revision: String,
    object_state: String,
    title: String,
    param_schema: Value,
    ps: Option<StateInfo>,
}

struct RunRecord {
    stage: &'static str,
    passed: bool,
    input_json: String,
    output_json: Option<String>,
    error: Option<String>,
    duration_ms: u64,
}

fn query_head_info(store: &Store, procedure_id: &str) -> Result<Option<HeadInfo>> {
    let row = store
        .connection()
        .query_row(
            "SELECT ko.head_revision, ko.state, kr.payload_json,
                    ps.state, ps.pass_count, ps.fail_count, ps.shadow_match,
                    ps.shadow_total, ps.code_hash, ps.last_error
             FROM knowledge_object ko
             LEFT JOIN knowledge_revision kr
                ON kr.revision_id = ko.head_revision AND kr.knowledge_id = ko.knowledge_id
             LEFT JOIN procedure_states ps
                ON ps.procedure_id = ko.knowledge_id AND ps.revision_id = ko.head_revision
             WHERE ko.knowledge_id = ?1 AND ko.kind = 'procedure'",
            [procedure_id],
            |row| {
                let head_revision: Option<String> = row.get(0)?;
                let object_state: String = row.get(1)?;
                let payload_json: Option<String> = row.get(2)?;
                let ps_state: Option<String> = row.get(3)?;
                Ok((
                    head_revision,
                    object_state,
                    payload_json,
                    ps_state,
                    (
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                    ),
                ))
            },
        )
        .optional()?;
    let Some((Some(head_revision), object_state, payload_json, ps_state, nums)) = row else {
        return Ok(None);
    };
    let (title, param_schema) = payload_json
        .as_deref()
        .map(title_and_schema)
        .unwrap_or_else(|| (String::new(), json!({})));
    let ps = ps_state.map(|state| StateInfo {
        state,
        pass_count: nums.0.unwrap_or(0),
        fail_count: nums.1.unwrap_or(0),
        shadow_match: nums.2.unwrap_or(0),
        shadow_total: nums.3.unwrap_or(0),
        code_hash: nums.4.unwrap_or_default(),
        last_error: nums.5,
    });
    Ok(Some(HeadInfo {
        head_revision,
        object_state,
        title,
        param_schema,
        ps,
    }))
}

fn load_head_summary(store: &Store, procedure_id: &str) -> Result<Option<ProcedureSummary>> {
    let Some(info) = query_head_info(store, procedure_id)? else {
        return Ok(None);
    };
    let Some(ps) = info.ps.as_ref() else {
        return Ok(None);
    };
    Ok(Some(ProcedureSummary {
        procedure_id: procedure_id.to_string(),
        revision_id: info.head_revision.clone(),
        title: info.title.clone(),
        state: ps.state.clone(),
        pass_count: ps.pass_count,
        fail_count: ps.fail_count,
        shadow_match: ps.shadow_match,
        shadow_total: ps.shadow_total,
        param_schema: info.param_schema.clone(),
        code_hash: ps.code_hash.clone(),
        last_error: ps.last_error.clone(),
    }))
}

fn title_and_schema(payload_json: &str) -> (String, Value) {
    if let Ok(CanonicalPayload::Procedure(p)) =
        serde_json::from_str::<CanonicalPayload>(payload_json)
    {
        return (p.title, p.param_schema);
    }
    if let Ok(p) = serde_json::from_str::<ProcedurePayload>(payload_json) {
        return (p.title, p.param_schema);
    }
    (String::new(), json!({}))
}

fn load_code_for_revision(store: &Store, procedure_id: &str, revision_id: &str) -> Result<String> {
    let payload_json: String = store.connection().query_row(
        "SELECT payload_json FROM knowledge_revision WHERE revision_id = ?1 AND knowledge_id = ?2",
        params![revision_id, procedure_id],
        |row| row.get(0),
    )?;
    let payload: CanonicalPayload = serde_json::from_str(&payload_json)?;
    let CanonicalPayload::Procedure(proc_payload) = payload else {
        return Err(EngineError::InvalidData(
            "revision payload is not a procedure".into(),
        ));
    };
    let verifier_ref = proc_payload.verifier_ref.as_deref().ok_or_else(|| {
        EngineError::InvalidData("procedure verifier_ref missing artifact reference".into())
    })?;
    let raw_json = verifier_ref
        .strip_prefix(ARTIFACT_REF_PREFIX)
        .ok_or_else(|| {
            EngineError::InvalidData(
                "procedure verifier_ref is not an artifact-json reference".into(),
            )
        })?;
    let artifact_ref: ArtifactRef = serde_json::from_str(raw_json)?;
    let bytes = store.artifact_store()?.get(&artifact_ref)?;
    String::from_utf8(bytes)
        .map_err(|e| EngineError::InvalidData(format!("procedure source is not utf-8: {e}")))
}

fn insert_runs_tx(
    tx: &rusqlite::Transaction<'_>,
    procedure_id: &str,
    revision_id: &str,
    rows: &[RunRecord],
    now: &str,
) -> Result<()> {
    for r in rows {
        tx.execute(
            "INSERT INTO procedure_runs(
                run_id, procedure_id, revision_id, stage, passed, input_json, output_json, error, duration_ms, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                format!("prun_{}", uuid::Uuid::new_v4().simple()),
                procedure_id,
                revision_id,
                r.stage,
                i64::from(r.passed),
                r.input_json,
                r.output_json,
                r.error,
                to_i64(r.duration_ms),
                now,
            ],
        )?;
    }
    Ok(())
}

fn mark_degraded(
    store: &Store,
    procedure_id: &str,
    revision_id: &str,
    input: &Value,
    err_msg: &str,
    duration_ms: u64,
) -> Result<()> {
    let now = now_ts();
    let tx = store.connection().unchecked_transaction()?;
    tx.execute(
        "UPDATE procedure_states
         SET state = 'degraded', last_error = ?1, updated_at = ?2
         WHERE procedure_id = ?3 AND revision_id = ?4",
        params![err_msg, now, procedure_id, revision_id],
    )?;
    let run_rows = vec![RunRecord {
        stage: "invoke",
        passed: false,
        input_json: serde_json::to_string(input)?,
        output_json: None,
        error: Some(err_msg.to_string()),
        duration_ms,
    }];
    insert_runs_tx(&tx, procedure_id, revision_id, &run_rows, &now)?;
    tx.commit()?;
    Ok(())
}

fn fallback_invoke(
    procedure_id: &str,
    state: String,
    error: String,
    duration_ms: u64,
) -> InvokeResult {
    InvokeResult {
        ok: false,
        procedure_id: procedure_id.to_string(),
        state,
        output: Value::Null,
        fallback_to_slow_path: true,
        error: Some(error),
        duration_ms,
    }
}

fn values_equal_tol(actual: &Value, expected: &Value, eps: f64) -> bool {
    if let (Some(a), Some(b)) = (actual.as_f64(), expected.as_f64()) {
        if actual.is_number() && expected.is_number() {
            return a.is_finite() && b.is_finite() && (a - b).abs() <= eps;
        }
    }
    match (actual, expected) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(x, y)| values_equal_tol(x, y, eps))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(k, v)| {
                    b.get(k)
                        .map(|bv| values_equal_tol(v, bv, eps))
                        .unwrap_or(false)
                })
        }
        _ => actual == expected,
    }
}

fn validate_params(schema: &Value, value: &Value) -> std::result::Result<(), String> {
    let Some(obj_schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(type_val) = obj_schema.get("type") {
        let type_ok = match type_val {
            Value::String(t) => matches_json_type(value, t),
            Value::Array(list) => list
                .iter()
                .filter_map(Value::as_str)
                .any(|t| matches_json_type(value, t)),
            _ => true,
        };
        if !type_ok {
            return Err(format!("type mismatch: expected {type_val}"));
        }
    }
    if let Some(opts) = obj_schema.get("enum").and_then(Value::as_array) {
        if !opts.iter().any(|opt| opt == value) {
            return Err("value not in enum".to_string());
        }
    }
    if let Some(min_v) = obj_schema.get("minimum").and_then(Value::as_f64) {
        if let Some(n) = value.as_f64() {
            if n < min_v {
                return Err(format!("value {n} below minimum {min_v}"));
            }
        }
    }
    if let Some(max_v) = obj_schema.get("maximum").and_then(Value::as_f64) {
        if let Some(n) = value.as_f64() {
            if n > max_v {
                return Err(format!("value {n} above maximum {max_v}"));
            }
        }
    }
    if let Some(max_len) = obj_schema.get("maxLength").and_then(Value::as_u64) {
        if let Some(s) = value.as_str() {
            if s.chars().count() as u64 > max_len {
                return Err(format!("string length exceeds maxLength {max_len}"));
            }
        }
    }
    if let Some(req) = obj_schema.get("required").and_then(Value::as_array) {
        let value_obj = value
            .as_object()
            .ok_or_else(|| "expected object params for required fields".to_string())?;
        for key in req.iter().filter_map(Value::as_str) {
            if !value_obj.contains_key(key) {
                return Err(format!("missing required field '{key}'"));
            }
        }
    }
    if let Some(props) = obj_schema.get("properties").and_then(Value::as_object) {
        if let Some(value_obj) = value.as_object() {
            for (key, subschema) in props {
                if let Some(v) = value_obj.get(key) {
                    validate_params(subschema, v).map_err(|e| format!("property '{key}': {e}"))?;
                }
            }
        }
    }
    Ok(())
}

fn matches_json_type(value: &Value, t: &str) -> bool {
    match t {
        "string" => value.is_string(),
        "number" => value.as_f64().map(|f| f.is_finite()).unwrap_or(false),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value
                    .as_f64()
                    .map(|f| f.is_finite() && f.fract() == 0.0)
                    .unwrap_or(false)
        }
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn now_ts() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::load_object_view;

    fn default_schema() -> Value {
        json!({
            "type": "object",
            "required": ["x"],
            "properties": {"x": {"type": "number"}}
        })
    }

    fn summary_for(root: &Path, procedure_id: &str) -> ProcedureSummary {
        list_procedures(root)
            .unwrap()
            .into_iter()
            .find(|p| p.procedure_id == procedure_id)
            .expect("procedure present in list_procedures")
    }

    fn register_simple(
        root: &Path,
        code: &str,
        cases: &[(SkillCaseKind, Value, Option<Value>)],
    ) -> ProcedureSummary {
        register_draft(
            root,
            "calc skill",
            &["calc".to_string()],
            code,
            &default_schema(),
            cases,
            OriginTrust::HumanAsserted,
        )
        .unwrap()
    }

    fn require_seatbelt() -> bool {
        if !(cfg!(target_os = "macos") && std::path::Path::new("/usr/bin/sandbox-exec").is_file()) {
            eprintln!("skip skill_forge sandbox test: Seatbelt unavailable on this platform");
            return false;
        }
        true
    }

    #[test]
    fn gate_uses_holdout_and_edge_only_and_requires_holdout() {
        if !require_seatbelt() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let code = "def solve(params):\n    return {\"out\": params[\"x\"] * 2}\n";
        let cases = vec![
            // train 用例故意给错 expected：若混入 gate 必失败。
            (
                SkillCaseKind::Train,
                json!({"x": 1}),
                Some(json!({"out": 999})),
            ),
            (
                SkillCaseKind::Holdout,
                json!({"x": 3}),
                Some(json!({"out": 6})),
            ),
            (
                SkillCaseKind::Edge,
                json!({"x": -2}),
                Some(json!({"out": -4})),
            ),
        ];
        let draft = register_simple(root, code, &cases);
        assert_eq!(draft.state, "draft");
        assert_eq!(draft.code_hash.len(), 64);

        // 未过 audit 的代码直接 Err 且不入库。
        let before = list_procedures(root).unwrap().len();
        let bad_reg = register_draft(
            root,
            "bad",
            &[],
            "import os\ndef solve(params):\n    return 1\n",
            &default_schema(),
            &cases,
            OriginTrust::HumanAsserted,
        );
        assert!(bad_reg.is_err());
        assert_eq!(list_procedures(root).unwrap().len(), before);

        let report = run_sandbox_tests(root, &draft.procedure_id).unwrap();
        assert_eq!(report.total_cases, 2, "train must not be counted in gate");
        assert_eq!(
            report.passed_cases,
            2,
            "report={report:?}, summary={:?}",
            summary_for(root, &draft.procedure_id)
        );
        assert_eq!(report.results.len(), 2);
        for item in &report.results {
            assert_ne!(item["kind"], "train");
            assert_eq!(item["passed"], true);
        }
        let after_pass = summary_for(root, &draft.procedure_id);
        assert_eq!(after_pass.state, "sandbox_passed");
        assert!(after_pass.pass_count >= 1);
        assert!(after_pass.last_error.is_none());

        // 新增 holdout 用例使 sandbox_passed 失效回 draft，随后 holdout 失败停在 draft。
        add_case(
            root,
            &draft.procedure_id,
            SkillCaseKind::Holdout,
            &json!({"x": 5}),
            Some(&json!({"out": 1000})),
        )
        .unwrap();
        assert_eq!(summary_for(root, &draft.procedure_id).state, "draft");
        let failed_report = run_sandbox_tests(root, &draft.procedure_id).unwrap();
        assert_eq!(failed_report.state, "draft");
        assert_eq!(failed_report.passed_cases, 2);
        assert_eq!(failed_report.total_cases, 3);
        let after_fail = summary_for(root, &draft.procedure_id);
        assert_eq!(after_fail.state, "draft");
        assert!(after_fail.last_error.is_some());
        assert!(after_fail.fail_count >= 1);

        // 只有 edge、无 holdout 时 gate 也不能通过。
        let no_holdout = register_simple(
            root,
            code,
            &[(
                SkillCaseKind::Edge,
                json!({"x": 2}),
                Some(json!({"out": 4})),
            )],
        );
        let r2 = run_sandbox_tests(root, &no_holdout.procedure_id).unwrap();
        assert_eq!(r2.state, "draft");
        assert_eq!(r2.total_cases, 1);
    }

    #[test]
    fn promote_requires_replay_approver_and_shadow_ratio() {
        if !require_seatbelt() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let code = "def solve(params):\n    return {\"out\": params[\"x\"] + 1}\n";
        let cases = vec![(
            SkillCaseKind::Holdout,
            json!({"x": 1}),
            Some(json!({"out": 2})),
        )];
        let draft = register_simple(root, code, &cases);

        assert!(promote_compiled(root, &draft.procedure_id, "alice").is_err());
        assert!(run_sandbox_tests(root, &draft.procedure_id).unwrap().state == "sandbox_passed");
        assert!(promote_compiled(root, &draft.procedure_id, "   ").is_err());
        let promoted = promote_compiled(root, &draft.procedure_id, "alice").unwrap();
        assert_eq!(promoted.state, "compiled");

        // shadow_total >= 3 时要求 >=80% 匹配率。
        let draft2 = register_simple(root, code, &cases);
        run_sandbox_tests(root, &draft2.procedure_id).unwrap();
        // 1 次不匹配推进到 shadow，累计 1/1。
        let s1 = run_shadow_compare(
            root,
            &draft2.procedure_id,
            &json!({"x": 10}),
            &json!({"out": 999}),
        )
        .unwrap();
        assert_eq!(s1["matched"], false);
        assert_eq!(s1["state"], "shadow");
        assert_eq!(s1["shadow_total"], 1);
        assert_eq!(s1["shadow_match"], 0);
        // 再补 2 次匹配达到 2/3（66.7% < 80%）且 shadow_total=3。
        for _ in 0..2 {
            run_shadow_compare(
                root,
                &draft2.procedure_id,
                &json!({"x": 10}),
                &json!({"out": 11}),
            )
            .unwrap();
        }
        assert!(promote_compiled(root, &draft2.procedure_id, "alice").is_err());
        assert_eq!(summary_for(root, &draft2.procedure_id).state, "shadow");

        // 补 7 次匹配 -> 9/10 = 90% >= 80%，允许 promote。
        for _ in 0..7 {
            let r = run_shadow_compare(
                root,
                &draft2.procedure_id,
                &json!({"x": 10}),
                &json!({"out": 11}),
            )
            .unwrap();
            assert_eq!(
                r["matched"],
                true,
                "shadow result={r}, summary={:?}",
                summary_for(root, &draft2.procedure_id)
            );
        }
        assert_eq!(summary_for(root, &draft2.procedure_id).shadow_total, 10);
        assert_eq!(summary_for(root, &draft2.procedure_id).shadow_match, 9);
        assert_eq!(
            promote_compiled(root, &draft2.procedure_id, "alice")
                .unwrap()
                .state,
            "compiled"
        );
    }

    #[test]
    fn full_lifecycle_invoke_roundtrip_and_param_schema_guard() {
        if !require_seatbelt() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let code = "import math\nSCALE = 3\ndef area(r):\n    return math.pi * r * r\ndef solve(params):\n    return {\"area\": area(params[\"r\"]), \"scaled\": params[\"r\"] * SCALE}\n";
        let schema = json!({
            "type": "object",
            "required": ["r"],
            "properties": {
                "r": {"type": "number", "minimum": 0, "maximum": 100},
                "label": {"type": "string", "maxLength": 5, "enum": ["a", "b"]}
            }
        });
        let cases = vec![
            (
                SkillCaseKind::Holdout,
                json!({"r": 2}),
                Some(json!({"area": 4.0 * std::f64::consts::PI, "scaled": 6})),
            ),
            (
                SkillCaseKind::Edge,
                json!({"r": 0}),
                Some(json!({"area": 0.0, "scaled": 0})),
            ),
        ];
        let draft = register_draft(
            root,
            "circle math",
            &["circle".to_string(), "area".to_string()],
            code,
            &schema,
            &cases,
            OriginTrust::HumanAsserted,
        )
        .unwrap();
        assert_eq!(draft.title, "circle math");
        assert_eq!(draft.param_schema, schema);
        assert_eq!(draft.code_hash, sha256_hex(code.as_bytes()));

        // 源码工件按 revision 完整取回（往返一致）。
        {
            let store = Store::open(root).unwrap();
            let loaded =
                load_code_for_revision(&store, &draft.procedure_id, &draft.revision_id).unwrap();
            assert_eq!(loaded, code);
            assert_eq!(
                crate::canonical::origin_trust_for_revision(store.connection(), &draft.revision_id)
                    .unwrap(),
                OriginTrust::HumanAsserted
            );
        }

        run_sandbox_tests(root, &draft.procedure_id).unwrap();
        promote_compiled(root, &draft.procedure_id, "human-reviewer").unwrap();

        let ok_res = invoke_skill(root, &draft.procedure_id, &json!({"r": 3})).unwrap();
        assert!(ok_res.ok, "invoke should succeed: {ok_res:?}");
        assert!(!ok_res.fallback_to_slow_path);
        assert_eq!(ok_res.state, "compiled");
        assert_eq!(ok_res.output["scaled"], json!(9));
        assert!(
            (ok_res.output["area"].as_f64().unwrap() - 9.0 * std::f64::consts::PI).abs() < 1e-9
        );

        // param_schema 各维度校验：传错参数只 fallback，不降级技能状态。
        let bad_params = [
            json!({}),                           // missing required r
            json!({"r": "not-a-number"}),        // wrong type
            json!({"r": -1}),                    // below minimum
            json!({"r": 101}),                   // above maximum
            json!({"r": 1, "label": "toolong"}), // maxLength exceeded
            json!({"r": 1, "label": "zzz"}),     // enum mismatch
        ];
        for bp in bad_params {
            let r = invoke_skill(root, &draft.procedure_id, &bp).unwrap();
            assert!(!r.ok, "invalid params should fail: {bp}");
            assert!(r.fallback_to_slow_path);
            assert_eq!(r.state, "compiled");
        }
        assert_eq!(summary_for(root, &draft.procedure_id).state, "compiled");
        // 再次正确调用仍然成功，证明技能未被降级。
        assert!(
            invoke_skill(root, &draft.procedure_id, &json!({"r": 4}))
                .unwrap()
                .ok
        );

        // 依赖陈旧时直接 fallback 且不执行、不降级状态。
        {
            let store = Store::open(root).unwrap();
            store
                .connection()
                .execute(
                    "INSERT INTO cognitive_dependencies(
                    knowledge_id, dependency_type, locator, expected_hash, is_stale
                 ) VALUES (?1, 'file_sha256', 'some/input/file', 'expected', 1)",
                    [draft.procedure_id.as_str()],
                )
                .unwrap();
        }
        let stale_res = invoke_skill(root, &draft.procedure_id, &json!({"r": 3})).unwrap();
        assert!(!stale_res.ok);
        assert!(stale_res.fallback_to_slow_path);
        assert_eq!(stale_res.state, "compiled");
        assert_eq!(summary_for(root, &draft.procedure_id).state, "compiled");
        {
            let store = Store::open(root).unwrap();
            store
                .connection()
                .execute(
                    "UPDATE cognitive_dependencies SET is_stale = 0 WHERE knowledge_id = ?1",
                    [draft.procedure_id.as_str()],
                )
                .unwrap();
        }
        assert!(
            invoke_skill(root, &draft.procedure_id, &json!({"r": 3}))
                .unwrap()
                .ok
        );
    }

    #[test]
    fn canonical_new_revision_invalidates_previous_compiled() {
        if !require_seatbelt() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let code_v1 = "def solve(params):\n    return {\"version\": 1, \"x\": params[\"x\"]}\n";
        let code_v2 = "def solve(params):\n    return {\"version\": 2, \"x\": params[\"x\"]}\n";
        let cases = vec![(
            SkillCaseKind::Holdout,
            json!({"x": 5}),
            Some(json!({"version": 1, "x": 5})),
        )];

        let draft = register_simple(root, code_v1, &cases);
        let rep = run_sandbox_tests(root, &draft.procedure_id).unwrap();
        assert_eq!(
            rep.state,
            "sandbox_passed",
            "rep={rep:?}, sum={:?}",
            summary_for(root, &draft.procedure_id)
        );
        promote_compiled(root, &draft.procedure_id, "lead").unwrap();
        assert_eq!(
            invoke_skill(root, &draft.procedure_id, &json!({"x": 5}))
                .unwrap()
                .output["version"],
            json!(1)
        );

        // 通过 Canonical 修订接口发布新 revision（v2 代码）。
        let new_rev = {
            let mut store = Store::open(root).unwrap();
            let art_v2 = store
                .artifact_store()
                .unwrap()
                .put(code_v2.as_bytes(), "text/x-python")
                .unwrap();
            let kid = KnowledgeId::from_value(draft.procedure_id.clone()).unwrap();
            let view = load_object_view(&store, &kid).unwrap();
            let mut proc_payload = match view.payload {
                CanonicalPayload::Procedure(p) => p,
                _ => panic!("expected procedure payload"),
            };
            proc_payload.verifier_ref = Some(format!(
                "{ARTIFACT_REF_PREFIX}{}",
                serde_json::to_string(&art_v2).unwrap()
            ));
            let expected = view.head_revision.clone();
            let mut engine = CanonicalEngine::new(&mut store);
            let receipt = engine
                .publish_with_trust(
                    kid,
                    CanonicalPayload::Procedure(proc_payload),
                    expected,
                    CommandControl::new(
                        "test",
                        "publish v2 code",
                        &format!("test-pub-{}", uuid::Uuid::new_v4().simple()),
                    ),
                    OriginTrust::ModelDerivedReviewed,
                )
                .unwrap();
            receipt.head_revisions[0].revision_id.as_str().to_string()
        };
        assert_ne!(new_rev, draft.revision_id);

        // 旧 compiled 不再生效：新 head 无 compiled 状态，invoke 直接 fallback。
        let res = invoke_skill(root, &draft.procedure_id, &json!({"x": 5})).unwrap();
        assert!(!res.ok);
        assert!(res.fallback_to_slow_path);
        assert_eq!(res.state, "uncompiled");
        assert!(list_procedures(root)
            .unwrap()
            .iter()
            .all(|p| p.procedure_id != draft.procedure_id));
    }

    #[test]
    fn runtime_failure_degrades_and_never_auto_retries() {
        if !require_seatbelt() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let code = "def solve(params):\n    return {\"inv\": 10 / params[\"x\"]}\n";
        let cases = vec![(
            SkillCaseKind::Holdout,
            json!({"x": 2}),
            Some(json!({"inv": 5})),
        )];
        let draft = register_simple(root, code, &cases);
        let rep = run_sandbox_tests(root, &draft.procedure_id).unwrap();
        assert_eq!(
            rep.state,
            "sandbox_passed",
            "rep={rep:?}, sum={:?}",
            summary_for(root, &draft.procedure_id)
        );
        promote_compiled(root, &draft.procedure_id, "ops").unwrap();

        // 正常参数成功。
        let ok = invoke_skill(root, &draft.procedure_id, &json!({"x": 4})).unwrap();
        assert!(ok.ok);
        assert!(!ok.fallback_to_slow_path);
        assert_eq!(ok.output["inv"], json!(2.5));

        // x=0 除零触发运行时异常 -> degraded + fallback。
        let bad = invoke_skill(root, &draft.procedure_id, &json!({"x": 0})).unwrap();
        assert!(!bad.ok);
        assert!(bad.fallback_to_slow_path);
        assert_eq!(bad.state, "degraded");
        assert!(bad
            .error
            .as_deref()
            .unwrap_or("")
            .contains("ZeroDivisionError"));

        let (invoke_runs_before, degraded_err): (i64, Option<String>) = {
            let store = Store::open(root).unwrap();
            let cnt: i64 = store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM procedure_runs WHERE procedure_id = ?1 AND stage = 'invoke'",
                    [draft.procedure_id.as_str()],
                    |r| r.get(0),
                )
                .unwrap();
            let err: Option<String> = store
                .connection()
                .query_row(
                    "SELECT last_error FROM procedure_states WHERE procedure_id = ?1 AND revision_id = ?2",
                    params![draft.procedure_id, draft.revision_id],
                    |r| r.get(0),
                )
                .unwrap();
            (cnt, err)
        };
        assert!(degraded_err.is_some());
        assert_eq!(invoke_runs_before, 2);

        // 再次调用（无论 x=0 还是正常 x=4）都直接 fallback 不再跑沙箱。
        for p in [json!({"x": 0}), json!({"x": 4})] {
            let again = invoke_skill(root, &draft.procedure_id, &p).unwrap();
            assert!(!again.ok);
            assert!(again.fallback_to_slow_path);
            assert_eq!(again.state, "degraded");
        }
        let store = Store::open(root).unwrap();
        let invoke_runs_after: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM procedure_runs WHERE procedure_id = ?1 AND stage = 'invoke'",
                [draft.procedure_id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(invoke_runs_after, invoke_runs_before);
    }
}
