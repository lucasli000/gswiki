//! [修改内容→影响范围→验证方式]
//! SM2 与召回退休独立于 Canonical；复习用时间水位，召回用提交顺序。
//! 合成测试覆盖双轴 stale、召回恢复、epoch、并发与故障回滚。

use crate::{EngineError, Result, Store};
use chrono::{Duration, Utc};
use gswiki_domain::KnowledgeId;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStatus {
    Scheduled,
    Retired,
}

impl ReviewStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Retired => "retired",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "scheduled" => Ok(Self::Scheduled),
            "retired" => Ok(Self::Retired),
            other => Err(EngineError::InvalidData(format!(
                "unknown review status {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScopedMemoryState {
    pub scope: crate::memory_event::MemoryScope,
    pub state: MemoryState,
    pub review_status: ReviewStatus,
    pub last_event_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewProjectionStatus {
    Applied,
    Stale,
    NoOp,
}

impl ReviewProjectionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Stale => "stale",
            Self::NoOp => "no_op",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewWriteOutcome {
    pub legacy: MemoryState,
    pub scoped: ScopedMemoryState,
    pub legacy_outcome: ReviewProjectionStatus,
    pub scoped_outcome: ReviewProjectionStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReviewMemoryMeta {
    /// Caller-supplied idempotency key. The legacy wrapper generates a UUID.
    pub event_id: Option<String>,
    /// Actual review time. New callers must supply it rather than letting the
    /// projection silently substitute the persistence time.
    pub occurred_at: Option<String>,
    /// Missing scope defaults to the normalized harness scope; session is never
    /// inferred from unrelated capture or request fields.
    pub scope: Option<crate::memory_event::MemoryScope>,
    pub decision_id: Option<String>,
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

    pub fn scoped_state(
        &self,
        knowledge_id: &KnowledgeId,
        scope: &crate::memory_event::MemoryScope,
    ) -> Result<Option<ScopedMemoryState>> {
        let scope = crate::memory_event::MemoryScope::new(scope.scope_type, &scope.scope_id)?;
        scoped_state_on_connection(self.store.connection(), knowledge_id, &scope)
    }

    pub fn access_state(
        &self,
        knowledge_id: &KnowledgeId,
        scope: &crate::memory_event::MemoryScope,
    ) -> Result<Option<crate::memory_event::MemoryAccessState>> {
        let scope = crate::memory_event::MemoryScope::new(scope.scope_type, &scope.scope_id)?;
        crate::memory_event::access_state_on_connection(
            self.store.connection(),
            knowledge_id,
            &scope,
        )
    }

    pub fn due_scoped(
        &self,
        scope: &crate::memory_event::MemoryScope,
        limit: u32,
    ) -> Result<Vec<DueMemory>> {
        if !(1..=50).contains(&limit) {
            return Err(EngineError::InvalidData(
                "memory limit must be 1..=50".into(),
            ));
        }
        let scope = crate::memory_event::MemoryScope::new(scope.scope_type, &scope.scope_id)?;
        let now = Utc::now().to_rfc3339();
        let mut statement = self.store.connection().prepare(
            "SELECT ms.knowledge_id,ms.ease,ms.interval_days,ms.repetitions,ms.due_at,
                    ms.last_reviewed_at,ms.last_quality,ms.importance,ms.review_count,
                    COALESCE(json_extract(kr.payload_json,'$.value.name'),
                             json_extract(kr.payload_json,'$.value.claim_text'),
                             json_extract(kr.payload_json,'$.value.relation.predicate_id'),'') AS title
             FROM canonical_memory_review_state_v2 ms
             JOIN knowledge_object ko ON ko.knowledge_id=ms.knowledge_id AND ko.state='active'
             JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision
             WHERE ms.scope_type=?1 AND ms.scope_id=?2
               AND ms.review_status='scheduled' AND ms.due_at<=?3
             ORDER BY ms.due_at,ms.importance DESC,ms.knowledge_id LIMIT ?4",
        )?;
        let rows = statement.query_map(
            params![scope.scope_type.as_str(), scope.scope_id, now, limit],
            |row| {
                let state = memory_from_row(row)?;
                Ok(DueMemory {
                    knowledge_id: state.knowledge_id.clone(),
                    title: row.get(9)?,
                    state,
                })
            },
        )?;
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
    if recorded > 0 {
        crate::retrieval::advance_retrieval_generation(&transaction)?;
    }
    transaction.commit()?;
    Ok(recorded)
}

/// 暂存条目 → capture → 立即 promote（批量结算路径）
pub fn capture_and_promote(
    store: &mut Store,
    harness_id: &str,
    entry: &crate::memory_staging::StagedEntry,
) -> Result<String> {
    let kind = crate::capture::CaptureKind::parse(&entry.kind)?;
    let content = entry.content.trim();
    if content.is_empty() {
        return Err(EngineError::InvalidData(
            "staging content must not be empty".into(),
        ));
    }
    let entry_id = entry.id.trim();
    if entry_id.is_empty() {
        return Err(EngineError::InvalidData(
            "staging entry id must not be empty".into(),
        ));
    }
    let now = Utc::now().to_rfc3339();
    let normalized = crate::capture::normalize(content);
    let inserted_subject =
        crate::capture::resolve_subject(None, entry.subject.as_deref(), content)?;
    let capture_id = uuid::Uuid::new_v4().to_string();
    // Capture creation and the first settlement marker are atomic. Otherwise a
    // same-entry peer could create the marker before the capture inserter and
    // mistake a brand-new capture for an existing observation.
    let transaction = store.connection_mut().transaction()?;
    let inserted = transaction.execute(
        "INSERT INTO canonical_capture(
            capture_id,harness_id,session_id,kind,content,normalized,subject,tags,
            source_ref,confidence,status,corroborations,knowledge_id,created_at,updated_at
         )
         SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,0.8,'pending',1,NULL,?10,?10
         WHERE NOT EXISTS (
             SELECT 1 FROM canonical_capture
             WHERE harness_id=?2 AND kind=?4 AND (normalized=?6 OR normalized=?5)
               AND status IN ('pending','promoted')
         )
         ON CONFLICT(harness_id,kind,normalized) WHERE status IN ('pending','promoted')
         DO NOTHING",
        params![
            capture_id,
            harness_id,
            entry.session_id,
            kind.as_str(),
            content,
            normalized,
            inserted_subject,
            serde_json::to_string(&entry.tags).unwrap_or_default(),
            "staging",
            now
        ],
    )?;
    let capture = crate::capture::find_active_capture_on_connection(
        &transaction,
        harness_id,
        kind.as_str(),
        &normalized,
        content,
    )?
    .ok_or_else(|| EngineError::InvalidState("staging capture upsert returned no row".into()))?;
    let subject =
        crate::capture::resolve_subject(Some(&capture), entry.subject.as_deref(), content)?;
    let settlement = begin_staging_settlement(&transaction, &capture, entry_id, inserted)?;
    transaction.commit()?;
    let knowledge_id = promote_staging_capture(store, &capture, &subject)?;
    finish_staging_settlement(store, &settlement)?;
    Ok(knowledge_id.as_str().to_owned())
}

#[derive(Debug, Serialize, Deserialize)]
struct StagingSettlementDetail {
    version: u8,
    capture_id: String,
    increment: bool,
}

#[derive(Debug)]
struct StagingSettlement {
    command_id: String,
    detail: StagingSettlementDetail,
    applied: bool,
}

fn staging_settlement_command_id(capture_id: &str, entry_id: &str) -> Result<String> {
    let identity = serde_json::to_vec(&("staging.settlement", capture_id, entry_id))?;
    let hash = gswiki_domain::ContentHash::from_bytes(&identity);
    let value = hash
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(hash.as_str());
    Ok(format!("staging_settlement_{value}"))
}

fn begin_staging_settlement(
    connection: &rusqlite::Connection,
    capture: &crate::capture::Capture,
    entry_id: &str,
    capture_inserted: usize,
) -> Result<StagingSettlement> {
    let command_id = staging_settlement_command_id(&capture.capture_id, entry_id)?;
    let initial_detail = StagingSettlementDetail {
        version: 1,
        capture_id: capture.capture_id.clone(),
        increment: capture_inserted == 0,
    };
    let now = Utc::now().to_rfc3339();
    let marker_inserted = connection.execute(
        "INSERT INTO command_intent(command_id,kind,state,detail_json,created_at,updated_at)
         VALUES (?1,'staging.settlement','pending',?2,?3,?3)
         ON CONFLICT(command_id) DO NOTHING",
        params![command_id, serde_json::to_string(&initial_detail)?, now],
    )?;
    if marker_inserted == 1 {
        // The INSERT persists this detail only for the marker creator, so its
        // increment is exactly marker_inserted==1 && capture_inserted==0.
        return Ok(StagingSettlement {
            command_id,
            detail: initial_detail,
            applied: false,
        });
    }
    // An existing marker owns the first decision. Never recompute it from the
    // capture's current state during a retry or a concurrent replay.
    let (kind, state, detail): (String, String, String) = connection.query_row(
        "SELECT kind,state,detail_json FROM command_intent WHERE command_id=?1",
        [&command_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if kind != "staging.settlement" {
        return Err(EngineError::InvalidState(format!(
            "command intent {command_id} belongs to {kind}"
        )));
    }
    let detail: StagingSettlementDetail = serde_json::from_str(&detail)?;
    if detail.version != 1 || detail.capture_id != capture.capture_id {
        return Err(EngineError::InvalidState(
            "staging settlement detail does not match its capture".into(),
        ));
    }
    if state == "failed" {
        connection.execute(
            "UPDATE command_intent SET state='pending',updated_at=?2 WHERE command_id=?1",
            params![command_id, Utc::now().to_rfc3339()],
        )?;
    }
    Ok(StagingSettlement {
        command_id,
        detail,
        applied: state == "applied",
    })
}

fn finish_staging_settlement(store: &mut Store, settlement: &StagingSettlement) -> Result<()> {
    if settlement.applied {
        return Ok(());
    }
    let now = Utc::now().to_rfc3339();
    let transaction = store.connection_mut().transaction()?;
    let incremented = if settlement.detail.increment {
        transaction.execute(
            "UPDATE canonical_capture
             SET corroborations=corroborations+1,confidence=MAX(confidence,0.8),updated_at=?2
             WHERE capture_id=?1 AND status='promoted'
               AND EXISTS (
                   SELECT 1 FROM command_intent
                   WHERE command_id=?3 AND kind='staging.settlement' AND state='pending'
               )",
            params![settlement.detail.capture_id, now, settlement.command_id],
        )?
    } else {
        0
    };
    let applied = transaction.execute(
        "UPDATE command_intent SET state='applied',updated_at=?2
         WHERE command_id=?1 AND kind='staging.settlement' AND state='pending'",
        params![settlement.command_id, now],
    )?;
    if (applied == 0 && incremented != 0)
        || (applied == 1 && settlement.detail.increment && incremented != 1)
    {
        return Err(EngineError::InvalidState(
            "staging settlement and corroboration update diverged".into(),
        ));
    }
    transaction.commit()?;
    Ok(())
}

fn promote_staging_capture(
    store: &mut Store,
    capture: &crate::capture::Capture,
    subject: &str,
) -> Result<gswiki_domain::KnowledgeId> {
    // WAL cannot always upgrade a read snapshot after another connection has
    // committed. SQLite reports this immediately instead of honoring busy_timeout,
    // so retry the idempotent repair path; validation failures return directly.
    for attempt in 0..5 {
        match crate::consolidate::promote_capture(store, capture, subject) {
            Err(error) if is_lock_contention(&error) && attempt < 4 => {
                std::thread::sleep(std::time::Duration::from_millis(5 * (attempt + 1) as u64));
            }
            result => return result,
        }
    }
    Err(EngineError::InvalidState(
        "staging promotion lock retry exhausted".into(),
    ))
}

fn is_lock_contention(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::Sqlite(rusqlite::Error::SqliteFailure(code, _))
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

pub fn review_memory(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    quality: u8,
    harness_id: &str,
    importance: Option<f64>,
) -> Result<MemoryState> {
    let meta = ReviewMemoryMeta {
        occurred_at: Some(Utc::now().to_rfc3339()),
        ..ReviewMemoryMeta::default()
    };
    Ok(review_memory_impl(store, knowledge_id, quality, harness_id, importance, &meta)?.legacy)
}

pub fn review_memory_with_meta(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    quality: u8,
    harness_id: &str,
    importance: Option<f64>,
    meta: &ReviewMemoryMeta,
) -> Result<MemoryState> {
    Ok(
        review_memory_impl(store, knowledge_id, quality, harness_id, importance, meta)?
            .scoped
            .state,
    )
}

pub fn review_memory_with_meta_outcome(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    quality: u8,
    harness_id: &str,
    importance: Option<f64>,
    meta: &ReviewMemoryMeta,
) -> Result<ReviewWriteOutcome> {
    review_memory_impl(store, knowledge_id, quality, harness_id, importance, meta)
}

fn review_memory_impl(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    quality: u8,
    harness_id: &str,
    importance: Option<f64>,
    meta: &ReviewMemoryMeta,
) -> Result<ReviewWriteOutcome> {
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
    let occurred_at = meta.occurred_at.as_deref().ok_or_else(|| {
        EngineError::InvalidData("reviewed events require an explicit occurred_at".into())
    })?;
    let occurred = crate::memory_event::parse_event_time(occurred_at)?;
    if occurred > Utc::now() + Duration::minutes(5) {
        return Err(EngineError::InvalidData(
            "review occurred_at must not be more than 5 minutes in the future".into(),
        ));
    }
    let normalized_harness = crate::memory_event::MemoryScope::harness(harness_id)?;
    let scope = match &meta.scope {
        Some(scope) => crate::memory_event::MemoryScope::new(scope.scope_type, &scope.scope_id)?,
        None => normalized_harness.clone(),
    };
    let event_id = meta
        .event_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let recorded_at = Utc::now().to_rfc3339();
    let artifacts = store.artifact_store()?;
    let transaction = store
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    if importance.is_none() && meta.decision_id.is_none() {
        if let Some(legacy) = legacy_review_replay_on_connection(
            &transaction,
            knowledge_id,
            quality,
            &normalized_harness,
            occurred_at,
            &scope,
            &event_id,
        )? {
            transaction.commit()?;
            return Ok(ReviewWriteOutcome {
                scoped: ScopedMemoryState {
                    scope: scope.clone(),
                    state: legacy.clone(),
                    review_status: ReviewStatus::Scheduled,
                    last_event_id: None,
                },
                legacy,
                legacy_outcome: ReviewProjectionStatus::NoOp,
                scoped_outcome: ReviewProjectionStatus::NoOp,
            });
        }
    }
    let previous_scoped_row = scoped_state_on_connection(&transaction, knowledge_id, &scope)?;
    let previous_legacy_row = memory_state_on_connection(&transaction, knowledge_id)?;
    let scoped_stale = is_stale_occurrence(
        occurred_at,
        scoped_review_watermark_on_connection(&transaction, knowledge_id, &scope)?,
    )?;
    let legacy_stale = is_stale_occurrence(
        occurred_at,
        legacy_review_watermark_on_connection(&transaction, knowledge_id)?,
    )?;
    let revision_id = if let Some(decision_id) = meta.decision_id.as_deref() {
        crate::memory_event::validated_exposed_revision_on_connection(
            &artifacts,
            &transaction,
            decision_id,
            knowledge_id.as_str(),
            &scope,
            None,
        )?
    } else {
        active_head_revision_on_connection(&transaction, knowledge_id)?
    };
    let scoped_outcome = if scoped_stale {
        ReviewProjectionStatus::Stale
    } else {
        ReviewProjectionStatus::Applied
    };
    let legacy_outcome = if legacy_stale {
        ReviewProjectionStatus::Stale
    } else {
        ReviewProjectionStatus::Applied
    };
    let mut payload = crate::memory_event::reviewed_event_payload(
        quality,
        importance,
        &normalized_harness.scope_id,
    );
    payload["scoped_projection"] = serde_json::json!(scoped_outcome.as_str());
    payload["legacy_projection"] = serde_json::json!(legacy_outcome.as_str());
    let event = crate::memory_event::NewMemoryEvent {
        event_id: event_id.clone(),
        event_kind: crate::memory_event::MemoryEventKind::Reviewed,
        knowledge_id: Some(knowledge_id.as_str().to_owned()),
        revision_id: Some(revision_id),
        capture_id: None,
        occurred_at: Some(occurred_at.to_owned()),
        scope: scope.clone(),
        decision_id: meta.decision_id.clone(),
        payload,
    };
    if crate::memory_event::append_memory_event_on_connection(&transaction, &event)?
        == crate::memory_event::MemoryEventWrite::Duplicate
    {
        let scoped =
            scoped_state_on_connection(&transaction, knowledge_id, &scope)?.ok_or_else(|| {
                EngineError::InvalidState(
                    "duplicate review has no scoped state; legacy history is not a substitute"
                        .into(),
                )
            })?;
        let legacy = memory_state_on_connection(&transaction, knowledge_id)?.ok_or_else(|| {
            EngineError::InvalidState("duplicate review has no legacy state".into())
        })?;
        transaction.commit()?;
        return Ok(ReviewWriteOutcome {
            legacy,
            scoped,
            legacy_outcome: ReviewProjectionStatus::NoOp,
            scoped_outcome: ReviewProjectionStatus::NoOp,
        });
    }

    let previous_legacy = previous_legacy_row
        .clone()
        .unwrap_or_else(|| initial_memory_state(knowledge_id, occurred_at));
    let previous_scoped = previous_scoped_row
        .clone()
        .map(|scoped| scoped.state)
        .unwrap_or_else(|| initial_memory_state(knowledge_id, occurred_at));
    let legacy = if legacy_stale {
        previous_legacy.clone()
    } else {
        next_memory_state(&previous_legacy, quality, importance, occurred)
    };
    let scoped = if scoped_stale {
        previous_scoped.clone()
    } else {
        next_memory_state(&previous_scoped, quality, importance, occurred)
    };
    if !legacy_stale {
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
                legacy.knowledge_id.as_str(),
                legacy.ease,
                legacy.interval_days,
                legacy.repetitions,
                legacy.due_at,
                legacy.last_reviewed_at,
                legacy.last_quality,
                legacy.importance,
                legacy.review_count as i64,
                recorded_at,
                recorded_at
            ],
        )?;
    }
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
            previous_legacy.ease,
            legacy.ease,
            previous_legacy.interval_days,
            legacy.interval_days,
            occurred_at
        ],
    )?;
    if !legacy_stale {
        let event_order: i64 = transaction.query_row(
            "SELECT rowid FROM canonical_memory_event WHERE event_id=?1",
            [&event_id],
            |row| row.get(0),
        )?;
        crate::memory_event::advance_review_watermark_on_connection(
            &transaction,
            crate::memory_event::ReviewWatermarkProjection::Legacy,
            knowledge_id.as_str(),
            &crate::memory_event::MemoryScope::global(),
            occurred_at,
            event_order,
        )?;
    }
    if !scoped_stale {
        let event_order: i64 = transaction.query_row(
            "SELECT event_seq FROM canonical_memory_event_log WHERE event_id=?1",
            [&event_id],
            |row| row.get(0),
        )?;
        crate::memory_event::advance_review_watermark_on_connection(
            &transaction,
            crate::memory_event::ReviewWatermarkProjection::Scoped,
            knowledge_id.as_str(),
            &scope,
            occurred_at,
            event_order,
        )?;
    }
    if !scoped_stale {
        transaction.execute(
            "INSERT INTO canonical_memory_review_state_v2(
            knowledge_id,scope_type,scope_id,ease,interval_days,repetitions,due_at,
            last_reviewed_at,last_quality,importance,review_count,review_status,
            last_event_id,created_at,updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,'scheduled',?12,?13,?13)
         ON CONFLICT(knowledge_id,scope_type,scope_id) DO UPDATE SET
            ease=excluded.ease,interval_days=excluded.interval_days,
            repetitions=excluded.repetitions,due_at=excluded.due_at,
            last_reviewed_at=excluded.last_reviewed_at,last_quality=excluded.last_quality,
            importance=excluded.importance,review_count=excluded.review_count,
            review_status='scheduled',last_event_id=excluded.last_event_id,
            updated_at=excluded.updated_at",
            params![
                scoped.knowledge_id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id,
                scoped.ease,
                scoped.interval_days,
                scoped.repetitions,
                scoped.due_at,
                scoped.last_reviewed_at,
                scoped.last_quality,
                scoped.importance,
                scoped.review_count as i64,
                event_id,
                recorded_at,
            ],
        )?;
    }
    if !scoped_stale && quality >= 3 {
        // 正向复习是有效反馈：同事务把 cooling/dormant 恢复为 active。
        // 不额外推进 epoch/G（下方统一随有效复习推进一次），retired 不在 WHERE 内。
        transaction.execute(
            "UPDATE canonical_memory_access_state
             SET recall_status='active', updated_at=?4
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3
               AND recall_status IN ('cooling','dormant')",
            params![
                knowledge_id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id,
                recorded_at,
            ],
        )?;
    }
    if !legacy_stale || !scoped_stale {
        crate::memory_event::advance_rank_state_epoch_on_connection(&transaction)?;
    }
    transaction.commit()?;
    if !legacy_stale || !scoped_stale {
        crate::store::note_write();
    }
    let mut scoped_row = previous_scoped_row.unwrap_or(ScopedMemoryState {
        scope: scope.clone(),
        state: previous_scoped,
        review_status: ReviewStatus::Scheduled,
        last_event_id: None,
    });
    scoped_row.state = scoped;
    if !scoped_stale {
        scoped_row.review_status = ReviewStatus::Scheduled;
        scoped_row.last_event_id = Some(event_id);
    }
    Ok(ReviewWriteOutcome {
        legacy,
        scoped: scoped_row,
        legacy_outcome,
        scoped_outcome,
    })
}

fn is_stale_occurrence(
    occurred_at: &str,
    watermark: Option<crate::memory_event::ReviewWatermark>,
) -> Result<bool> {
    let incoming = crate::memory_event::ReviewWatermark::at(occurred_at, 0)?;
    Ok(watermark.is_some_and(|watermark| {
        (incoming.occurred_seconds, incoming.occurred_nanos)
            < (watermark.occurred_seconds, watermark.occurred_nanos)
    }))
}

fn scoped_review_watermark_on_connection(
    connection: &rusqlite::Connection,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
) -> Result<Option<crate::memory_event::ReviewWatermark>> {
    crate::memory_event::review_watermark_on_connection(
        connection,
        crate::memory_event::ReviewWatermarkProjection::Scoped,
        knowledge_id.as_str(),
        scope,
    )
}

fn legacy_review_watermark_on_connection(
    connection: &rusqlite::Connection,
    knowledge_id: &KnowledgeId,
) -> Result<Option<crate::memory_event::ReviewWatermark>> {
    crate::memory_event::review_watermark_on_connection(
        connection,
        crate::memory_event::ReviewWatermarkProjection::Legacy,
        knowledge_id.as_str(),
        &crate::memory_event::MemoryScope::global(),
    )
}

/// Legacy reviewed rows have no revision, decision, importance, or scoped SM2.
/// They can be recognized only for their original harness scope and an unadorned
/// review request. The returned state is a compatibility value; no scoped row is
/// fabricated and neither audit log is advanced.
fn legacy_review_replay_on_connection(
    connection: &rusqlite::Connection,
    knowledge_id: &KnowledgeId,
    quality: u8,
    normalized_harness: &crate::memory_event::MemoryScope,
    occurred_at: &str,
    scope: &crate::memory_event::MemoryScope,
    event_id: &str,
) -> Result<Option<MemoryState>> {
    if scope.scope_type != crate::memory_event::MemoryScopeType::Harness
        || scope.scope_id != normalized_harness.scope_id
    {
        return Ok(None);
    }
    let legacy: Option<(String, String, u8, String)> = connection
        .query_row(
            "SELECT knowledge_id,harness_id,quality,reviewed_at
             FROM canonical_memory_event WHERE event_id=?1",
            [event_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((legacy_knowledge, legacy_harness, legacy_quality, legacy_occurred)) = legacy else {
        return Ok(None);
    };
    if legacy_knowledge != knowledge_id.as_str()
        || legacy_quality != quality
        || legacy_occurred != occurred_at
        || crate::memory_event::MemoryScope::harness(&legacy_harness)? != *normalized_harness
    {
        return Ok(None);
    }
    let backfilled: Option<(Option<String>, String, String, String)> = connection
        .query_row(
            "SELECT revision_id,scope_type,scope_id,payload_json
             FROM canonical_memory_event_log WHERE event_id=?1",
            [event_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((revision, scope_type, scope_id, payload)) = backfilled else {
        return Ok(None);
    };
    let payload: serde_json::Value = serde_json::from_str(&payload)?;
    if revision.is_some()
        || scope_type != "harness"
        || scope_id != normalized_harness.scope_id
        || payload["legacy"] != serde_json::json!(true)
        || payload["harness_id"] != serde_json::json!(&normalized_harness.scope_id)
    {
        return Ok(None);
    }
    memory_state_on_connection(connection, knowledge_id)?
        .map(Some)
        .ok_or_else(|| EngineError::InvalidState("legacy review replay has no legacy state".into()))
}

fn initial_memory_state(knowledge_id: &KnowledgeId, occurred_at: &str) -> MemoryState {
    MemoryState {
        knowledge_id: knowledge_id.clone(),
        ease: 2.5,
        interval_days: 0,
        repetitions: 0,
        due_at: occurred_at.to_owned(),
        last_reviewed_at: None,
        last_quality: None,
        importance: 0.5,
        review_count: 0,
    }
}

fn next_memory_state(
    previous: &MemoryState,
    quality: u8,
    importance: Option<f64>,
    occurred: chrono::DateTime<Utc>,
) -> MemoryState {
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
    MemoryState {
        knowledge_id: previous.knowledge_id.clone(),
        ease,
        interval_days,
        repetitions,
        due_at: (occurred + Duration::days(i64::from(interval_days))).to_rfc3339(),
        last_reviewed_at: Some(occurred.to_rfc3339()),
        last_quality: Some(quality),
        importance: importance.unwrap_or(previous.importance),
        review_count: previous.review_count + 1,
    }
}

fn active_head_revision_on_connection(
    connection: &rusqlite::Connection,
    knowledge_id: &KnowledgeId,
) -> Result<String> {
    let head: Option<Option<String>> = connection
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1 AND state='active'",
            [knowledge_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    head.flatten().ok_or_else(|| {
        EngineError::NotFound(format!(
            "active knowledge {knowledge_id} with a head revision"
        ))
    })
}

fn memory_state_on_connection(
    connection: &rusqlite::Connection,
    knowledge_id: &KnowledgeId,
) -> Result<Option<MemoryState>> {
    connection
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

fn scoped_state_on_connection(
    connection: &rusqlite::Connection,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
) -> Result<Option<ScopedMemoryState>> {
    let row: Option<(MemoryState, String, Option<String>)> = connection
        .query_row(
            "SELECT knowledge_id,ease,interval_days,repetitions,due_at,last_reviewed_at,
                    last_quality,importance,review_count,review_status,last_event_id
             FROM canonical_memory_review_state_v2
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
            params![
                knowledge_id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id
            ],
            |row| Ok((memory_from_row(row)?, row.get(9)?, row.get(10)?)),
        )
        .optional()?;
    row.map(|(state, status, last_event_id)| {
        Ok(ScopedMemoryState {
            scope: scope.clone(),
            state,
            review_status: ReviewStatus::parse(&status)?,
            last_event_id,
        })
    })
    .transpose()
}

pub fn retire_recall(
    store: &Store,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
    event_id: &str,
    occurred_at: Option<&str>,
) -> Result<crate::memory_event::MemoryAccessState> {
    write_recall_retirement(
        store,
        knowledge_id,
        scope,
        event_id,
        occurred_at,
        crate::memory_event::MemoryEventKind::Retired,
    )
}

pub fn restore_recall(
    store: &Store,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
    event_id: &str,
    occurred_at: Option<&str>,
) -> Result<crate::memory_event::MemoryAccessState> {
    write_recall_retirement(
        store,
        knowledge_id,
        scope,
        event_id,
        occurred_at,
        crate::memory_event::MemoryEventKind::Restored,
    )
}

/// Recall retirement follows committed event_seq, never occurred_at or review watermarks.
fn write_recall_retirement(
    store: &Store,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
    event_id: &str,
    occurred_at: Option<&str>,
    event_kind: crate::memory_event::MemoryEventKind,
) -> Result<crate::memory_event::MemoryAccessState> {
    use crate::memory_event::{MemoryEventKind, RecallStatus};

    let scope = crate::memory_event::MemoryScope::new(scope.scope_type, &scope.scope_id)?;
    let event_id = event_id.trim().to_owned();
    let target = match event_kind {
        MemoryEventKind::Retired => RecallStatus::Retired,
        MemoryEventKind::Restored => RecallStatus::Active,
        _ => {
            return Err(EngineError::InvalidData(
                "recall writer requires retired or restored".into(),
            ))
        }
    };
    let occurred_at = occurred_at.map(|value| value.trim().to_owned());
    if let Some(value) = occurred_at.as_deref() {
        crate::memory_event::parse_event_time(value)?;
    }
    let (state, changed) = crate::memory_event::with_immediate_transaction(store, |connection| {
        // 幂等预检先于 active head 校验：已提交事件在目标 merge 后仍可安全重放。
        let existing_revision: Option<Option<String>> = connection
            .query_row(
                "SELECT revision_id FROM canonical_memory_event_log WHERE event_id=?1",
                [&event_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing_revision) = existing_revision {
            let probe = recall_retirement_event(
                &event_id,
                knowledge_id,
                event_kind,
                existing_revision,
                occurred_at.clone(),
                &scope,
            );
            if crate::memory_event::memory_event_replay_on_connection(connection, &probe)?
                == Some(crate::memory_event::MemoryEventWrite::Duplicate)
            {
                let state = replayed_recall_retirement_state(
                    connection,
                    knowledge_id,
                    &scope,
                    event_kind,
                    &event_id,
                )?;
                return Ok((state, false));
            }
        }

        let revision_id = active_head_revision_on_connection(connection, knowledge_id)?;
        let event = recall_retirement_event(
            &event_id,
            knowledge_id,
            event_kind,
            Some(revision_id),
            occurred_at.clone(),
            &scope,
        );
        let outcome = crate::memory_event::append_memory_event_on_connection(connection, &event)?;
        if outcome == crate::memory_event::MemoryEventWrite::Duplicate {
            let state = replayed_recall_retirement_state(
                connection,
                knowledge_id,
                &scope,
                event_kind,
                &event_id,
            )?;
            return Ok((state, false));
        }
        let current =
            crate::memory_event::access_state_on_connection(connection, knowledge_id, &scope)?;
        let changed = match event_kind {
            MemoryEventKind::Retired => current
                .as_ref()
                .is_none_or(|state| state.recall_status != RecallStatus::Retired),
            MemoryEventKind::Restored => current
                .as_ref()
                .is_some_and(|state| state.recall_status == RecallStatus::Retired),
            _ => unreachable!(),
        };
        let recorded_at = Utc::now().to_rfc3339();
        if changed {
            if current.is_some() {
                connection.execute(
                    "UPDATE canonical_memory_access_state
                     SET recall_status=?4,last_event_id=?5,updated_at=?6
                     WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
                    params![
                        knowledge_id.as_str(),
                        scope.scope_type.as_str(),
                        scope.scope_id,
                        target.as_str(),
                        event_id,
                        recorded_at
                    ],
                )?;
            } else {
                connection.execute(
                    "INSERT INTO canonical_memory_access_state(
                        knowledge_id,scope_type,scope_id,recall_status,
                        last_event_id,created_at,updated_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?6)",
                    params![
                        knowledge_id.as_str(),
                        scope.scope_type.as_str(),
                        scope.scope_id,
                        target.as_str(),
                        event_id,
                        recorded_at
                    ],
                )?;
            }
            crate::memory_event::advance_rank_state_epoch_on_connection(connection)?;
        }
        let mut state = current.unwrap_or_else(|| empty_recall_access_state(knowledge_id, &scope));
        if changed {
            state.recall_status = target;
            state.last_event_id = Some(event_id.clone());
        }
        Ok((state, changed))
    })?;
    if changed {
        crate::store::note_write();
    }
    Ok(state)
}

/// Set or clear the scoped recall-dormant flag without touching retirement or review state.
/// `dormant=true` moves only active/cooling to dormant; `dormant=false` moves only dormant to
/// active. Retired stays retired under either flag, and no-ops/replays do not advance epoch or G.
pub fn set_recall_dormant(
    store: &Store,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
    event_id: &str,
    occurred_at: Option<&str>,
    dormant: bool,
) -> Result<crate::memory_event::MemoryAccessState> {
    use crate::memory_event::RecallStatus;

    let scope = crate::memory_event::MemoryScope::new(scope.scope_type, &scope.scope_id)?;
    let event_id = event_id.trim();
    if event_id.is_empty() {
        return Err(EngineError::InvalidData(
            "event_id must contain 1..=200 characters".into(),
        ));
    }
    let target = if dormant {
        RecallStatus::Dormant
    } else {
        RecallStatus::Active
    };
    let action = if dormant { "dormant" } else { "resume" };

    let occurred_at = occurred_at.map(|value| value.trim().to_owned());
    if let Some(value) = occurred_at.as_deref() {
        crate::memory_event::parse_event_time(value)?;
    }
    let (state, changed) = crate::memory_event::with_immediate_transaction(store, |connection| {
        let existing_revision: Option<Option<String>> = connection
            .query_row(
                "SELECT revision_id FROM canonical_memory_event_log WHERE event_id=?1",
                [&event_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing_revision) = existing_revision {
            let probe = recall_dormant_event(
                event_id,
                knowledge_id,
                existing_revision,
                occurred_at.clone(),
                &scope,
                action,
                target,
            );
            if crate::memory_event::memory_event_replay_on_connection(connection, &probe)?
                == Some(crate::memory_event::MemoryEventWrite::Duplicate)
            {
                let current = crate::memory_event::access_state_on_connection(
                    connection,
                    knowledge_id,
                    &scope,
                )?;
                return Ok((
                    current.unwrap_or_else(|| empty_recall_access_state(knowledge_id, &scope)),
                    false,
                ));
            }
        }

        let revision_id = active_head_revision_on_connection(connection, knowledge_id)?;
        let event = recall_dormant_event(
            event_id,
            knowledge_id,
            Some(revision_id),
            occurred_at.clone(),
            &scope,
            action,
            target,
        );
        let outcome = crate::memory_event::append_memory_event_on_connection(connection, &event)?;
        let current =
            crate::memory_event::access_state_on_connection(connection, knowledge_id, &scope)?;
        if outcome == crate::memory_event::MemoryEventWrite::Duplicate {
            return Ok((
                current.unwrap_or_else(|| empty_recall_access_state(knowledge_id, &scope)),
                false,
            ));
        }

        let current_status = current
            .as_ref()
            .map_or(RecallStatus::Active, |state| state.recall_status);
        let changed = if dormant {
            matches!(current_status, RecallStatus::Active | RecallStatus::Cooling)
        } else {
            current_status == RecallStatus::Dormant
        };
        if changed {
            let recorded_at = Utc::now().to_rfc3339();
            if current.is_some() {
                connection.execute(
                    "UPDATE canonical_memory_access_state
                     SET recall_status=?4,last_event_id=?5,updated_at=?6
                     WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
                    params![
                        knowledge_id.as_str(),
                        scope.scope_type.as_str(),
                        scope.scope_id,
                        target.as_str(),
                        event_id,
                        recorded_at
                    ],
                )?;
            } else {
                connection.execute(
                    "INSERT INTO canonical_memory_access_state(
                        knowledge_id,scope_type,scope_id,recall_status,
                        last_event_id,created_at,updated_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?6)",
                    params![
                        knowledge_id.as_str(),
                        scope.scope_type.as_str(),
                        scope.scope_id,
                        target.as_str(),
                        event_id,
                        recorded_at
                    ],
                )?;
            }
            crate::memory_event::advance_rank_state_epoch_on_connection(connection)?;
        }
        let mut state = current.unwrap_or_else(|| empty_recall_access_state(knowledge_id, &scope));
        if changed {
            state.recall_status = target;
            state.last_event_id = Some(event_id.to_owned());
        }
        Ok((state, changed))
    })?;
    if changed {
        crate::store::note_write();
    }
    Ok(state)
}

fn recall_retirement_event(
    event_id: &str,
    knowledge_id: &KnowledgeId,
    event_kind: crate::memory_event::MemoryEventKind,
    revision_id: Option<String>,
    occurred_at: Option<String>,
    scope: &crate::memory_event::MemoryScope,
) -> crate::memory_event::NewMemoryEvent {
    crate::memory_event::NewMemoryEvent {
        event_id: event_id.to_owned(),
        event_kind,
        knowledge_id: Some(knowledge_id.as_str().to_owned()),
        revision_id,
        capture_id: None,
        occurred_at,
        scope: scope.clone(),
        decision_id: None,
        payload: serde_json::json!({"axis": "recall", "writer": "typed_recall_v1"}),
    }
}

fn replayed_recall_retirement_state(
    connection: &rusqlite::Connection,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
    event_kind: crate::memory_event::MemoryEventKind,
    event_id: &str,
) -> Result<crate::memory_event::MemoryAccessState> {
    use crate::memory_event::MemoryEventKind;
    let current = crate::memory_event::access_state_on_connection(connection, knowledge_id, scope)?;
    if let Some(current) = current {
        return Ok(current);
    }
    let (original_kind, original_writer): (String, Option<String>) = connection.query_row(
        "SELECT event_kind,json_extract(payload_json,'$.writer')
         FROM canonical_memory_event_log WHERE event_id=?1",
        [event_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if event_kind == MemoryEventKind::Restored
        && original_kind == "restored"
        && original_writer.as_deref() == Some("typed_recall_v1")
    {
        return Ok(empty_recall_access_state(knowledge_id, scope));
    }
    Err(EngineError::InvalidState(
        "legacy recall event has no projection".into(),
    ))
}

fn recall_dormant_event(
    event_id: &str,
    knowledge_id: &KnowledgeId,
    revision_id: Option<String>,
    occurred_at: Option<String>,
    scope: &crate::memory_event::MemoryScope,
    action: &str,
    target: crate::memory_event::RecallStatus,
) -> crate::memory_event::NewMemoryEvent {
    crate::memory_event::NewMemoryEvent {
        event_id: event_id.to_owned(),
        event_kind: crate::memory_event::MemoryEventKind::Observed,
        knowledge_id: Some(knowledge_id.as_str().to_owned()),
        revision_id,
        capture_id: None,
        occurred_at,
        scope: scope.clone(),
        decision_id: None,
        payload: serde_json::json!({
            "axis": "recall",
            "action": action,
            "target_status": target.as_str(),
        }),
    }
}

fn empty_recall_access_state(
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
) -> crate::memory_event::MemoryAccessState {
    crate::memory_event::MemoryAccessState {
        knowledge_id: knowledge_id.clone(),
        scope: scope.clone(),
        recall_status: crate::memory_event::RecallStatus::Active,
        exposed_count: 0,
        opened_count: 0,
        applied_count: 0,
        last_exposed_at: None,
        last_opened_at: None,
        last_applied_at: None,
        last_event_id: None,
    }
}

pub fn retire_review(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
    event_id: &str,
    occurred_at: Option<&str>,
) -> Result<ScopedMemoryState> {
    write_review_retirement(
        store,
        knowledge_id,
        scope,
        event_id,
        occurred_at,
        crate::memory_event::MemoryEventKind::Retired,
    )
}

pub fn restore_review(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
    event_id: &str,
    occurred_at: Option<&str>,
) -> Result<ScopedMemoryState> {
    write_review_retirement(
        store,
        knowledge_id,
        scope,
        event_id,
        occurred_at,
        crate::memory_event::MemoryEventKind::Restored,
    )
}

fn write_review_retirement(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    scope: &crate::memory_event::MemoryScope,
    event_id: &str,
    occurred_at: Option<&str>,
    event_kind: crate::memory_event::MemoryEventKind,
) -> Result<ScopedMemoryState> {
    let scope = crate::memory_event::MemoryScope::new(scope.scope_type, &scope.scope_id)?;
    let event_id = event_id.trim().to_owned();
    let recorded_at = Utc::now().to_rfc3339();
    let transaction = store
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let revision_id = active_head_revision_on_connection(&transaction, knowledge_id)?;
    let mut current = scoped_state_on_connection(&transaction, knowledge_id, &scope)?
        .ok_or_else(|| EngineError::NotFound(format!("scoped review state for {knowledge_id}")))?;
    let status = match event_kind {
        crate::memory_event::MemoryEventKind::Retired => ReviewStatus::Retired,
        crate::memory_event::MemoryEventKind::Restored => ReviewStatus::Scheduled,
        _ => {
            return Err(EngineError::InvalidState(
                "review retirement writer received another event kind".into(),
            ))
        }
    };
    // occurred_at=None 重投时复用首次已落库事件时间，保证 request_hash 不变走 Duplicate。
    let existing_occurred_at: Option<Option<String>> = if occurred_at.is_none() {
        transaction
            .query_row(
                "SELECT occurred_at FROM canonical_memory_event_log WHERE event_id=?1",
                [&event_id],
                |row| row.get(0),
            )
            .optional()?
    } else {
        None
    };
    let effective_occurred_at = occurred_at
        .map(str::to_owned)
        .or_else(|| existing_occurred_at.flatten())
        .unwrap_or_else(|| recorded_at.clone());
    let stale = is_stale_occurrence(
        &effective_occurred_at,
        scoped_review_watermark_on_connection(&transaction, knowledge_id, &scope)?,
    )?;
    let outcome = if stale {
        ReviewProjectionStatus::Stale
    } else if current.review_status == status {
        ReviewProjectionStatus::NoOp
    } else {
        ReviewProjectionStatus::Applied
    };
    let payload = serde_json::json!({
        "axis": "review",
        "scoped_projection": outcome.as_str(),
        "legacy_projection": ReviewProjectionStatus::NoOp.as_str(),
    });
    let event = crate::memory_event::NewMemoryEvent {
        event_id: event_id.clone(),
        event_kind,
        knowledge_id: Some(knowledge_id.as_str().to_owned()),
        revision_id: Some(revision_id),
        capture_id: None,
        occurred_at: Some(effective_occurred_at.to_owned()),
        scope: scope.clone(),
        decision_id: None,
        payload,
    };
    if crate::memory_event::append_memory_event_on_connection(&transaction, &event)?
        == crate::memory_event::MemoryEventWrite::Duplicate
    {
        let current =
            scoped_state_on_connection(&transaction, knowledge_id, &scope)?.ok_or_else(|| {
                EngineError::NotFound(format!("scoped review state for {knowledge_id}"))
            })?;
        transaction.commit()?;
        return Ok(current);
    }
    if outcome != ReviewProjectionStatus::Stale {
        let event_order: i64 = transaction.query_row(
            "SELECT event_seq FROM canonical_memory_event_log WHERE event_id=?1",
            [&event_id],
            |row| row.get(0),
        )?;
        crate::memory_event::advance_review_watermark_on_connection(
            &transaction,
            crate::memory_event::ReviewWatermarkProjection::Scoped,
            knowledge_id.as_str(),
            &scope,
            &effective_occurred_at,
            event_order,
        )?;
    }
    if outcome == ReviewProjectionStatus::Applied {
        transaction.execute(
            "UPDATE canonical_memory_review_state_v2
             SET review_status=?4,last_event_id=?5,updated_at=?6
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
            params![
                knowledge_id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id,
                status.as_str(),
                event_id,
                recorded_at,
            ],
        )?;
        crate::memory_event::advance_rank_state_epoch_on_connection(&transaction)?;
    }
    transaction.commit()?;
    if outcome == ReviewProjectionStatus::Applied {
        crate::store::note_write();
        current.review_status = status;
        current.last_event_id = Some(event_id);
    }
    Ok(current)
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

// ── 分 scope 召回衰减 ──────────────────────────────────────────────────
// [修改内容→影响范围→验证方式]
// 只扫描 canonical_memory_access_state 中 active/cooling 行，按 created_at、
// last_opened_at、last_applied_at 与有效 review 事件的最大时间判定冷却/休眠。
// 验证：tests/memory_decay.rs 覆盖阈值、时间源、幂等、批量单 epoch 与回滚。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallDecayPolicy {
    pub cooling_after_days: i64,
    pub dormant_after_days: i64,
    pub max_batch: i64,
    pub dry_run: bool,
}

impl Default for RecallDecayPolicy {
    fn default() -> Self {
        Self {
            cooling_after_days: 14,
            dormant_after_days: 30,
            max_batch: 200,
            dry_run: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallDecayChange {
    pub knowledge_id: KnowledgeId,
    pub from: crate::memory_event::RecallStatus,
    pub to: crate::memory_event::RecallStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallDecayReport {
    pub evaluated: usize,
    pub cooled: usize,
    pub dormant_marked: usize,
    pub unchanged: usize,
    pub dry_run: bool,
    pub changes: Vec<RecallDecayChange>,
}

pub fn apply_recall_decay(
    store: &Store,
    scope: &crate::memory_event::MemoryScope,
    policy: RecallDecayPolicy,
    now: chrono::DateTime<Utc>,
) -> Result<RecallDecayReport> {
    use crate::memory_event::{
        advance_rank_state_epoch_on_connection, append_memory_event_on_connection,
        parse_event_time, MemoryEventKind, MemoryScope, RecallStatus,
    };
    use rusqlite::Connection;

    if policy.cooling_after_days < 1
        || policy.dormant_after_days <= policy.cooling_after_days
        || policy.max_batch < 1
    {
        return Err(EngineError::InvalidData(
            "recall decay requires cooling_after_days >= 1, dormant_after_days > cooling_after_days, max_batch >= 1".into(),
        ));
    }
    let scope = MemoryScope::new(scope.scope_type, &scope.scope_id)?;
    let now_rfc = now.to_rfc3339();
    let cooling_secs = policy.cooling_after_days.saturating_mul(86_400);
    let dormant_secs = policy.dormant_after_days.saturating_mul(86_400);

    let report = crate::memory_event::with_immediate_transaction(
        store,
        |connection: &Connection| {
            let mut statement = connection.prepare(
                "SELECT s.knowledge_id,s.recall_status,s.created_at,s.last_opened_at,s.last_applied_at
                 FROM canonical_memory_access_state s
                 JOIN knowledge_object ko ON ko.knowledge_id = s.knowledge_id AND ko.state = 'active'
                 WHERE s.scope_type=?1 AND s.scope_id=?2 AND s.recall_status IN ('active','cooling')
                 ORDER BY s.updated_at ASC, s.knowledge_id ASC",
            )?;
            let candidates = statement
                .query_map(params![scope.scope_type.as_str(), scope.scope_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(statement);
            let evaluated = candidates.len();

            // 只采信该 scope 质量 >=3 且 scoped 非 stale 的复习；occurred_at 用 chrono 解析取 max，不比字符串。
            let mut review_stmt = connection.prepare(
                "SELECT occurred_at FROM canonical_memory_event_log
                 WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3
                   AND event_kind='reviewed'
                   AND json_extract(payload_json,'$.axis')='review'
                   AND json_extract(payload_json,'$.quality')>=3
                   AND COALESCE(json_extract(payload_json,'$.scoped_projection'),'applied') <> 'stale'
                   AND occurred_at IS NOT NULL",
            )?;
            let mut due = Vec::new();
            for (kid_str, status_str, created_at, opened_at, applied_at) in candidates {
                let mut last_activity = parse_event_time(&created_at)?;
                for value in [opened_at, applied_at].into_iter().flatten() {
                    last_activity = last_activity.max(parse_event_time(&value)?);
                }
                let review_times = review_stmt
                    .query_map(
                        params![kid_str, scope.scope_type.as_str(), scope.scope_id],
                        |row| row.get::<_, String>(0),
                    )?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                for value in review_times {
                    last_activity = last_activity.max(parse_event_time(&value)?);
                }

                let from = RecallStatus::parse(&status_str)?;
                let age_secs = now.signed_duration_since(last_activity).num_seconds();
                let to = if age_secs >= dormant_secs {
                    RecallStatus::Dormant
                } else if age_secs >= cooling_secs && from == RecallStatus::Active {
                    RecallStatus::Cooling
                } else {
                    from
                };
                if to == from {
                    continue;
                }
                let knowledge_id =
                    KnowledgeId::from_value(kid_str).map_err(EngineError::InvalidData)?;
                due.push(RecallDecayChange {
                    knowledge_id,
                    from,
                    to,
                });
            }

            // max_batch 只限制计划/实际写入的变更条数，未到期项不占变更配额。
            let planned: Vec<RecallDecayChange> =
                due.into_iter().take(policy.max_batch as usize).collect();
            let mut changes = Vec::with_capacity(planned.len());
            for change in planned {
                if policy.dry_run {
                    changes.push(change);
                    continue;
                }
                let material = serde_json::to_vec(&(
                    "recall_decay_v1",
                    scope.scope_type.as_str(),
                    scope.scope_id.as_str(),
                    change.knowledge_id.as_str(),
                    change.from.as_str(),
                    change.to.as_str(),
                    &now_rfc,
                ))?;
                let event_id = format!(
                    "mev_decay_{}",
                    gswiki_domain::ContentHash::from_bytes(&material).hex_suffix()
                );
                let revision_id =
                    active_head_revision_on_connection(connection, &change.knowledge_id)?;
                let event = crate::memory_event::NewMemoryEvent {
                    event_id: event_id.clone(),
                    event_kind: MemoryEventKind::Observed,
                    knowledge_id: Some(change.knowledge_id.as_str().to_owned()),
                    revision_id: Some(revision_id),
                    capture_id: None,
                    occurred_at: Some(now_rfc.clone()),
                    scope: scope.clone(),
                    decision_id: None,
                    payload: serde_json::json!({
                        "axis": "recall",
                        "action": "decay",
                        "from": change.from.as_str(),
                        "to": change.to.as_str(),
                    }),
                };
                match append_memory_event_on_connection(connection, &event)? {
                    crate::memory_event::MemoryEventWrite::Inserted => {
                        connection.execute(
                            "UPDATE canonical_memory_access_state
                             SET recall_status=?4,last_event_id=?5,updated_at=?6
                             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
                            params![
                                change.knowledge_id.as_str(),
                                scope.scope_type.as_str(),
                                scope.scope_id,
                                change.to.as_str(),
                                event_id,
                                now_rfc,
                            ],
                        )?;
                        changes.push(change);
                    }
                    crate::memory_event::MemoryEventWrite::Duplicate => {
                        // 幂等已应用（当前状态已是 to）不计变更不推 epoch；
                        // 若同 ID 事件存在但状态被恢复回其他值，报冲突并整批回滚，绝不虚报。
                        let current_status: String = connection.query_row(
                            "SELECT recall_status FROM canonical_memory_access_state
                             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
                            params![
                                change.knowledge_id.as_str(),
                                scope.scope_type.as_str(),
                                scope.scope_id,
                            ],
                            |row| row.get(0),
                        )?;
                        if current_status != change.to.as_str() {
                            return Err(EngineError::InvalidState(format!(
                                "duplicate recall decay event {event_id} conflicts with current recall status {current_status} (target {})",
                                change.to.as_str()
                            )));
                        }
                    }
                }
            }

            if !policy.dry_run && !changes.is_empty() {
                advance_rank_state_epoch_on_connection(connection)?;
            }
            let cooled = changes
                .iter()
                .filter(|change| change.to == RecallStatus::Cooling)
                .count();
            let dormant_marked = changes
                .iter()
                .filter(|change| change.to == RecallStatus::Dormant)
                .count();
            Ok(RecallDecayReport {
                evaluated,
                cooled,
                dormant_marked,
                unchanged: evaluated - changes.len(),
                dry_run: policy.dry_run,
                changes,
            })
        },
    )?;

    if !report.dry_run && !report.changes.is_empty() {
        crate::store::note_write();
    }
    Ok(report)
}
