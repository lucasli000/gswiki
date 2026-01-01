//! [修改内容→影响范围→验证方式]
//! 用户反馈的持久化：接收 harness / Web UI 的反馈，写入 canonical_feedback。
//! 影响范围：HTTP /api/v1/feedback、CLI feedback 列表、诊断面板。
//! 验证方式：单元测试断言写入后可读回、状态可流转、内容不被静默丢弃。
//!
//! 第一性原理：反馈是外部记忆系统的负信号入口。没有持久化，
//! "收到反馈"就只是一句回执，Agent 的错误行为无法被系统性纠正。

use crate::{Result, Store};
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// 反馈状态机：open → triaged → resolved / rejected
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackStatus {
    Open,
    Triaged,
    Resolved,
    Rejected,
}

impl FeedbackStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Triaged => "triaged",
            Self::Resolved => "resolved",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "triaged" => Some(Self::Triaged),
            "resolved" => Some(Self::Resolved),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackInput {
    pub harness_id: String,
    pub feedback_type: String,
    pub rating: i64,
    pub content: String,
    pub source_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackRecord {
    pub feedback_id: String,
    pub harness_id: String,
    pub feedback_type: String,
    pub rating: i64,
    pub content: String,
    pub source_ref: Option<String>,
    pub status: String,
    pub created_at: String,
}

/// 反馈内容上限：防止一段日志把库撑爆，同时保留排障所需的上下文。
pub const MAX_CONTENT_CHARS: usize = 4000;
/// 反馈类型白名单长度上限
pub const MAX_TYPE_CHARS: usize = 64;

fn ensure_table(store: &Store) -> Result<()> {
    store.connection().execute_batch(
        "CREATE TABLE IF NOT EXISTS canonical_feedback (
            feedback_id TEXT PRIMARY KEY,
            harness_id TEXT NOT NULL DEFAULT 'unknown',
            feedback_type TEXT NOT NULL DEFAULT 'general',
            rating INTEGER NOT NULL DEFAULT 0,
            content TEXT NOT NULL DEFAULT '',
            source_ref TEXT,
            status TEXT NOT NULL DEFAULT 'open',
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS feedback_created
        ON canonical_feedback(created_at);
        CREATE INDEX IF NOT EXISTS feedback_status
        ON canonical_feedback(status,created_at);",
    )?;
    Ok(())
}

/// 记录一条反馈。返回真实落库的 feedback_id。
pub fn record(store: &Store, input: FeedbackInput) -> Result<FeedbackRecord> {
    ensure_table(store)?;
    let harness_id = if input.harness_id.trim().is_empty() {
        "unknown".to_owned()
    } else {
        input.harness_id.trim().chars().take(80).collect()
    };
    let feedback_type = if input.feedback_type.trim().is_empty() {
        "general".to_owned()
    } else {
        input
            .feedback_type
            .trim()
            .chars()
            .take(MAX_TYPE_CHARS)
            .collect()
    };
    let content: String = input.content.chars().take(MAX_CONTENT_CHARS).collect();
    let rating = input.rating.clamp(-5, 5);
    let feedback_id = uuid::Uuid::new_v4().to_string();
    let created_at = chrono::Utc::now().to_rfc3339();

    store.connection().execute(
        "INSERT INTO canonical_feedback(
            feedback_id,harness_id,feedback_type,rating,content,source_ref,status,created_at
         ) VALUES (?1,?2,?3,?4,?5,?6,'open',?7)",
        params![
            feedback_id,
            harness_id,
            feedback_type,
            rating,
            content,
            input.source_ref,
            created_at
        ],
    )?;

    Ok(FeedbackRecord {
        feedback_id,
        harness_id,
        feedback_type,
        rating,
        content,
        source_ref: input.source_ref,
        status: FeedbackStatus::Open.as_str().to_owned(),
        created_at,
    })
}

