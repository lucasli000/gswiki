//! Durable background jobs.
//!
//! Long-running work (maintenance, projection rebuilds, evaluation, agent runs) must
//! survive an HTTP request and a service restart: the client gets a job id and polls,
//! instead of holding a connection until the work finishes. Jobs are rows, not threads;
//! the worker claims them with a compare-and-set so two workers cannot run the same job.

use crate::{EngineError, Result, Store};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

pub const QUEUED: &str = "queued";
pub const RUNNING: &str = "running";
pub const SUCCEEDED: &str = "succeeded";
pub const FAILED: &str = "failed";
pub const CANCELLED: &str = "cancelled";

/// Job kinds the worker knows how to execute. Unknown kinds are rejected at enqueue time
/// rather than discovered as a failure after the client has been told "accepted".
pub const KNOWN_KINDS: &[&str] = &[
    "maintain",
    "reproject",
    "vectors.rebuild",
    "eval.run",
    "agent.run",
    "organize.publish",
    "documents.import",
    "demo.load",
];
const MAX_QUEUED: u64 = 200;
const MAX_PER_OWNER: u64 = 5;
const JOB_REVIEWER_KIND: &str = "job.reviewer";

#[derive(Debug, Serialize, Deserialize)]
struct JobReviewerBinding {
    version: u8,
    job_id: String,
    actor: String,
}

fn reviewer_command_id(job_id: &str) -> String {
    format!("{JOB_REVIEWER_KIND}:{job_id}")
}

/// [修改内容→影响范围→验证方式] Bind a publish job to its authenticated creator;
/// execution reads only this receipt, covered by the HTTP job authorization tests.
pub fn bind_reviewer(store: &Store, job_id: &str, actor: &str) -> Result<()> {
    let actor = actor.trim();
    if actor.is_empty() {
        return Err(EngineError::InvalidData(
            "job reviewer binding requires a non-empty actor".into(),
        ));
    }
    let detail = JobReviewerBinding {
        version: 1,
        job_id: job_id.to_owned(),
        actor: actor.to_owned(),
    };
    let now = chrono::Utc::now().to_rfc3339();
    store.connection().execute(
        "INSERT INTO command_intent(command_id,kind,state,detail_json,created_at,updated_at)
         VALUES (?1,'job.reviewer','applied',?2,?3,?3)
         ON CONFLICT(command_id) DO NOTHING",
        params![
            reviewer_command_id(job_id),
            serde_json::to_string(&detail)?,
            now
        ],
    )?;
    match reviewer_binding(store, job_id)? {
        Some(bound) if bound == actor => Ok(()),
        _ => Err(EngineError::InvalidState(
            "job reviewer binding does not match its creator".into(),
        )),
    }
}

