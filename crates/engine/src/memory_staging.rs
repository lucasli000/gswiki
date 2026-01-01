//! [修改内容→影响范围→验证方式]
//! 记忆暂存区：批量沉淀暂存、到期结算、条目结构规范化。
//! 影响范围：HTTP /api/v1/memory/staging/*、DSH 适配器、CLI。
//! 验证方式：单元测试覆盖暂存→结算→去重→过期全流程。
//!
//! 宫殿能力的产品化实现：把零散的沉淀请求暂存起来，攒够批量或超时后统一结算，
//! 避免每条记忆都打扰用户。

use crate::{EngineError, Result, Store};
use chrono::{DateTime, Duration, Utc};
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// 暂存批阈值：攒够这些条就结算
pub const MIN_BATCH: i64 = 5;
/// 暂存过期天数：超龄强制结算
pub const MAX_AGE_DAYS: i64 = 30;
/// 单条暂存最大长度
pub const MAX_ENTRY_CHARS: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedEntry {
    pub id: String,
    pub kind: String, // preference | decision | gotcha | fact | reference
    pub content: String,
    pub subject: Option<String>,
    pub tags: Vec<String>,
    pub session_id: Option<String>,
    pub created_at: String,
    /// Which harness staged this entry.
    ///
    /// The staging area is shared, so a flush must not attribute one harness's
    /// observations to another. The entry remembers its owner.
    pub harness_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StagingStatus {
    pub pending: i64,
    pub oldest_days: f64,
    pub ready_to_flush: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FlushReport {
    pub flushed: u64,
    pub failed: u64,
    pub knowledge_ids: Vec<String>,
    pub failed_reasons: Vec<String>,
}

/// 初始化暂存表（幂等）
fn ensure_table(store: &Store) -> Result<()> {
    store.connection().execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_staging (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL CHECK (kind IN ('preference','decision','gotcha','fact','reference')),
            content TEXT NOT NULL,
            subject TEXT,
            tags TEXT NOT NULL DEFAULT '[]',
            session_id TEXT,
            harness_id TEXT,
            created_at TEXT NOT NULL,
            CHECK (length(content) <= 2000)
        );"
    )?;
    // A table created before harness ownership existed still needs the column.
    let has_column: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM pragma_table_info('memory_staging') WHERE name = 'harness_id'",
        [],
        |row| row.get(0),
    )?;
    if has_column == 0 {
        store
            .connection()
            .execute("ALTER TABLE memory_staging ADD COLUMN harness_id TEXT", [])?;
    }
    Ok(())
}

/// 提交一条暂存
pub fn stage(store: &Store, entry: StagedEntry) -> Result<String> {
    ensure_table(store)?;
    if entry.content.trim().is_empty() {
        return Err(EngineError::InvalidData("暂存内容不能为空".into()));
    }
    if entry.content.chars().count() > MAX_ENTRY_CHARS {
        return Err(EngineError::InvalidData(format!(
            "暂存内容超长（{}>{}）",
            entry.content.chars().count(),
            MAX_ENTRY_CHARS
        )));
    }
    let id = uuid::Uuid::new_v4().to_string();
    store.connection().execute(
        "INSERT INTO memory_staging(id,kind,content,subject,tags,session_id,harness_id,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            id,
            entry.kind,
            entry.content.trim(),
            entry.subject,
            serde_json::to_string(&entry.tags).unwrap_or_default(),
            entry.session_id,
            entry.harness_id,
            Utc::now().to_rfc3339()
        ],
    )?;
    Ok(id)
}

