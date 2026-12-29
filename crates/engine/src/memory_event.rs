//! [修改内容→影响范围→验证方式]
//! 统一记忆事件、可信访问投影与持久 epoch；不改变 Canonical 生命周期。
//! 合成库测试覆盖归属证明、事件重投、乱序水位、并发与故障回滚。

use crate::{ArtifactStore, EngineError, Result, Store};
use chrono::{DateTime, Utc};
use gswiki_domain::{DecisionId, KnowledgeId, RevisionId};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScopeType {
    Global,
    Harness,
    Agent,
    Session,
    Project,
}

impl MemoryScopeType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Harness => "harness",
            Self::Agent => "agent",
            Self::Session => "session",
            Self::Project => "project",
        }
    }

    pub fn from_db_str(value: &str) -> Option<Self> {
        match value {
            "global" => Some(Self::Global),
            "harness" => Some(Self::Harness),
            "agent" => Some(Self::Agent),
            "session" => Some(Self::Session),
            "project" => Some(Self::Project),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryScope {
    pub scope_type: MemoryScopeType,
    pub scope_id: String,
}

impl MemoryScope {
    pub fn new(scope_type: MemoryScopeType, scope_id: &str) -> Result<Self> {
        let scope_id = if scope_type == MemoryScopeType::Harness {
            scope_id.trim().to_lowercase()
        } else {
            scope_id.trim().to_owned()
        };
        if scope_type == MemoryScopeType::Global {
            if !scope_id.is_empty() {
                return Err(EngineError::InvalidData(
                    "global memory scope must use an empty scope_id".into(),
                ));
            }
            return Ok(Self {
                scope_type,
                scope_id,
            });
        }
        // Project scope_id（如仓库路径）只要求 trim 后非空、保留大小写，不设 80 字符上限。
        if scope_id.is_empty()
            || (scope_type != MemoryScopeType::Project && scope_id.chars().count() > 80)
        {
            return Err(EngineError::InvalidData(
                "memory scope_id must contain 1..=80 characters".into(),
            ));
        }
        Ok(Self {
            scope_type,
            scope_id,
        })
    }

    pub fn global() -> Self {
        Self {
            scope_type: MemoryScopeType::Global,
            scope_id: String::new(),
        }
    }

    pub fn harness(harness_id: &str) -> Result<Self> {
        Self::new(MemoryScopeType::Harness, harness_id)
    }

    pub fn agent(agent_id: &str) -> Result<Self> {
        Self::new(MemoryScopeType::Agent, agent_id)
    }

    pub fn session(session_id: &str) -> Result<Self> {
        Self::new(MemoryScopeType::Session, session_id)
    }

    pub fn project(project_id: &str) -> Result<Self> {
        Self::new(MemoryScopeType::Project, project_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryEventKind {
    Observed,
    Exposed,
    Opened,
    Applied,
    Reviewed,
    Consolidated,
    Invalidated,
    Retired,
    Merged,
    Restored,
}

impl MemoryEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Exposed => "exposed",
            Self::Opened => "opened",
            Self::Applied => "applied",
            Self::Reviewed => "reviewed",
            Self::Consolidated => "consolidated",
            Self::Invalidated => "invalidated",
            Self::Retired => "retired",
            Self::Merged => "merged",
            Self::Restored => "restored",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewMemoryEvent {
    pub event_id: String,
    pub event_kind: MemoryEventKind,
    pub knowledge_id: Option<String>,
    pub revision_id: Option<String>,
    pub capture_id: Option<String>,
    pub occurred_at: Option<String>,
    pub scope: MemoryScope,
    pub decision_id: Option<String>,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryAccessEvent {
    pub event_id: String,
    pub knowledge_id: KnowledgeId,
    pub revision_id: RevisionId,
    pub occurred_at: Option<String>,
    /// Caller-declared attribution scope, not proof of delivery or an auth boundary.
    pub scope: MemoryScope,
    pub decision_id: Option<DecisionId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallStatus {
    Active,
    Cooling,
    Dormant,
    Retired,
}

impl RecallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Cooling => "cooling",
            Self::Dormant => "dormant",
            Self::Retired => "retired",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "active" => Ok(Self::Active),
            "cooling" => Ok(Self::Cooling),
            "dormant" => Ok(Self::Dormant),
            "retired" => Ok(Self::Retired),
            other => Err(EngineError::InvalidData(format!(
                "unknown recall status {other}"
            ))),
        }
    }
}

impl MemoryAccessEvent {
    fn as_memory_event(&self, event_kind: MemoryEventKind) -> NewMemoryEvent {
        NewMemoryEvent {
            event_id: self.event_id.clone(),
            event_kind,
            knowledge_id: Some(self.knowledge_id.as_str().into()),
            revision_id: Some(self.revision_id.as_str().into()),
            capture_id: None,
            occurred_at: self.occurred_at.clone(),
            scope: self.scope.clone(),
            decision_id: self.decision_id.as_ref().map(|id| id.as_str().into()),
            payload: serde_json::json!({}),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryAccessState {
    pub knowledge_id: KnowledgeId,
    pub scope: MemoryScope,
    pub recall_status: RecallStatus,
    pub exposed_count: u64,
    pub opened_count: u64,
    pub applied_count: u64,
    pub last_exposed_at: Option<String>,
    pub last_opened_at: Option<String>,
    pub last_applied_at: Option<String>,
    pub last_event_id: Option<String>,
}

impl NewMemoryEvent {
    fn normalized(&self) -> Result<Self> {
        let mut event = self.clone();
        event.event_id = normalize_id(&self.event_id, "event_id", 200)?;
        event.knowledge_id = normalize_optional_id(self.knowledge_id.as_deref(), "knowledge_id")?;
        event.revision_id = normalize_optional_id(self.revision_id.as_deref(), "revision_id")?;
        event.capture_id = normalize_optional_id(self.capture_id.as_deref(), "capture_id")?;
        event.decision_id = normalize_optional_id(self.decision_id.as_deref(), "decision_id")?;
        event.occurred_at = self
            .occurred_at
            .as_deref()
            .map(normalize_timestamp)
            .transpose()?;
        event.scope = MemoryScope::new(self.scope.scope_type, &self.scope.scope_id)?;
        Ok(event)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryEventWrite {
    Inserted,
    Duplicate,
}

fn normalize_id(value: &str, field: &str, max_chars: usize) -> Result<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > max_chars {
        return Err(EngineError::InvalidData(format!(
            "{field} must contain 1..={max_chars} characters"
        )));
    }
    Ok(value.to_owned())
}

fn normalize_optional_id(value: Option<&str>, field: &str) -> Result<Option<String>> {
    value
        .map(|value| normalize_id(value, field, 200))
        .transpose()
}

fn normalize_timestamp(value: &str) -> Result<String> {
    let value = value.trim();
    parse_event_time(value)?;
    Ok(value.to_owned())
}

pub(crate) fn parse_event_time(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|error| EngineError::InvalidData(format!("invalid RFC3339 timestamp: {error}")))
}

/// Canonical reviewed payload shared by live writes and legacy backfill. The
/// harness remains part of the request identity even when the selected scope is
/// agent, session, or global; otherwise changing harness would look like a retry.
pub(crate) fn reviewed_event_payload(
    quality: u8,
    importance: Option<f64>,
    harness_id: &str,
) -> Value {
    serde_json::json!({
        "axis": "review",
        "quality": quality,
        "importance": importance,
        "harness_id": harness_id
    })
}

fn event_request_hash(event: &NewMemoryEvent) -> Result<String> {
    let review_axis = matches!(
        event.event_kind,
        MemoryEventKind::Reviewed | MemoryEventKind::Retired | MemoryEventKind::Restored
    );
    event_request_hash_impl(event, !review_axis)
}

fn legacy_review_event_request_hash(
    event: &NewMemoryEvent,
    existing_revision: Option<&str>,
) -> Result<String> {
    let mut legacy = event.clone();
    legacy.revision_id = existing_revision.map(str::to_owned);
    event_request_hash_impl(&legacy, true)
}

fn event_request_hash_impl(event: &NewMemoryEvent, include_revision: bool) -> Result<String> {
    // recorded_at is the server's observation of persistence, not part of the
    // caller's idempotent request. A retry may record it at a different instant.
    let mut request_payload = event.payload.clone();
    if let Some(object) = request_payload.as_object_mut() {
        // Projection outcomes describe the winning write, not caller identity.
        // A replay may compute NoOp after the first write changed the state.
        object.remove("scoped_projection");
        object.remove("legacy_projection");
        object.remove("evidence");
        object.remove("writer");
    }
    let identity = serde_json::to_vec(&(
        &event.event_id,
        event.event_kind.as_str(),
        &event.knowledge_id,
        if include_revision {
            &event.revision_id
        } else {
            &None
        },
        &event.capture_id,
        &event.occurred_at,
        event.scope.scope_type.as_str(),
        &event.scope.scope_id,
        &event.decision_id,
        &request_payload,
    ))?;
    Ok(gswiki_domain::ContentHash::from_bytes(&identity)
        .as_str()
        .to_owned())
}

fn request_hash_matches(
    event: &NewMemoryEvent,
    new_hash: &str,
    existing: &str,
    existing_revision: Option<&str>,
) -> Result<bool> {
    if new_hash == existing {
        return Ok(true);
    }
    if matches!(
        event.event_kind,
        MemoryEventKind::Reviewed | MemoryEventKind::Retired | MemoryEventKind::Restored
    ) {
        return Ok(
            legacy_review_event_request_hash(event, existing_revision)?.as_str() == existing,
        );
    }
    Ok(false)
}

pub fn append_memory_event(store: &Store, event: &NewMemoryEvent) -> Result<MemoryEventWrite> {
    if event.payload.get("axis").and_then(Value::as_str) == Some("recall") {
        return Err(EngineError::InvalidData(
            "recall-axis events require their typed recall writers".into(),
        ));
    }
    match event.event_kind {
        MemoryEventKind::Exposed | MemoryEventKind::Opened | MemoryEventKind::Applied => {
            append_access_memory_event(store, event)
        }
        MemoryEventKind::Reviewed | MemoryEventKind::Retired | MemoryEventKind::Restored => {
            Err(EngineError::InvalidData(
                "review-axis events require their typed projection writers".into(),
            ))
        }
        _ => append_memory_event_on_connection(store.connection(), event),
    }
}

pub(crate) fn with_immediate_transaction<T>(
    store: &Store,
    write: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let connection = store.connection();
    connection.execute_batch("BEGIN IMMEDIATE;")?;
    let outcome = write(connection);
    match outcome {
        Ok(value) => match connection.execute_batch("COMMIT;") {
            Ok(()) => Ok(value),
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK;");
                Err(error.into())
            }
        },
        Err(error) => {
            let _ = connection.execute_batch("ROLLBACK;");
            Err(error)
        }
    }
}

pub fn rank_state_epoch(store: &Store) -> Result<u64> {
    rank_state_epoch_on_connection(store.connection())
}

pub(crate) fn rank_state_epoch_on_connection(connection: &Connection) -> Result<u64> {
    let value: String = connection.query_row(
        "SELECT value FROM canonical_search_meta WHERE key='rank_state_epoch'",
        [],
        |row| row.get(0),
    )?;
    value.parse::<u64>().map_err(|error| {
        EngineError::InvalidData(format!("invalid persisted rank_state_epoch: {error}"))
    })
}

/// Advance rank state and retrieval generation in the caller's transaction.
pub(crate) fn advance_rank_state_epoch_on_connection(connection: &Connection) -> Result<u64> {
    let changed = connection.execute(
        "UPDATE canonical_search_meta
         SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT)
         WHERE key='rank_state_epoch'",
        [],
    )?;
    if changed != 1 {
        return Err(EngineError::InvalidState(
            "rank_state_epoch is not initialized".into(),
        ));
    }
    let epoch = rank_state_epoch_on_connection(connection)?;
    crate::retrieval::advance_retrieval_generation(connection)?;
    Ok(epoch)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewWatermarkProjection {
    Legacy,
    Scoped,
}

impl ReviewWatermarkProjection {
    fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Scoped => "scoped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ReviewWatermark {
    pub occurred_seconds: i64,
    pub occurred_nanos: u32,
    pub event_order: i64,
}

impl ReviewWatermark {
    pub(crate) fn at(value: &str, event_order: i64) -> Result<Self> {
        let occurred = parse_event_time(value)?;
        Ok(Self {
            occurred_seconds: occurred.timestamp(),
            occurred_nanos: occurred.timestamp_subsec_nanos(),
            event_order,
        })
    }
}

pub(crate) fn review_watermark_on_connection(
    connection: &Connection,
    projection: ReviewWatermarkProjection,
    knowledge_id: &str,
    scope: &MemoryScope,
) -> Result<Option<ReviewWatermark>> {
    connection
        .query_row(
            "SELECT occurred_seconds,occurred_nanos,event_order
             FROM canonical_memory_review_watermark
             WHERE projection=?1 AND knowledge_id=?2 AND scope_type=?3 AND scope_id=?4",
            params![
                projection.as_str(),
                knowledge_id,
                scope.scope_type.as_str(),
                scope.scope_id
            ],
            |row| {
                Ok(ReviewWatermark {
                    occurred_seconds: row.get(0)?,
                    occurred_nanos: row.get(1)?,
                    event_order: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
}

/// Insert or advance one projection's O(1) ordering watermark. The event log
/// remains the audit source; this row is its deterministic, rebuildable maximum.
pub(crate) fn advance_review_watermark_on_connection(
    connection: &Connection,
    projection: ReviewWatermarkProjection,
    knowledge_id: &str,
    scope: &MemoryScope,
    occurred_at: &str,
    event_order: i64,
) -> Result<bool> {
    let incoming = ReviewWatermark::at(occurred_at, event_order)?;
    let current = review_watermark_on_connection(connection, projection, knowledge_id, scope)?;
    if current.as_ref().is_some_and(|current| current >= &incoming) {
        return Ok(false);
    }
    connection.execute(
        "INSERT INTO canonical_memory_review_watermark(
            projection,knowledge_id,scope_type,scope_id,
            occurred_seconds,occurred_nanos,event_order
         ) VALUES (?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(projection,knowledge_id,scope_type,scope_id) DO UPDATE SET
            occurred_seconds=excluded.occurred_seconds,
            occurred_nanos=excluded.occurred_nanos,
            event_order=excluded.event_order",
        params![
            projection.as_str(),
            knowledge_id,
            scope.scope_type.as_str(),
            scope.scope_id,
            incoming.occurred_seconds,
            incoming.occurred_nanos,
            incoming.event_order
        ],
    )?;
    Ok(true)
}

pub(crate) fn exposed_event_id(
    operation_id: &str,
    scope: &MemoryScope,
    knowledge_id: &str,
) -> Result<String> {
    let identity = serde_json::to_vec(&(
        "exposed.v1",
        operation_id,
        scope.scope_type.as_str(),
        scope.scope_id.as_str(),
        knowledge_id,
    ))?;
    Ok(format!(
        "mev_exposed_{}",
        gswiki_domain::ContentHash::from_bytes(&identity).hex_suffix()
    ))
}

fn operation_id_from_payload(event: &NewMemoryEvent) -> Result<&str> {
    if event.payload.get("evidence").and_then(Value::as_str) != Some("operation_slice_v1") {
        return Err(crate::search::decision_attribution_error());
    }
    event
        .payload
        .get("operation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(crate::search::decision_attribution_error)
}

/// Return the exposed revision shared by this decision/object/scope. Exposure
/// rows carry validated evidence; long-term membership rereads decision artifacts.
pub(crate) fn validate_render_manifest_item(
    connection: &Connection,
    operation_id: &str,
    decision_id: &str,
    knowledge_id: &str,
    revision_id: &str,
    event_scope: &MemoryScope,
) -> Result<()> {
    let row: Option<(Option<String>, Option<String>, Option<String>)> = connection
        .query_row(
            "SELECT decision_id,scope_type,scope_id
             FROM canonical_memory_render_operation WHERE operation_id=?1",
            [operation_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((manifest_decision, manifest_scope_type, manifest_scope_id)) = row else {
        return Err(crate::search::decision_attribution_error());
    };
    if manifest_decision.as_deref() != Some(decision_id) {
        return Err(crate::search::decision_attribution_error());
    }
    let scope_matches = match manifest_scope_type {
        None => {
            event_scope.scope_type == MemoryScopeType::Global && event_scope.scope_id.is_empty()
        }
        Some(scope_type) => {
            scope_type == event_scope.scope_type.as_str()
                && manifest_scope_id.as_deref() == Some(event_scope.scope_id.as_str())
        }
    };
    if !scope_matches {
        return Err(crate::search::decision_attribution_error());
    }
    let item_revision: Option<String> = connection
        .query_row(
            "SELECT revision_id FROM canonical_memory_render_item
             WHERE operation_id=?1 AND knowledge_id=?2",
            params![operation_id, knowledge_id],
            |row| row.get(0),
        )
        .optional()?;
    if item_revision.as_deref() != Some(revision_id) {
        return Err(crate::search::decision_attribution_error());
    }
    Ok(())
}

pub(crate) fn validated_exposed_revision_on_connection(
    artifacts: &ArtifactStore,
    connection: &Connection,
    decision_id: &str,
    knowledge_id: &str,
    scope: &MemoryScope,
    expected_revision: Option<&str>,
) -> Result<String> {
    let mut statement = connection.prepare(
        "SELECT revision_id,payload_json FROM canonical_memory_event_log
         WHERE event_kind='exposed' AND decision_id=?1 AND knowledge_id=?2
           AND scope_type=?3 AND scope_id=?4
           AND json_extract(payload_json,'$.evidence') IN ('operation_slice_v1','render_manifest_v1')",
    )?;
    let rows = statement.query_map(
        params![
            decision_id,
            knowledge_id,
            scope.scope_type.as_str(),
            scope.scope_id
        ],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    let mut matched = None;
    for row in rows {
        let (revision_id, payload_json) = row?;
        if expected_revision.is_some_and(|expected| expected != revision_id) {
            continue;
        }
        let payload: Value = serde_json::from_str(&payload_json)
            .map_err(|_| crate::search::decision_attribution_error())?;
        let validated = match payload.get("evidence").and_then(Value::as_str) {
            Some("operation_slice_v1") => crate::search::validate_decision_member(
                artifacts,
                connection,
                decision_id,
                knowledge_id,
                &revision_id,
                scope,
            ),
            Some("render_manifest_v1") => payload
                .get("operation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(crate::search::decision_attribution_error)
                .and_then(|operation_id| {
                    validate_render_manifest_item(
                        connection,
                        operation_id,
                        decision_id,
                        knowledge_id,
                        &revision_id,
                        scope,
                    )
                }),
            _ => Err(crate::search::decision_attribution_error()),
        };
        if validated.is_ok() {
            if matched
                .as_ref()
                .is_some_and(|current| current != &revision_id)
            {
                return Err(crate::search::decision_attribution_error());
            }
            matched = Some(revision_id);
        }
    }
    matched.ok_or_else(crate::search::decision_attribution_error)
}

fn validate_access_event(
    artifacts: &ArtifactStore,
    connection: &Connection,
    event: &NewMemoryEvent,
) -> Result<()> {
    let event = event.normalized()?;
    let knowledge_id = event
        .knowledge_id
        .as_deref()
        .ok_or_else(crate::search::decision_attribution_error)?;
    let revision_id = event
        .revision_id
        .as_deref()
        .ok_or_else(crate::search::decision_attribution_error)?;
    match event.event_kind {
        MemoryEventKind::Exposed => {
            let decision_id = event
                .decision_id
                .as_deref()
                .ok_or_else(crate::search::decision_attribution_error)?;
            if event.payload.get("evidence").and_then(Value::as_str) == Some("render_manifest_v1") {
                let operation_id = event
                    .payload
                    .get("operation_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(crate::search::decision_attribution_error)?;
                let expected = exposed_event_id(operation_id, &event.scope, knowledge_id)?;
                if expected != event.event_id {
                    return Err(crate::search::decision_attribution_error());
                }
                return validate_render_manifest_item(
                    connection,
                    operation_id,
                    decision_id,
                    knowledge_id,
                    revision_id,
                    &event.scope,
                );
            }
            let operation_id = operation_id_from_payload(&event)?;
            let expected = exposed_event_id(operation_id, &event.scope, knowledge_id)?;
            if expected != event.event_id {
                return Err(crate::search::decision_attribution_error());
            }
            crate::search::validate_decision_exposure(
                artifacts,
                connection,
                decision_id,
                operation_id,
                knowledge_id,
                revision_id,
                &event.scope,
            )
        }
        MemoryEventKind::Opened | MemoryEventKind::Applied => {
            if event.event_kind == MemoryEventKind::Applied && event.decision_id.is_none() {
                return Err(crate::search::decision_attribution_error());
            }
            if let Some(decision_id) = event.decision_id.as_deref() {
                validated_exposed_revision_on_connection(
                    artifacts,
                    connection,
                    decision_id,
                    knowledge_id,
                    &event.scope,
                    Some(revision_id),
                )?;
            }
            Ok(())
        }
        _ => Err(EngineError::InvalidData(
            "event kind is not an access projection event".into(),
        )),
    }
}

fn append_access_memory_event(store: &Store, event: &NewMemoryEvent) -> Result<MemoryEventWrite> {
    let artifacts = store.artifact_store()?;
    with_immediate_transaction(store, |connection| {
        append_access_memory_event_on_connection(&artifacts, connection, event)
    })
}

pub(crate) fn append_access_memory_event_on_connection(
    artifacts: &ArtifactStore,
    connection: &Connection,
    event: &NewMemoryEvent,
) -> Result<MemoryEventWrite> {
    let normalized = event.normalized()?;
    if let Some(replay) = memory_event_replay_on_connection(connection, &normalized)? {
        return Ok(replay);
    }
    validate_access_event(artifacts, connection, event)?;
    let outcome = append_memory_event_on_connection(connection, event)?;
    if outcome == MemoryEventWrite::Inserted {
        project_access_event(connection, event)?;
        if matches!(
            event.event_kind,
            MemoryEventKind::Opened | MemoryEventKind::Applied
        ) {
            advance_rank_state_epoch_on_connection(connection)?;
        }
    }
    Ok(outcome)
}

pub fn record_opened(store: &Store, event: &MemoryAccessEvent) -> Result<MemoryEventWrite> {
    append_access_memory_event(store, &event.as_memory_event(MemoryEventKind::Opened))
}

pub fn record_applied(store: &Store, event: &MemoryAccessEvent) -> Result<MemoryEventWrite> {
    append_access_memory_event(store, &event.as_memory_event(MemoryEventKind::Applied))
}

/// Record only the final items of this exact SearchOutcome. Replaying the same
/// outcome is idempotent; a refetched page has a new operation and may count again.
pub fn record_exposed(
    store: &Store,
    outcome: &crate::SearchOutcome,
    scope: &MemoryScope,
    occurred_at: Option<&str>,
) -> Result<u64> {
    if outcome.slice.items.is_empty() {
        return Ok(0);
    }
    let artifacts = store.artifact_store()?;
    with_immediate_transaction(store, |connection| {
        let decision_id = outcome
            .decision_id
            .as_ref()
            .ok_or_else(crate::search::decision_attribution_error)?;
        let scope = MemoryScope::new(scope.scope_type, &scope.scope_id)?;
        let mut items = BTreeMap::new();
        for item in &outcome.slice.items {
            let previous = items.insert(
                item.knowledge_id.as_str().to_owned(),
                item.revision_id.as_str().to_owned(),
            );
            if previous.is_some_and(|revision| revision != item.revision_id.as_str()) {
                return Err(crate::search::decision_attribution_error());
            }
        }
        let mut inserted = 0_u64;
        for (knowledge_id, revision_id) in items {
            let operation_id = outcome.operation_id.as_str();
            let event = NewMemoryEvent {
                event_id: exposed_event_id(operation_id, &scope, &knowledge_id)?,
                event_kind: MemoryEventKind::Exposed,
                knowledge_id: Some(knowledge_id),
                revision_id: Some(revision_id),
                capture_id: None,
                occurred_at: occurred_at.map(str::to_owned),
                scope: scope.clone(),
                decision_id: Some(decision_id.as_str().into()),
                payload: serde_json::json!({
                    "operation_id": operation_id,
                    "evidence": "operation_slice_v1"
                }),
            };
            let outcome = append_access_memory_event_on_connection(&artifacts, connection, &event)?;
            if outcome == MemoryEventWrite::Inserted {
                inserted += 1;
            }
        }
        if inserted > 0 {
            crate::search::validate_search_outcome_exposure(
                &artifacts, connection, outcome, &scope,
            )?;
        }
        Ok(inserted)
    })
}

pub(crate) fn append_memory_event_on_connection(
    connection: &Connection,
    event: &NewMemoryEvent,
) -> Result<MemoryEventWrite> {
    append_memory_event_on_connection_at(connection, event, &Utc::now().to_rfc3339())
}

fn append_memory_event_on_connection_at(
    connection: &Connection,
    event: &NewMemoryEvent,
    recorded_at: &str,
) -> Result<MemoryEventWrite> {
    append_memory_event_inner(connection, event, recorded_at, false)
}

/// Legacy import is the only path allowed to carry a historical recorded_at or
/// a NULL revision for an object that may no longer exist in the new library.
pub(crate) fn append_legacy_memory_event_on_connection(
    connection: &Connection,
    event: &NewMemoryEvent,
    recorded_at: &str,
) -> Result<MemoryEventWrite> {
    append_memory_event_inner(connection, event, recorded_at, true)
}

fn append_memory_event_inner(
    connection: &Connection,
    event: &NewMemoryEvent,
    recorded_at: &str,
    legacy_import: bool,
) -> Result<MemoryEventWrite> {
    let event = event.normalized()?;
    let recorded_at = normalize_timestamp(recorded_at)?;
    if let Some(replay) = memory_event_replay_on_connection(connection, &event)? {
        return Ok(replay);
    }
    let request_hash = event_request_hash(&event)?;
    if !legacy_import {
        validate_event_target(connection, &event)?;
    }
    let inserted = connection.execute(
        "INSERT INTO canonical_memory_event_log(
            event_id,event_kind,knowledge_id,revision_id,capture_id,occurred_at,recorded_at,
            scope_type,scope_id,decision_id,payload_json,request_hash
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
         ON CONFLICT(event_id) DO NOTHING",
        params![
            event.event_id,
            event.event_kind.as_str(),
            event.knowledge_id,
            event.revision_id,
            event.capture_id,
            event.occurred_at,
            recorded_at,
            event.scope.scope_type.as_str(),
            event.scope.scope_id,
            event.decision_id,
            serde_json::to_string(&event.payload)?,
            request_hash,
        ],
    )?;
    if inserted == 1 {
        return Ok(MemoryEventWrite::Inserted);
    }
    let (existing_hash, existing_revision): (String, Option<String>) = connection.query_row(
        "SELECT request_hash,revision_id FROM canonical_memory_event_log WHERE event_id=?1",
        [&event.event_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if request_hash_matches(
        &event,
        &request_hash,
        &existing_hash,
        existing_revision.as_deref(),
    )? {
        Ok(MemoryEventWrite::Duplicate)
    } else {
        Err(EngineError::InvalidData(format!(
            "memory event {} already exists with a different payload",
            event.event_id
        )))
    }
}

pub(crate) fn memory_event_replay_on_connection(
    connection: &Connection,
    event: &NewMemoryEvent,
) -> Result<Option<MemoryEventWrite>> {
    let request_hash = event_request_hash(event)?;
    let existing: Option<(String, Option<String>)> = connection
        .query_row(
            "SELECT request_hash,revision_id FROM canonical_memory_event_log WHERE event_id=?1",
            [&event.event_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((existing_hash, existing_revision)) = existing else {
        return Ok(None);
    };
    if request_hash_matches(
        event,
        &request_hash,
        &existing_hash,
        existing_revision.as_deref(),
    )? {
        return Ok(Some(MemoryEventWrite::Duplicate));
    }
    Err(EngineError::InvalidData(format!(
        "memory event {} already exists with a different payload",
        event.event_id
    )))
}

fn normalized_max_time(current: Option<String>, incoming: Option<&str>) -> Result<Option<String>> {
    let current = current
        .as_deref()
        .map(parse_event_time)
        .transpose()?
        .map(|value| value.with_timezone(&Utc));
    let incoming = incoming.map(parse_event_time).transpose()?;
    let latest = match (current, incoming) {
        (Some(current), Some(incoming)) if incoming > current => Some(incoming),
        (Some(current), _) => Some(current),
        (None, incoming) => incoming,
    };
    Ok(latest.map(|value| value.to_rfc3339()))
}

fn project_access_event(connection: &Connection, event: &NewMemoryEvent) -> Result<()> {
    let event = event.normalized()?;
    let (exposed, opened, applied) = match event.event_kind {
        MemoryEventKind::Exposed => (1, 0, 0),
        MemoryEventKind::Opened => (0, 1, 0),
        MemoryEventKind::Applied => (0, 0, 1),
        _ => {
            return Err(EngineError::InvalidData(
                "event kind is not an access projection event".into(),
            ))
        }
    };
    let occurred = event.occurred_at.as_deref();
    let knowledge_id =
        KnowledgeId::from_value(event.knowledge_id.as_deref().ok_or_else(|| {
            EngineError::InvalidData("access event requires knowledge_id".into())
        })?)
        .map_err(EngineError::InvalidData)?;
    let current = access_state_on_connection(connection, &knowledge_id, &event.scope)?;
    let (exposed_at, opened_at, applied_at) = match event.event_kind {
        MemoryEventKind::Exposed => (
            normalized_max_time(
                current
                    .as_ref()
                    .and_then(|state| state.last_exposed_at.clone()),
                occurred,
            )?,
            current
                .as_ref()
                .and_then(|state| state.last_opened_at.clone()),
            current
                .as_ref()
                .and_then(|state| state.last_applied_at.clone()),
        ),
        MemoryEventKind::Opened => (
            current
                .as_ref()
                .and_then(|state| state.last_exposed_at.clone()),
            normalized_max_time(
                current
                    .as_ref()
                    .and_then(|state| state.last_opened_at.clone()),
                occurred,
            )?,
            current
                .as_ref()
                .and_then(|state| state.last_applied_at.clone()),
        ),
        MemoryEventKind::Applied => (
            current
                .as_ref()
                .and_then(|state| state.last_exposed_at.clone()),
            current
                .as_ref()
                .and_then(|state| state.last_opened_at.clone()),
            normalized_max_time(
                current
                    .as_ref()
                    .and_then(|state| state.last_applied_at.clone()),
                occurred,
            )?,
        ),
        _ => unreachable!(),
    };
    // opened/applied 真实插入（非重放）在同一事务内恢复 cooling/dormant；
    // exposed 不改 recall_status；retired 永不自动恢复。epoch 由调用方对 opened/applied 统一推进一次。
    let recall_status = match event.event_kind {
        MemoryEventKind::Opened | MemoryEventKind::Applied => {
            match current.as_ref().map(|state| state.recall_status) {
                Some(RecallStatus::Cooling | RecallStatus::Dormant) => RecallStatus::Active,
                Some(status) => status,
                None => RecallStatus::Active,
            }
        }
        MemoryEventKind::Exposed => current
            .as_ref()
            .map_or(RecallStatus::Active, |state| state.recall_status),
        _ => unreachable!(),
    };
    let now = Utc::now().to_rfc3339();
    connection.execute(
        "INSERT INTO canonical_memory_access_state(
            knowledge_id,scope_type,scope_id,
            exposed_count,opened_count,applied_count,
            last_exposed_at,last_opened_at,last_applied_at,
            last_event_id,recall_status,created_at,updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?12)
         ON CONFLICT(knowledge_id,scope_type,scope_id) DO UPDATE SET
            exposed_count=exposed_count+?4,
            opened_count=opened_count+?5,
            applied_count=applied_count+?6,
            last_exposed_at=excluded.last_exposed_at,
            last_opened_at=excluded.last_opened_at,
            last_applied_at=excluded.last_applied_at,
            last_event_id=excluded.last_event_id,
            recall_status=excluded.recall_status,
            updated_at=excluded.updated_at",
        params![
            event.knowledge_id,
            event.scope.scope_type.as_str(),
            event.scope.scope_id,
            exposed,
            opened,
            applied,
            exposed_at,
            opened_at,
            applied_at,
            event.event_id,
            recall_status.as_str(),
            now,
        ],
    )?;
    Ok(())
}

pub(crate) fn access_state_on_connection(
    connection: &Connection,
    knowledge_id: &KnowledgeId,
    scope: &MemoryScope,
) -> Result<Option<MemoryAccessState>> {
    connection
        .query_row(
            "SELECT knowledge_id,recall_status,exposed_count,opened_count,applied_count,
                    last_exposed_at,last_opened_at,last_applied_at,last_event_id
             FROM canonical_memory_access_state
             WHERE knowledge_id=?1 AND scope_type=?2 AND scope_id=?3",
            params![
                knowledge_id.as_str(),
                scope.scope_type.as_str(),
                scope.scope_id
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ))
            },
        )
        .optional()?
        .map(
            |(
                id,
                status,
                exposed,
                opened,
                applied,
                exposed_at,
                opened_at,
                applied_at,
                last_event_id,
            )| {
                let knowledge_id = KnowledgeId::from_value(id).map_err(EngineError::InvalidData)?;
                Ok(MemoryAccessState {
                    knowledge_id,
                    scope: scope.clone(),
                    recall_status: RecallStatus::parse(&status)?,
                    exposed_count: exposed as u64,
                    opened_count: opened as u64,
                    applied_count: applied as u64,
                    last_exposed_at: exposed_at,
                    last_opened_at: opened_at,
                    last_applied_at: applied_at,
                    last_event_id,
                })
            },
        )
        .transpose()
}

fn validate_event_target(connection: &Connection, event: &NewMemoryEvent) -> Result<()> {
    if event.event_kind == MemoryEventKind::Observed {
        return Ok(());
    }
    let knowledge_id = event.knowledge_id.as_deref().ok_or_else(|| {
        EngineError::InvalidData("non-observed memory events require knowledge_id".into())
    })?;
    let revision_id = event.revision_id.as_deref().ok_or_else(|| {
        EngineError::InvalidData("non-observed memory events require revision_id".into())
    })?;
    let head: Option<String> = connection
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [knowledge_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(head) = head else {
        return Err(EngineError::NotFound(format!(
            "memory event knowledge {knowledge_id} with a head revision"
        )));
    };
    if head == revision_id {
        return Ok(());
    }
    let historical: Option<String> = connection
        .query_row(
            "SELECT revision_id FROM knowledge_revision
             WHERE revision_id=?1 AND knowledge_id=?2",
            params![revision_id, knowledge_id],
            |row| row.get(0),
        )
        .optional()?;
    if historical.is_some() {
        Ok(())
    } else {
        Err(EngineError::InvalidData(format!(
            "revision {revision_id} does not belong to knowledge {knowledge_id}"
        )))
    }
}