/// Return the validated creator binding, or `None` only when no row exists.
/// Malformed, mismatched, pending and blank bindings all fail closed.
pub fn reviewer_binding(store: &Store, job_id: &str) -> Result<Option<String>> {
    let row: Option<(String, String, Option<String>)> = store
        .connection()
        .query_row(
            "SELECT kind,state,detail_json FROM command_intent WHERE command_id=?1",
            [reviewer_command_id(job_id)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((kind, state, detail)) = row else {
        return Ok(None);
    };
    if kind != JOB_REVIEWER_KIND || state != "applied" {
        return Err(EngineError::InvalidState(
            "job reviewer binding is not an applied reviewer receipt".into(),
        ));
    }
    let detail: JobReviewerBinding = serde_json::from_str(detail.as_deref().unwrap_or(""))
        .map_err(|_| EngineError::InvalidState("job reviewer binding is malformed".into()))?;
    if detail.version != 1 || detail.job_id != job_id {
        return Err(EngineError::InvalidState(
            "job reviewer binding does not match the job".into(),
        ));
    }
    let actor = detail.actor.trim();
    if actor.is_empty() {
        return Err(EngineError::InvalidState(
            "job reviewer binding has a blank reviewer".into(),
        ));
    }
    Ok(Some(actor.to_owned()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub job_id: String,
    pub kind: String,
    pub state: String,
    pub owner: String,
    pub params: serde_json::Value,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    pub progress: Option<String>,
    pub attempts: u32,
    pub cancel_requested: bool,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct JobStats {
    pub queued: u64,
    pub running: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
}

pub fn enqueue(store: &Store, kind: &str, params: serde_json::Value, owner: &str) -> Result<Job> {
    if !KNOWN_KINDS.contains(&kind) {
        return Err(EngineError::InvalidData(format!(
            "unknown job kind `{kind}`; known kinds: {}",
            KNOWN_KINDS.join(", ")
        )));
    }
    let total: u64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_job WHERE state IN ('queued','running')",
        [],
        |row| row.get::<_, i64>(0),
    )? as u64;
    if total >= MAX_QUEUED {
        return Err(EngineError::InvalidState(format!(
            "job queue is full ({total} queued/running); wait for it to drain"
        )));
    }
    let owned: u64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_job
         WHERE owner=?1 AND state IN ('queued','running')",
        [owner],
        |row| row.get::<_, i64>(0),
    )? as u64;
    if owned >= MAX_PER_OWNER {
        return Err(EngineError::InvalidState(format!(
            "owner `{owner}` already has {owned} queued/running jobs"
        )));
    }
    let job_id = format!("job_{}", uuid::Uuid::new_v4().simple());
    let now = chrono::Utc::now().to_rfc3339();
    store.connection().execute(
        "INSERT INTO canonical_job(
            job_id, kind, state, owner, params_json, attempts, cancel_requested,
            created_at
         ) VALUES (?1,?2,'queued',?3,?4,0,0,?5)",
        params![job_id, kind, owner, serde_json::to_string(&params)?, now],
    )?;
    get(store, &job_id)?.ok_or_else(|| EngineError::InvalidData("job vanished".into()))
}

/// [修改内容→影响范围→验证方式] Record progress on a running job only;
/// terminal/queued rows are rejected so a late worker cannot clobber `done`.
/// Verified by `set_progress_only_updates_running_jobs_without_touching_state_or_result`.
pub fn set_progress(store: &Store, job_id: &str, progress: &str) -> Result<()> {
    let changed = store.connection().execute(
        "UPDATE canonical_job SET progress=?2 WHERE job_id=?1 AND state='running'",
        params![job_id, progress],
    )?;
    if changed == 0 {
        return Err(EngineError::InvalidState(format!(
            "job {job_id} is not running; cannot update progress"
        )));
    }
    Ok(())
}

/// Deterministic SHA-256 hex used to name controlled import files without user paths.
pub fn import_digest(input: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(input.as_bytes()))
}

pub fn get(store: &Store, job_id: &str) -> Result<Option<Job>> {
    Ok(store
        .connection()
        .query_row(
            "SELECT job_id, kind, state, owner, params_json, result_json, error, progress,
                    attempts, cancel_requested, created_at, started_at, finished_at
             FROM canonical_job WHERE job_id=?1",
            [job_id],
            row_to_job,
        )
        .optional()?)
}

fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    let params_json: String = row.get(4)?;
    let params = serde_json::from_str(&params_json).unwrap_or(serde_json::Value::Null);
    let result_json: Option<String> = row.get(5)?;
    Ok(Job {
        job_id: row.get(0)?,
        kind: row.get(1)?,
        state: row.get(2)?,
        owner: row.get(3)?,
        params,
        result: result_json.and_then(|text| serde_json::from_str(&text).ok()),
        error: row.get(6)?,
        progress: row.get(7)?,
        attempts: row.get::<_, i64>(8)? as u32,
        cancel_requested: row.get::<_, i64>(9)? != 0,
        created_at: row.get(10)?,
        started_at: row.get(11)?,
        finished_at: row.get(12)?,
    })
}

pub fn list(store: &Store, limit: u32, state: Option<&str>) -> Result<Vec<Job>> {
    let limit = limit.clamp(1, 200) as i64;
    let mut jobs = Vec::new();
    match state {
        Some(state) => {
            let mut statement = store.connection().prepare(
                "SELECT job_id, kind, state, owner, params_json, result_json, error, progress,
                        attempts, cancel_requested, created_at, started_at, finished_at
                 FROM canonical_job WHERE state=?1 ORDER BY created_at DESC LIMIT ?2",
            )?;
            let rows = statement.query_map(params![state, limit], row_to_job)?;
            for row in rows {
                jobs.push(row?);
            }
        }
        None => {
            let mut statement = store.connection().prepare(
                "SELECT job_id, kind, state, owner, params_json, result_json, error, progress,
                        attempts, cancel_requested, created_at, started_at, finished_at
                 FROM canonical_job ORDER BY created_at DESC LIMIT ?1",
            )?;
            let rows = statement.query_map([limit], row_to_job)?;
            for row in rows {
                jobs.push(row?);
            }
        }
    }
    Ok(jobs)
}

