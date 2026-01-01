//! [修改内容→影响范围→验证方式]
//! 记忆类型系统：语义/情景/行为三分类，是 LLM 外部记忆的底层模型。
//! 影响范围：memory_inject、capture、consolidate、recall、HTTP API。
//! 验证方式：单元测试 + 集成测试覆盖分类→存储→检索全流程。
//!
//! 第一性原理：LLM 的外部记忆有三种类型（Tulving 1972）：
//! - Semantic（语义）：事实、概念、关系 → Canonical Graph 已有
//! - Episodic（情景）：事件、对话、纠正 → 之前缺失
//! - Procedural（程序）：技能、工具、流程 → skill 目录已有
//!
//! 情景记忆的特征：有时间、有情境、有情感色彩（用户纠正 > 事实陈述）。
//! 之前 capture 的 kind 被丢弃，全部变成 concept/topic — 三类记忆无法区分。

use crate::{EngineError, Result, Store};
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// 记忆三分类（对应 LLM 外部记忆理论）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// 语义记忆：事实、概念、客观知识
    Semantic,
    /// 情景记忆：事件、对话、用户纠正、经验教训
    Episodic,
    /// 程序记忆：操作流程、技能、工具用法
    Procedural,
}

impl MemoryKind {
    /// 从 capture kind 推断记忆类型
    pub fn from_capture_kind(kind: &str) -> Self {
        match kind {
            "preference" | "decision" => Self::Episodic,
            "gotcha" => Self::Procedural,
            _ => Self::Semantic,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Semantic => "semantic",
            Self::Episodic => "episodic",
            Self::Procedural => "procedural",
        }
    }

    /// 检索权重：情景记忆在行为类查询中权重更高
    pub fn relevance_weight(&self, query_has_behavioral_intent: bool) -> f64 {
        match self {
            Self::Episodic if query_has_behavioral_intent => 1.3,
            Self::Episodic => 1.0,
            Self::Procedural => 1.1,
            Self::Semantic => 1.0,
        }
    }
}

/// 情景记忆事件（区别于语义知识）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodicEvent {
    pub knowledge_id: String,
    pub kind: MemoryKind,
    pub content: String,
    pub subject: Option<String>,
    pub occurred_at: String,
    pub session_id: Option<String>,
    pub confidence: f64,
}

/// 初始化记忆类型表（幂等）
pub fn ensure_table(store: &Store) -> Result<()> {
    store.connection().execute_batch(
        "CREATE TABLE IF NOT EXISTS canonical_memory_kind (
            knowledge_id TEXT PRIMARY KEY,
            memory_kind TEXT NOT NULL CHECK (memory_kind IN ('semantic','episodic','procedural')),
            source_kind TEXT,
            session_id TEXT,
            occurred_at TEXT NOT NULL,
            confidence REAL NOT NULL DEFAULT 0.8
           );
        CREATE INDEX IF NOT EXISTS memory_kind_idx ON canonical_memory_kind(memory_kind);
        CREATE INDEX IF NOT EXISTS memory_kind_time ON canonical_memory_kind(occurred_at);",
    )?;
    Ok(())
}