/// 查看暂存状态
pub fn status(store: &Store) -> Result<StagingStatus> {
    ensure_table(store)?;
    let (pending, oldest): (i64, Option<String>) = store.connection().query_row(
        "SELECT COUNT(*), MIN(created_at) FROM memory_staging",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let oldest_days = oldest
        .and_then(|ts| DateTime::parse_from_rfc3339(&ts).ok())
        .map(|ts| (Utc::now() - ts.with_timezone(&Utc)).num_seconds() as f64 / 86400.0)
        .unwrap_or(0.0);
    Ok(StagingStatus {
        pending,
        oldest_days,
        ready_to_flush: pending >= MIN_BATCH || oldest_days >= MAX_AGE_DAYS as f64,
    })
}

/// 结算暂存区：逐条 capture + consolidate，清空暂存表
pub fn flush(store: &mut Store, harness_id: &str) -> Result<FlushReport> {
    ensure_table(store)?;
    let entries: Vec<StagedEntry> = {
        let mut stmt = store.connection().prepare(
            "SELECT id,kind,content,subject,tags,session_id,created_at,harness_id
             FROM memory_staging ORDER BY created_at",
        )?;
        let rows = stmt.query_map([], |row| {
            let tags_json: String = row.get(4)?;
            Ok(StagedEntry {
                id: row.get(0)?,
                kind: row.get(1)?,
                content: row.get(2)?,
                subject: row.get(3)?,
                tags: serde_json::from_str(&tags_json).unwrap_or_default(),
                session_id: row.get(5)?,
                created_at: row.get(6)?,
                harness_id: row.get(7)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };

    let mut report = FlushReport {
        flushed: 0,
        failed: 0,
        knowledge_ids: vec![],
        failed_reasons: vec![],
    };
    let mut settled: Vec<String> = Vec::new();

    for entry in &entries {
        // Each entry keeps its own owner: a flush must not attribute one harness's
        // observations to the harness that happened to trigger it.
        let owner = entry
            .harness_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(harness_id);
        // 逐条 capture → consolidate
        match crate::memory::capture_and_promote(store, owner, entry) {
            Ok(knowledge_id) => {
                report.flushed += 1;
                report.knowledge_ids.push(knowledge_id);
                settled.push(entry.id.clone());

                // 晋升后才有真实 knowledge_id，此时标记记忆类型才有意义：
                // 标记的是知识对象，不是 staging 临时行。
                let kind = crate::memory_kind::MemoryKind::from_capture_kind(&entry.kind);
                crate::memory_kind::mark_kind(
                    store,
                    &report.knowledge_ids[report.knowledge_ids.len() - 1],
                    kind,
                    Some(&entry.kind),
                    entry.session_id.as_deref(),
                    0.8,
                )?;
            }
            Err(e) => {
                report.failed += 1;
                report.failed_reasons.push(format!("{}: {}", entry.id, e));
                // 失败条目保留在暂存区，等待重试；直接删除会静默丢数据。
            }
        }
    }

    // 只删除已成功结算的条目；失败条目保留以便重试。
    for id in &settled {
        store
            .connection()
            .execute("DELETE FROM memory_staging WHERE id = ?1", [id])?;
    }
    Ok(report)
}

/// 过期清理（只删不结算）
pub fn expire_old(store: &Store, max_age_days: i64) -> Result<u64> {
    ensure_table(store)?;
    let cutoff = (Utc::now() - Duration::days(max_age_days.max(1))).to_rfc3339();
    let removed = store.connection().execute(
        "DELETE FROM memory_staging WHERE created_at < ?1",
        [&cutoff],
    )?;
    Ok(removed as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        (dir, s)
    }

    fn entry(kind: &str, content: &str) -> StagedEntry {
        StagedEntry {
            id: String::new(),
            kind: kind.into(),
            content: content.into(),
            subject: None,
            tags: vec![],
            session_id: None,
            created_at: String::new(),
            harness_id: None,
        }
    }

    #[test]
    fn staging_cycle() {
        let (_d, store) = store();
        let id = stage(&store, entry("fact", "测试记忆条目")).unwrap();
        assert!(!id.is_empty());
        let st = status(&store).unwrap();
        assert_eq!(st.pending, 1);
        assert!(!st.ready_to_flush);
    }

    #[test]
    fn flush_keeps_each_entries_own_harness() {
        // The staging area is shared, so a flush must not attribute one harness's
        // observations to the harness that happened to trigger it.
        let (_d, mut store) = store();
        let mut mine = entry("fact", "来自 dsh 的观察");
        mine.harness_id = Some("dsh".into());
        stage(&store, mine).unwrap();
        let mut theirs = entry("fact", "来自 cursor 的观察");
        theirs.harness_id = Some("cursor".into());
        stage(&store, theirs).unwrap();

        let report = flush(&mut store, "dsh").unwrap();
        assert_eq!(report.flushed, 2);

        let owners: Vec<String> = store
            .connection()
            .prepare("SELECT DISTINCT harness_id FROM canonical_capture ORDER BY harness_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            owners,
            vec!["cursor".to_string(), "dsh".to_string()],
            "each observation must keep its own harness"
        );
    }

    #[test]
    fn flush_clears_staging() {
        let (_d, mut store) = store();
        for i in 0..3 {
            stage(&store, entry("fact", &format!("条目 {}", i))).unwrap();
        }
        let st = status(&store).unwrap();
        assert_eq!(st.pending, 3);
        let _ = flush(&mut store, "test");
        let st = status(&store).unwrap();
        assert_eq!(st.pending, 0);
    }

    #[test]
    fn flush_keeps_entries_it_could_not_promote() {
        // The flush used to delete every staged row after the attempt, so a failed
        // promotion silently destroyed the observation. A whitespace-only body passes
        // the staging check but fails Canonical validation, which is the failure path.
        let (_d, mut store) = store();
        stage(&store, entry("fact", "正常条目")).unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO memory_staging(id,kind,content,subject,tags,session_id,created_at)
                 VALUES ('stg_bad','fact',' ',NULL,'[]',NULL,'2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();

        let report = flush(&mut store, "test").unwrap();
        assert_eq!(report.flushed, 1, "the valid entry must be promoted");
        assert_eq!(report.failed, 1, "the invalid entry must be reported");
        assert!(!report.failed_reasons.is_empty());

        let pending = status(&store).unwrap().pending;
        assert_eq!(pending, 1, "the failed entry must survive for a retry");
    }

    #[test]
    fn flushed_object_carries_a_memory_kind() {
        let (_d, mut store) = store();
        stage(&store, entry("preference", "用户偏好简洁输出")).unwrap();
        let report = flush(&mut store, "test").unwrap();
        assert_eq!(report.flushed, 1);
        let knowledge_id = report.knowledge_ids.first().unwrap();
        let kind: String = store
            .connection()
            .query_row(
                "SELECT memory_kind FROM canonical_memory_kind WHERE knowledge_id = ?1",
                rusqlite::params![knowledge_id],
                |row| row.get(0),
            )
            .unwrap();
        // A preference is an episodic memory: an event the user corrected or stated.
        assert_eq!(kind, "episodic");
    }

    #[test]
    fn overlength_rejected() {
        let (_d, store) = store();
        let long = "x".repeat(600);
        assert!(stage(&store, entry("fact", &long)).is_err());
    }
}