/// Claim the oldest queued job. The update is the claim: a second worker that races on the
/// same row finds state != 'queued' and gets nothing.
pub fn claim_next(store: &mut Store, worker: &str) -> Result<Option<Job>> {
    // A cancelled queued job never ran; retire it before looking for work.
    store.connection().execute(
        "UPDATE canonical_job SET state='cancelled', finished_at=?1, progress=?2
         WHERE state='queued' AND cancel_requested=1",
        params![
            chrono::Utc::now().to_rfc3339(),
            format!("cancelled before start")
        ],
    )?;
    let candidate: Option<String> = store
        .connection()
        .query_row(
            "SELECT job_id FROM canonical_job WHERE state='queued'
             ORDER BY created_at LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(job_id) = candidate else {
        return Ok(None);
    };
    let now = chrono::Utc::now().to_rfc3339();
    let claimed = store.connection().execute(
        "UPDATE canonical_job
         SET state='running', started_at=?2, attempts=attempts+1, progress=?3
         WHERE job_id=?1 AND state='queued'",
        params![job_id, now, format!("claimed by {worker}")],
    )?;
    if claimed == 0 {
        return Ok(None);
    }
    get(store, &job_id)
}

pub fn complete(store: &mut Store, job_id: &str, result: serde_json::Value) -> Result<()> {
    let encoded = serde_json::to_string(&result)?;
    let changed = store.connection().execute(
        "UPDATE canonical_job
         SET state='succeeded', result_json=?2, finished_at=?3, progress='done'
         WHERE job_id=?1 AND state='running'",
        params![job_id, encoded, chrono::Utc::now().to_rfc3339()],
    )?;
    if changed == 0 {
        return Err(EngineError::InvalidState(format!(
            "job {job_id} is not running; cannot complete"
        )));
    }
    Ok(())
}

pub fn fail(store: &mut Store, job_id: &str, error: &str) -> Result<()> {
    store.connection().execute(
        "UPDATE canonical_job
         SET state='failed', error=?2, finished_at=?3
         WHERE job_id=?1 AND state='running'",
        params![job_id, error, chrono::Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

/// Cancel a queued job immediately; a running job only gets the flag (its handler cannot be
/// interrupted safely from another transaction).
pub fn request_cancel(store: &mut Store, job_id: &str) -> Result<Job> {
    let job = get(store, job_id)?.ok_or_else(|| EngineError::NotFound(format!("job {job_id}")))?;
    match job.state.as_str() {
        QUEUED => {
            store.connection().execute(
                "UPDATE canonical_job SET state='cancelled', cancel_requested=1,
                    finished_at=?2, progress='cancelled before start'
                 WHERE job_id=?1",
                params![job_id, chrono::Utc::now().to_rfc3339()],
            )?;
        }
        RUNNING => {
            store.connection().execute(
                "UPDATE canonical_job SET cancel_requested=1, progress='cancel requested'
                 WHERE job_id=?1",
                [job_id],
            )?;
        }
        _ => {}
    }
    get(store, job_id)?.ok_or_else(|| EngineError::InvalidData("job vanished".into()))
}

/// On startup: a running job has no live worker, so mark it failed with a clear reason
/// instead of leaving a phantom "running" row forever.
pub fn recover(store: &mut Store) -> Result<u64> {
    let now = chrono::Utc::now().to_rfc3339();
    let recovered = store.connection().execute(
        "UPDATE canonical_job
         SET state='failed', error='interrupted by restart', finished_at=?1,
             progress='interrupted by restart'
         WHERE state='running'",
        [now],
    )?;
    Ok(recovered as u64)
}

/// Most recent failed job, so health can distinguish "a failure happened" from
/// "a failure is happening right now" without deleting the audit row.
#[derive(Debug, Clone, Serialize)]
pub struct FailedJob {
    pub job_id: String,
    pub kind: String,
    pub error: Option<String>,
    pub finished_at: Option<String>,
}

pub fn latest_failure(store: &Store) -> Result<Option<FailedJob>> {
    let job = store
        .connection()
        .query_row(
            "SELECT job_id, kind, error, finished_at
             FROM canonical_job WHERE state='failed'
             ORDER BY finished_at DESC LIMIT 1",
            [],
            |row| {
                Ok(FailedJob {
                    job_id: row.get(0)?,
                    kind: row.get(1)?,
                    error: row.get(2)?,
                    finished_at: row.get(3)?,
                })
            },
        )
        .optional()?;
    Ok(job)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PruneReport {
    pub dry_run: bool,
    pub older_than_days: i64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
}

/// Remove terminal job rows older than `older_than_days`.
///
/// Jobs are audit history, so this is opt-in and dry-run by default. Running jobs and
/// queued work are never touched.
pub fn prune_terminal(
    store: &mut Store,
    older_than_days: i64,
    dry_run: bool,
) -> Result<PruneReport> {
    let older_than_days = older_than_days.max(0);
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(older_than_days)).to_rfc3339();
    let mut report = PruneReport {
        dry_run,
        older_than_days,
        ..Default::default()
    };
    let count = |state: &str| -> Result<u64> {
        Ok(store.connection().query_row(
            "SELECT COUNT(*) FROM canonical_job
             WHERE state=?1 AND finished_at IS NOT NULL AND finished_at < ?2",
            rusqlite::params![state, cutoff],
            |row| row.get::<_, i64>(0),
        )? as u64)
    };
    report.succeeded = count("succeeded")?;
    report.failed = count("failed")?;
    report.cancelled = count("cancelled")?;
    if !dry_run {
        store.connection().execute(
            "DELETE FROM canonical_job
             WHERE state IN ('succeeded','failed','cancelled')
               AND finished_at IS NOT NULL AND finished_at < ?1",
            [&cutoff],
        )?;
    }
    Ok(report)
}

pub fn stats(store: &Store) -> Result<JobStats> {
    let count = |state: &str| -> Result<u64> {
        Ok(store.connection().query_row(
            "SELECT COUNT(*) FROM canonical_job WHERE state=?1",
            [state],
            |row| row.get::<_, i64>(0),
        )? as u64)
    };
    Ok(JobStats {
        queued: count(QUEUED)?,
        running: count(RUNNING)?,
        succeeded: count(SUCCEEDED)?,
        failed: count(FAILED)?,
        cancelled: count(CANCELLED)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        (directory, store)
    }

    #[test]
    fn a_job_can_be_claimed_completed_and_read_back() {
        let (_directory, mut store) = store();
        let job = enqueue(
            &store,
            "eval.run",
            serde_json::json!({"split": "frozen"}),
            "local",
        )
        .unwrap();
        assert_eq!(job.state, QUEUED);
        let claimed = claim_next(&mut store, "test-worker").unwrap().unwrap();
        assert_eq!(claimed.job_id, job.job_id);
        assert_eq!(claimed.state, RUNNING);
        complete(&mut store, &job.job_id, serde_json::json!({"ok": true})).unwrap();
        let done = get(&store, &job.job_id).unwrap().unwrap();
        assert_eq!(done.state, SUCCEEDED);
        assert_eq!(done.result.unwrap()["ok"], true);
        // A second claim finds nothing: the update is the lock.
        assert!(claim_next(&mut store, "test-worker").unwrap().is_none());
    }

    #[test]
    fn unknown_kinds_are_rejected_at_enqueue() {
        let (_directory, store) = store();
        assert!(enqueue(&store, "shell.exec", serde_json::json!({}), "local").is_err());
    }

    #[test]
    fn cancel_is_immediate_for_queued_jobs_and_a_flag_for_running_jobs() {
        let (_directory, mut store) = store();
        let first = enqueue(&store, "maintain", serde_json::json!({}), "local").unwrap();
        let cancelled = request_cancel(&mut store, &first.job_id).unwrap();
        assert_eq!(cancelled.state, CANCELLED);
        let second = enqueue(&store, "maintain", serde_json::json!({}), "local").unwrap();
        claim_next(&mut store, "worker").unwrap();
        let flagged = request_cancel(&mut store, &second.job_id).unwrap();
        assert_eq!(flagged.state, RUNNING);
        assert!(flagged.cancel_requested);
    }

    #[test]
    fn restart_recovery_fails_running_jobs_not_queued_ones() {
        let (_directory, mut store) = store();
        enqueue(&store, "maintain", serde_json::json!({}), "local").unwrap();
        claim_next(&mut store, "worker").unwrap();
        enqueue(&store, "maintain", serde_json::json!({}), "local").unwrap();
        assert_eq!(recover(&mut store).unwrap(), 1);
        let stats = stats(&store).unwrap();
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.queued, 1);
    }

    #[test]
    fn latest_failure_and_terminal_prune_keep_audit_history_explicit() {
        let (_directory, mut store) = store();
        let done = enqueue(&store, "maintain", serde_json::json!({}), "local").unwrap();
        claim_next(&mut store, "w").unwrap();
        complete(&mut store, &done.job_id, serde_json::json!({"ok": true})).unwrap();
        let failed = enqueue(&store, "eval.run", serde_json::json!({}), "local").unwrap();
        claim_next(&mut store, "w").unwrap();
        fail(&mut store, &failed.job_id, "boom").unwrap();
        // Age both terminal rows so the default retention can see them.
        store
            .connection()
            .execute(
                "UPDATE canonical_job SET finished_at='2020-01-01T00:00:00Z'
                 WHERE state IN ('succeeded','failed')",
                [],
            )
            .unwrap();
        let latest = latest_failure(&store)
            .unwrap()
            .expect("failed job is visible");
        assert_eq!(latest.job_id, failed.job_id);
        assert_eq!(latest.error.as_deref(), Some("boom"));

        let dry = prune_terminal(&mut store, 30, true).unwrap();
        assert_eq!((dry.succeeded, dry.failed, dry.cancelled), (1, 1, 0));
        assert_eq!(
            list(&store, 10, None).unwrap().len(),
            2,
            "dry run changed nothing"
        );
        let report = prune_terminal(&mut store, 30, false).unwrap();
        assert_eq!((report.succeeded, report.failed), (1, 1));
        assert!(list(&store, 10, None).unwrap().is_empty());
        assert!(latest_failure(&store).unwrap().is_none());
    }

    #[test]
    fn set_progress_only_updates_running_jobs_without_touching_state_or_result() {
        let (_directory, mut store) = store();
        assert!(KNOWN_KINDS.contains(&"documents.import"));
        assert!(KNOWN_KINDS.contains(&"demo.load"));

        let job = enqueue(&store, "documents.import", serde_json::json!({}), "local").unwrap();
        assert!(set_progress(&store, &job.job_id, r#"{"completed":0}"#).is_err());
        assert_eq!(
            get(&store, &job.job_id)
                .unwrap()
                .unwrap()
                .progress
                .as_deref(),
            None
        );

        claim_next(&mut store, "worker").unwrap();
        let progress = r#"{"stage":"parse","completed":1,"total":4}"#;
        set_progress(&store, &job.job_id, progress).unwrap();
        let running = get(&store, &job.job_id).unwrap().unwrap();
        assert_eq!(running.state, RUNNING);
        assert_eq!(running.progress.as_deref(), Some(progress));
        assert!(running.result.is_none());

        complete(&mut store, &job.job_id, serde_json::json!({"ok": true})).unwrap();
        assert!(set_progress(&store, &job.job_id, progress).is_err());
        let done = get(&store, &job.job_id).unwrap().unwrap();
        assert_eq!(done.state, SUCCEEDED);
        assert_eq!(done.result.unwrap()["ok"], true);
    }

    #[test]
    fn fail_preserves_last_stage_progress_json() {
        let (_directory, mut store) = store();
        let job = enqueue(&store, "documents.import", serde_json::json!({}), "local").unwrap();
        claim_next(&mut store, "worker").unwrap();
        set_progress(
            &store,
            &job.job_id,
            r#"{"stage":"evidence","completed":2,"total":4}"#,
        )
        .unwrap();
        fail(&mut store, &job.job_id, "evidence write failed").unwrap();
        let failed = get(&store, &job.job_id).unwrap().unwrap();
        assert_eq!(failed.state, "failed");
        let progress: serde_json::Value =
            serde_json::from_str(failed.progress.as_deref().unwrap()).unwrap();
        assert_eq!(progress["stage"], "evidence");
    }

    #[test]
    fn import_digest_is_deterministic_sha256_hex() {
        let digest = import_digest("abc");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(digest.len(), 64);
    }

    #[test]
    fn the_per_owner_quota_is_enforced() {
        let (_directory, store) = store();
        for index in 0..MAX_PER_OWNER {
            enqueue(
                &store,
                "maintain",
                serde_json::json!({"n": index}),
                "remote-1",
            )
            .unwrap();
        }
        assert!(enqueue(&store, "maintain", serde_json::json!({}), "remote-1").is_err());
        // Another owner is unaffected.
        enqueue(&store, "maintain", serde_json::json!({}), "remote-2").unwrap();
    }
}
