//! [修改内容→影响范围→验证方式]
//! SM2 记忆状态与不可变复习事件独立于 Canonical 知识修订，不改写知识真值。
//! 复习写入由调用方显式执行；单元测试覆盖调度、低质量重置与到期读取。

use crate::{EngineError, Result, Store};
use chrono::{Duration, Utc};
use gswiki_domain::KnowledgeId;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::Digest;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryState {
    pub knowledge_id: KnowledgeId,
    pub ease: f64,
    pub interval_days: u32,
    pub repetitions: u32,
    pub due_at: String,
    pub last_reviewed_at: Option<String>,
    pub last_quality: Option<u8>,
    pub importance: f64,
    pub review_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DueMemory {
    pub knowledge_id: KnowledgeId,
    pub title: String,
    pub state: MemoryState,
}

#[derive(Debug)]
pub struct MemoryService<'a> {
    store: &'a Store,
}

impl<'a> MemoryService<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store }
    }

    pub fn state(&self, knowledge_id: &KnowledgeId) -> Result<Option<MemoryState>> {
        self.store
            .connection()
            .query_row(
                "SELECT knowledge_id,ease,interval_days,repetitions,due_at,last_reviewed_at,
                        last_quality,importance,review_count
                 FROM canonical_memory_state WHERE knowledge_id=?1",
                [knowledge_id.as_str()],
                memory_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn due(&self, limit: u32) -> Result<Vec<DueMemory>> {
        if !(1..=50).contains(&limit) {
            return Err(EngineError::InvalidData(
                "memory limit must be 1..=50".into(),
            ));
        }
        let now = Utc::now().to_rfc3339();
        let mut statement = self.store.connection().prepare(
            "SELECT ms.knowledge_id,ms.ease,ms.interval_days,ms.repetitions,ms.due_at,
                    ms.last_reviewed_at,ms.last_quality,ms.importance,ms.review_count,
                    COALESCE(json_extract(kr.payload_json,'$.value.name'),
                             json_extract(kr.payload_json,'$.value.claim_text'),
                             json_extract(kr.payload_json,'$.value.relation.predicate_id'),'') AS title
             FROM canonical_memory_state ms
             JOIN knowledge_object ko ON ko.knowledge_id=ms.knowledge_id AND ko.state='active'
             JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision
             WHERE ms.due_at<=?1
             ORDER BY ms.due_at,ms.importance DESC,ms.knowledge_id LIMIT ?2",
        )?;
        let rows = statement.query_map(params![now, limit], |row| {
            let state = memory_from_row(row)?;
            Ok(DueMemory {
                knowledge_id: state.knowledge_id.clone(),
                title: row.get(9)?,
                state,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }
}

/// Record that a Harness actually read these knowledge objects.
///
/// Recall is a retrieval signal, not a review: touching a row creates its
/// memory state with `due_at = now` so it enters the review queue, but it does
/// not move the SM2 interval. Without this seed the review queue stays empty
/// forever and spaced repetition never runs.
pub fn record_access(
    store: &mut Store,
    knowledge_ids: &[KnowledgeId],
    harness_id: &str,
) -> Result<u64> {
    if knowledge_ids.is_empty() {
        return Ok(0);
    }
    let harness = if harness_id.trim().is_empty() {
        "unknown"
    } else {
        harness_id
    };
    let now = Utc::now().to_rfc3339();
    let transaction = store.connection_mut().transaction()?;
    let mut recorded = 0_u64;
    for knowledge_id in knowledge_ids {
        let active: Option<String> = transaction
            .query_row(
                "SELECT knowledge_id FROM knowledge_object WHERE knowledge_id=?1 AND state='active'",
                [knowledge_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if active.is_none() {
            continue;
        }
        let changed = transaction.execute(
            "INSERT INTO canonical_memory_state(
                knowledge_id,ease,interval_days,repetitions,due_at,last_reviewed_at,last_quality,
                importance,review_count,access_count,last_accessed_at,last_harness_id,created_at,updated_at
             ) VALUES (?1,2.5,0,0,?2,NULL,NULL,0.5,0,1,?2,?3,?2,?2)
             ON CONFLICT(knowledge_id) DO UPDATE SET
                access_count=access_count+1,
                last_accessed_at=?2,
                last_harness_id=?3,
                updated_at=?2",
            params![knowledge_id.as_str(), now, harness],
        )?;
        recorded += changed as u64;
    }
    // Access is a retrieval signal, not an SM2 review. Recording it in
    // canonical_memory_event would corrupt the review history, so the counter
    // lives on the state row and only real reviews advance the interval.
    transaction.commit()?;
    Ok(recorded)
}

/// 暂存条目 → capture → 立即 promote（批量结算路径）
pub fn capture_and_promote(
    store: &mut Store,
    harness_id: &str,
    entry: &crate::memory_staging::StagedEntry,
) -> Result<String> {
    let now = Utc::now().to_rfc3339();
    let normalized = entry.content.trim().to_owned();
    // capture
    let capture_id = uuid::Uuid::new_v4().to_string();
    store.connection().execute(
        "INSERT INTO canonical_capture(
            capture_id,harness_id,session_id,kind,content,normalized,subject,tags,
            source_ref,confidence,status,corroborations,created_at,updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'staging',0.8,'pending',1,?9,?9)
         ON CONFLICT(harness_id,kind,normalized) WHERE status IN ('pending','promoted')
         DO UPDATE SET corroborations=corroborations+1, updated_at=excluded.updated_at",
        params![
            capture_id,
            harness_id,
            entry.session_id,
            entry.kind,
            entry.content,
            normalized,
            entry.subject,
            serde_json::to_string(&entry.tags).unwrap_or_default(),
            now
        ],
    )?;
    // promote: 发布为 canonical object
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
    };
    let hash = hex::encode(sha2::Sha256::digest(normalized.as_bytes()));
    let knowledge_id = KnowledgeId::from_value(format!("kno_capture_{}", &hash[..24]))
        .map_err(EngineError::InvalidData)?;
    let payload = CanonicalPayload::Assertion(AssertionPayload {
        form: AssertionForm::Claim,
        claim_text: Some(entry.content.clone()),
        relation: None,
        valid: ValidInterval::unknown(),
    });
    let existing = CanonicalEngine::new(store).load(&knowledge_id).ok();
    let expected = existing.and_then(|o| o.head_revision);
    let control = CommandControl::new("staging-flush", "promote", &hash);
    CanonicalEngine::new(store).publish(knowledge_id.clone(), payload, expected, control)?;
    // 更新 capture 状态
    store.connection().execute(
        "UPDATE canonical_capture SET status='promoted', knowledge_id=?2
         WHERE capture_id=?1 OR (harness_id=?3 AND kind=?4 AND normalized=?5 AND status='pending')",
        params![
            capture_id,
            knowledge_id.as_str(),
            harness_id,
            entry.kind,
            normalized
        ],
    )?;
    Ok(knowledge_id.as_str().to_owned())
}

pub fn review_memory(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    quality: u8,
    harness_id: &str,
    importance: Option<f64>,
) -> Result<MemoryState> {
    if quality > 5 {
        return Err(EngineError::InvalidData(
            "memory quality must be 0..=5".into(),
        ));
    }
    if harness_id.trim().is_empty() || harness_id.chars().count() > 80 {
        return Err(EngineError::InvalidData(
            "harness_id must contain 1..=80 characters".into(),
        ));
    }
    if importance.is_some_and(|value| !(0.0..=1.0).contains(&value)) {
        return Err(EngineError::InvalidData("importance must be 0..=1".into()));
    }
    let previous = MemoryService::new(store)
        .state(knowledge_id)?
        .unwrap_or(MemoryState {
            knowledge_id: knowledge_id.clone(),
            ease: 2.5,
            interval_days: 0,
            repetitions: 0,
            due_at: Utc::now().to_rfc3339(),
            last_reviewed_at: None,
            last_quality: None,
            importance: 0.5,
            review_count: 0,
        });
    let ease = (previous.ease + 0.1
        - (5.0 - f64::from(quality)) * (0.08 + (5.0 - f64::from(quality)) * 0.02))
        .max(1.3);
    let (interval_days, repetitions) = if quality < 3 {
        (1, 0)
    } else {
        let interval = match previous.repetitions {
            0 => 1,
            1 => 6,
            _ => ((f64::from(previous.interval_days) * ease).round() as u32).max(1),
        };
        (interval, previous.repetitions + 1)
    };
    let now = Utc::now();
    let next = MemoryState {
        knowledge_id: knowledge_id.clone(),
        ease,
        interval_days,
        repetitions,
        due_at: (now + Duration::days(i64::from(interval_days))).to_rfc3339(),
        last_reviewed_at: Some(now.to_rfc3339()),
        last_quality: Some(quality),
        importance: importance.unwrap_or(previous.importance),
        review_count: previous.review_count + 1,
    };
    let event_id = uuid::Uuid::new_v4().to_string();
    let transaction = store.connection_mut().transaction()?;
    let active: Option<String> = transaction
        .query_row(
            "SELECT knowledge_id FROM knowledge_object WHERE knowledge_id=?1 AND state='active'",
            [knowledge_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    if active.is_none() {
        return Err(EngineError::NotFound(format!(
            "active knowledge {knowledge_id}"
        )));
    }
    transaction.execute(
        "INSERT INTO canonical_memory_state(
            knowledge_id,ease,interval_days,repetitions,due_at,last_reviewed_at,last_quality,
            importance,review_count,created_at,updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(knowledge_id) DO UPDATE SET
            ease=excluded.ease,interval_days=excluded.interval_days,
            repetitions=excluded.repetitions,due_at=excluded.due_at,
            last_reviewed_at=excluded.last_reviewed_at,last_quality=excluded.last_quality,
            importance=excluded.importance,review_count=excluded.review_count,
            updated_at=excluded.updated_at",
        params![
            next.knowledge_id.as_str(),
            next.ease,
            next.interval_days,
            next.repetitions,
            next.due_at,
            next.last_reviewed_at,
            next.last_quality,
            next.importance,
            next.review_count as i64,
            now.to_rfc3339(),
            now.to_rfc3339()
        ],
    )?;
    transaction.execute(
        "INSERT INTO canonical_memory_event(
            event_id,knowledge_id,harness_id,quality,previous_ease,next_ease,
            previous_interval_days,next_interval_days,reviewed_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            event_id,
            knowledge_id.as_str(),
            harness_id,
            quality,
            previous.ease,
            next.ease,
            previous.interval_days,
            next.interval_days,
            now.to_rfc3339()
        ],
    )?;
    transaction.commit()?;
    // The review moved the due date and importance, both of which shape what the
    // next injection surfaces.
    crate::store::note_write();
    Ok(next)
}

fn memory_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryState> {
    let raw_id: String = row.get(0)?;
    let knowledge_id = KnowledgeId::from_value(&raw_id).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            raw_id.len(),
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        )
    })?;
    Ok(MemoryState {
        knowledge_id,
        ease: row.get(1)?,
        interval_days: row.get(2)?,
        repetitions: row.get(3)?,
        due_at: row.get(4)?,
        last_reviewed_at: row.get(5)?,
        last_quality: row.get(6)?,
        importance: row.get(7)?,
        review_count: row.get::<_, i64>(8)? as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::CanonicalPayload;

    #[test]
    fn sm2_progresses_and_resets() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let id = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "Memory".into(),
                    aliases: vec![],
                    summary: "SM2".into(),
                },
                None,
                CommandControl::new("test", "publish", "memory-publish"),
            )
            .unwrap();
        let first = review_memory(&mut store, &id, 5, "test-harness", Some(0.8)).unwrap();
        assert_eq!(first.interval_days, 1);
        assert_eq!(first.repetitions, 1);
        assert_eq!(first.importance, 0.8);
        let second = review_memory(&mut store, &id, 5, "test-harness", None).unwrap();
        assert_eq!(second.interval_days, 6);
        assert_eq!(second.repetitions, 2);
        let reset = review_memory(&mut store, &id, 2, "test-harness", None).unwrap();
        assert_eq!(reset.interval_days, 1);
        assert_eq!(reset.repetitions, 0);
        assert_eq!(reset.review_count, 3);
    }

    #[test]
    fn record_access_persists_harness() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let id = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "Access".into(),
                    aliases: vec![],
                    summary: "access fixture".into(),
                },
                None,
                CommandControl::new("test", "publish", "access-publish"),
            )
            .unwrap();

        let recorded = record_access(&mut store, std::slice::from_ref(&id), "mcp:test").unwrap();
        assert_eq!(recorded, 1);
        let harness: String = store
            .connection()
            .query_row(
                "SELECT last_harness_id FROM canonical_memory_state WHERE knowledge_id=?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(harness, "mcp:test");

        // 再次访问：计数累加且 harness 随之更新，空 harness 归为 unknown。
        let recorded = record_access(&mut store, std::slice::from_ref(&id), "").unwrap();
        assert_eq!(recorded, 1);
        let (count, harness): (i64, String) = store
            .connection()
            .query_row(
                "SELECT access_count, last_harness_id FROM canonical_memory_state WHERE knowledge_id=?1",
                [id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(harness, "unknown");
    }
}