/// 列出反馈，新est first。
pub fn list(store: &Store, status: Option<&str>, limit: usize) -> Result<Vec<FeedbackRecord>> {
    ensure_table(store)?;
    let filter = status.unwrap_or("");
    let mut statement = store.connection().prepare(
        "SELECT feedback_id,harness_id,feedback_type,rating,content,source_ref,status,created_at
         FROM canonical_feedback
         WHERE (?1 = '' OR status = ?1)
         ORDER BY created_at DESC
         LIMIT ?2",
    )?;
    let rows = statement.query_map(params![filter, limit.min(1000) as i64], |row| {
        Ok(FeedbackRecord {
            feedback_id: row.get(0)?,
            harness_id: row.get(1)?,
            feedback_type: row.get(2)?,
            rating: row.get(3)?,
            content: row.get(4)?,
            source_ref: row.get(5)?,
            status: row.get(6)?,
            created_at: row.get(7)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// 反馈计数，按状态分组。
pub fn counts(store: &Store) -> Result<Vec<(String, i64)>> {
    ensure_table(store)?;
    let mut statement = store
        .connection()
        .prepare("SELECT status, COUNT(*) FROM canonical_feedback GROUP BY status")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// 流转状态。只允许 open → triaged → resolved/rejected，
/// 避免终态被反复改写丢掉处理历史。
pub fn set_status(store: &Store, feedback_id: &str, next: FeedbackStatus) -> Result<bool> {
    ensure_table(store)?;
    let current: Option<String> = store
        .connection()
        .query_row(
            "SELECT status FROM canonical_feedback WHERE feedback_id = ?1",
            [feedback_id],
            |row| row.get(0),
        )
        .ok();
    let Some(current) = current else {
        return Ok(false);
    };
    let allowed = match FeedbackStatus::parse(&current) {
        Some(FeedbackStatus::Open) => matches!(
            next,
            FeedbackStatus::Triaged | FeedbackStatus::Resolved | FeedbackStatus::Rejected
        ),
        Some(FeedbackStatus::Triaged) => {
            matches!(next, FeedbackStatus::Resolved | FeedbackStatus::Rejected)
        }
        _ => false,
    };
    if !allowed {
        return Ok(false);
    }
    let changed = store.connection().execute(
        "UPDATE canonical_feedback SET status = ?2 WHERE feedback_id = ?1",
        params![feedback_id, next.as_str()],
    )?;
    Ok(changed > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        (dir, s)
    }

    fn input(content: &str) -> FeedbackInput {
        FeedbackInput {
            harness_id: "dsh".into(),
            feedback_type: "bug".into(),
            rating: -1,
            content: content.into(),
            source_ref: Some("session-1".into()),
        }
    }

    #[test]
    fn feedback_is_persisted_and_readable() {
        let (_d, store) = store();
        let record = record(&store, input("注入串了缓存")).unwrap();
        assert!(!record.feedback_id.is_empty());
        let items = list(&store, None, 10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].content, "注入串了缓存");
        assert_eq!(items[0].status, "open");
    }

    #[test]
    fn empty_input_still_creates_a_row() {
        let (_d, store) = store();
        let mut payload = input("");
        payload.harness_id = String::new();
        payload.feedback_type = String::new();
        record(&store, payload).unwrap();
        let items = list(&store, None, 10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].harness_id, "unknown");
        assert_eq!(items[0].feedback_type, "general");
    }

    #[test]
    fn status_flow_is_enforced() {
        let (_d, store) = store();
        let record = record(&store, input("x")).unwrap();
        assert!(set_status(&store, &record.feedback_id, FeedbackStatus::Triaged).unwrap());
        assert!(set_status(&store, &record.feedback_id, FeedbackStatus::Resolved).unwrap());
        // 终态不可再流转
        assert!(!set_status(&store, &record.feedback_id, FeedbackStatus::Triaged).unwrap());
        let items = list(&store, Some("resolved"), 10).unwrap();
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn counts_group_by_status() {
        let (_d, store) = store();
        record(&store, input("a")).unwrap();
        record(&store, input("b")).unwrap();
        let counts = counts(&store).unwrap();
        let open = counts
            .iter()
            .find(|(status, _)| status == "open")
            .map(|(_, count)| *count)
            .unwrap_or(0);
        assert_eq!(open, 2);
    }
}