/// 标记记忆类型（幂等）
///
/// knowledge_id 必须指向已存在的知识对象。本表没有外键约束，历史上曾因此留下
/// 指向不存在对象的孤儿行（2026-12 技能目录同步残留 113 条），写入侧必须自己
/// 挡住悬空引用。
pub fn mark_kind(
    store: &Store,
    knowledge_id: &str,
    kind: MemoryKind,
    source_kind: Option<&str>,
    session_id: Option<&str>,
    confidence: f64,
) -> Result<()> {
    ensure_table(store)?;
    let exists: bool = store.connection().query_row(
        "SELECT EXISTS(SELECT 1 FROM knowledge_object WHERE knowledge_id = ?1)",
        [knowledge_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(EngineError::InvalidData(format!(
            "记忆分类指向不存在的知识对象: {knowledge_id}"
        )));
    }
    store.connection().execute(
        "INSERT INTO canonical_memory_kind(knowledge_id, memory_kind, source_kind, session_id, occurred_at, confidence)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(knowledge_id) DO UPDATE SET
            memory_kind = excluded.memory_kind,
            source_kind = excluded.source_kind,
            session_id = excluded.session_id,
            confidence = excluded.confidence",
        params![
            knowledge_id,
            kind.as_str(),
            source_kind,
            session_id,
            chrono::Utc::now().to_rfc3339(),
            confidence
        ],
    )?;
    // The kind participates in retrieval, so a cached lookup that predates this
    // classification must not be served again.
    crate::store::note_write();
    Ok(())
}

/// 按记忆类型检索（用于 kind-aware 注入）
pub fn get_kind(store: &Store, knowledge_id: &str) -> Result<Option<MemoryKind>> {
    ensure_table(store)?;
    let kind: Option<String> = store
        .connection()
        .query_row(
            "SELECT memory_kind FROM canonical_memory_kind WHERE knowledge_id = ?1",
            [knowledge_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(kind.and_then(|k| match k.as_str() {
        "semantic" => Some(MemoryKind::Semantic),
        "episodic" => Some(MemoryKind::Episodic),
        "procedural" => Some(MemoryKind::Procedural),
        _ => None,
    }))
}

/// 情景记忆检索：按时间窗口取最近的事件
pub fn recent_episodic(
    store: &Store,
    session_id: Option<&str>,
    limit: usize,
    days: u32,
) -> Result<Vec<EpisodicEvent>> {
    ensure_table(store)?;
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(days as i64)).to_rfc3339();
    // session 过滤必须下推到 SQL：先取全局最新 N 条再在 Rust 侧过滤，会让
    // 不在最近五条里的会话静默拿到空的会话上下文——不是「没记忆」，是查错了范围。
    let mut statement = store.connection().prepare(
        "SELECT mk.knowledge_id, mk.memory_kind, mk.source_kind, mk.session_id,
                mk.occurred_at, mk.confidence,
                COALESCE(json_extract(kr.payload_json,'$.value.claim_text'),
                         json_extract(kr.payload_json,'$.value.name'),'') AS content
         FROM canonical_memory_kind mk
         JOIN knowledge_object ko ON ko.knowledge_id = mk.knowledge_id AND ko.state = 'active'
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE mk.occurred_at >= ?1
           AND (?3 IS NULL OR mk.session_id = ?3)
         ORDER BY mk.occurred_at DESC
         LIMIT ?2",
    )?;
    let rows = statement.query_map(params![cutoff, limit as i64, session_id], |row| {
        let kind_str: String = row.get(1)?;
        Ok(EpisodicEvent {
            knowledge_id: row.get(0)?,
            kind: match kind_str.as_str() {
                "episodic" => MemoryKind::Episodic,
                "procedural" => MemoryKind::Procedural,
                _ => MemoryKind::Semantic,
            },
            content: row.get(6)?,
            subject: row.get(2)?,
            occurred_at: row.get(4)?,
            session_id: row.get(3)?,
            confidence: row.get(5)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// 批量标记 capture 为记忆类型（从 canonical_capture 回填）
pub fn backfill_from_captures(store: &Store) -> Result<u64> {
    ensure_table(store)?;
    let mut count = 0_u64;
    let rows: Vec<(String, String, Option<String>, Option<String>)> = {
        let mut stmt = store
            .connection()
            .prepare("SELECT knowledge_id, kind, subject, session_id FROM canonical_capture WHERE EXISTS(SELECT 1 FROM knowledge_object ko WHERE ko.knowledge_id = canonical_capture.knowledge_id)")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (knowledge_id, capture_kind, _subject, session_id) in rows {
        let kind = MemoryKind::from_capture_kind(&capture_kind);
        mark_kind(
            store,
            &knowledge_id,
            kind,
            Some(&capture_kind),
            session_id.as_deref(),
            0.8,
        )?;
        count += 1;
    }
    Ok(count)
}

use rusqlite::OptionalExtension;

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        (dir, s)
    }

    /// 发布一个最小知识对象，供需要真实 knowledge_id 的测试使用。
    fn publish_object(store: &mut Store, id: &str) {
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };
        let id = KnowledgeId::from_value(id.to_string()).unwrap();
        let key = format!("test-{id}");
        CanonicalEngine::new(store)
            .publish(
                id,
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some("test".into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", &key),
            )
            .unwrap();
    }

    #[test]
    fn kind_classification() {
        assert_eq!(
            MemoryKind::from_capture_kind("preference"),
            MemoryKind::Episodic
        );
        assert_eq!(
            MemoryKind::from_capture_kind("decision"),
            MemoryKind::Episodic
        );
        assert_eq!(
            MemoryKind::from_capture_kind("gotcha"),
            MemoryKind::Procedural
        );
        assert_eq!(MemoryKind::from_capture_kind("fact"), MemoryKind::Semantic);
    }

    #[test]
    fn mark_and_get_kind() {
        let (_d, mut store) = store();
        publish_object(&mut store, "kno_test_kind_001");
        mark_kind(
            &store,
            "kno_test_kind_001",
            MemoryKind::Episodic,
            Some("preference"),
            Some("sess1"),
            0.9,
        )
        .unwrap();
        let kind = get_kind(&store, "kno_test_kind_001").unwrap();
        assert_eq!(kind, Some(MemoryKind::Episodic));
    }

    #[test]
    fn recent_episodic_scopes_session_in_sql_not_after_limit() {
        // 回归：会话过滤曾在 Rust 侧做——先取全局最新 5 条再 filter，
        // 不在最近五条里的会话静默拿到空结果（「没记忆」是假象）。
        let (_d, mut store) = store();
        publish_object(&mut store, "kno_session_b");
        mark_kind(
            &store,
            "kno_session_b",
            MemoryKind::Episodic,
            Some("decision"),
            Some("sess-b"),
            0.9,
        )
        .unwrap();
        // B 的事件更早（仍在七天窗口内）
        store
            .connection()
            .execute(
                "UPDATE canonical_memory_kind SET occurred_at = ?1
                 WHERE knowledge_id = 'kno_session_b'",
                params![(chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339()],
            )
            .unwrap();
        for i in 0..5 {
            let id = format!("kno_session_a_{i}");
            publish_object(&mut store, &id);
            mark_kind(
                &store,
                &id,
                MemoryKind::Episodic,
                Some("decision"),
                Some("sess-a"),
                0.9,
            )
            .unwrap();
        }
        let events = recent_episodic(&store, Some("sess-b"), 5, 7).unwrap();
        assert_eq!(events.len(), 1, "B 会话应命中自己那条更早的事件");
        assert_eq!(events[0].knowledge_id, "kno_session_b");
        // 不传会话时保持全局语义
        assert_eq!(recent_episodic(&store, None, 5, 7).unwrap().len(), 5);
    }

    /// 悬空引用必须在写入侧被挡住：2026-12 曾留下 113 条指向不存在对象的孤儿行。
    #[test]
    fn mark_kind_rejects_dangling_reference() {
        let (_d, store) = store();
        let outcome = mark_kind(
            &store,
            "kno_never_created",
            MemoryKind::Procedural,
            Some("skill_catalog"),
            None,
            0.8,
        );
        assert!(matches!(outcome, Err(EngineError::InvalidData(_))));
        // 被拒的写入不得留下任何行，否则孤儿只是换了一种形态。
        let count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_memory_kind WHERE knowledge_id = 'kno_never_created'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn episodic_relevance_weight() {
        let kind = MemoryKind::Episodic;
        assert_eq!(kind.relevance_weight(true), 1.3);
        assert_eq!(kind.relevance_weight(false), 1.0);
    }

    #[test]
    fn backfill_from_captures_works() {
        let (_d, mut store) = store();
        // 创建 knowledge_object
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
        };
        let id = KnowledgeId::from_value("kno_test_backfill_001".to_string()).unwrap();
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some("test".into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", "bf-1"),
            )
            .unwrap();
        // 插入 capture（knowledge_id 必须非 NULL）
        store.connection().execute(
            "INSERT INTO canonical_capture(capture_id, harness_id, kind, content, normalized, knowledge_id, created_at, updated_at)
             VALUES ('cap_1', 'test', 'preference', 'test content', 'test content', 'kno_test_backfill_001', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        let count = backfill_from_captures(&store).unwrap();
        assert!(count >= 1);
    }
}
