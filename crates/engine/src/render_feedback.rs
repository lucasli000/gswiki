//! [修改内容→影响范围→验证方式]
//! 按持久 render manifest 记录 Exposed/Opened/Applied 反馈。
//! 校验 operation/decision/epoch/scope 精确归属；未渲染项只计 ignored_unrendered；
//! Opened/Applied 复用原暴露归属校验与确定性派生 event_id，整批原子提交。

use crate::memory_event::{
    append_access_memory_event_on_connection, exposed_event_id, with_immediate_transaction,
    MemoryEventKind, MemoryEventWrite, MemoryScope, MemoryScopeType, NewMemoryEvent,
};
use crate::{EngineError, Result, Store};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderFeedbackAction {
    Exposed,
    Opened,
    Applied,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderFeedbackRequest {
    pub action: RenderFeedbackAction,
    pub operation_id: String,
    #[serde(default)]
    pub decision_id: Option<String>,
    #[serde(default)]
    pub rank_state_epoch: Option<u64>,
    #[serde(default)]
    pub memory_scope: Option<MemoryScope>,
    #[serde(default)]
    pub knowledge_ids: Vec<String>,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub occurred_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderFeedbackOutcome {
    pub inserted: u64,
    pub duplicate: u64,
    pub ignored_unrendered: u64,
}

struct RenderManifestRow {
    decision_id: Option<String>,
    rank_state_epoch: Option<i64>,
    scope_type: Option<String>,
    scope_id: Option<String>,
}

pub fn record_render_feedback(
    store: &Store,
    request: &RenderFeedbackRequest,
) -> Result<RenderFeedbackOutcome> {
    let operation_id = request.operation_id.trim();
    if operation_id.is_empty() {
        return Err(EngineError::InvalidData(
            "render feedback requires non-empty operation_id".into(),
        ));
    }
    let request_scope = request
        .memory_scope
        .as_ref()
        .map(|scope| MemoryScope::new(scope.scope_type, &scope.scope_id))
        .transpose()?;

    let base_event_id = if request.action == RenderFeedbackAction::Exposed {
        None
    } else {
        Some(
            request
                .event_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    EngineError::InvalidData(
                        "opened/applied feedback requires non-empty event_id".into(),
                    )
                })?
                .to_owned(),
        )
    };

    if request.action != RenderFeedbackAction::Exposed {
        let occurred_at = request
            .occurred_at
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                EngineError::InvalidData(
                    "opened/applied feedback requires non-empty occurred_at".into(),
                )
            })?;
        crate::memory_event::parse_event_time(occurred_at)?;
    }

    let artifacts = store.artifact_store()?;
    with_immediate_transaction(store, |connection| {
        let manifest: Option<RenderManifestRow> = connection
            .query_row(
                "SELECT decision_id,rank_state_epoch,scope_type,scope_id
                 FROM canonical_memory_render_operation WHERE operation_id=?1",
                [operation_id],
                |row| {
                    Ok(RenderManifestRow {
                        decision_id: row.get(0)?,
                        rank_state_epoch: row.get(1)?,
                        scope_type: row.get(2)?,
                        scope_id: row.get(3)?,
                    })
                },
            )
            .optional()?;
        let Some(manifest) = manifest else {
            return Err(crate::search::decision_attribution_error());
        };
        let manifest_decision = manifest
            .decision_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(crate::search::decision_attribution_error)?;
        if request.decision_id.as_deref().map(str::trim) != Some(manifest_decision) {
            return Err(crate::search::decision_attribution_error());
        }
        if let Some(epoch) = request.rank_state_epoch {
            if manifest.rank_state_epoch != Some(epoch as i64) {
                return Err(crate::search::decision_attribution_error());
            }
        }
        let manifest_scope_matches = match &manifest.scope_type {
            None => request_scope.is_none(),
            Some(scope_type) => {
                let expected = MemoryScope::new(
                    parse_scope_type(scope_type)?,
                    manifest.scope_id.as_deref().unwrap_or_default(),
                )?;
                request_scope.as_ref() == Some(&expected)
            }
        };
        if !manifest_scope_matches {
            return Err(crate::search::decision_attribution_error());
        }

        let mut statement = connection.prepare(
            "SELECT knowledge_id,revision_id FROM canonical_memory_render_item
             WHERE operation_id=?1",
        )?;
        let rows = statement.query_map([operation_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut manifest_items = BTreeMap::new();
        for row in rows {
            let (knowledge_id, revision_id) = row?;
            manifest_items.insert(knowledge_id, revision_id);
        }

        // 事件 attribution scope：Some(scope) 原样使用；legacy None 归入 global 桶，
        // 但上面的 manifest scope 匹配已保证 None 与显式 global 互不通用。
        let event_scope = request_scope.clone().unwrap_or_else(MemoryScope::global);
        let mut outcome = RenderFeedbackOutcome::default();

        let unique_ids: BTreeSet<&str> = request.knowledge_ids.iter().map(String::as_str).collect();
        if request.action == RenderFeedbackAction::Exposed {
            for knowledge_id in unique_ids {
                let Some(revision_id) = manifest_items.get(knowledge_id) else {
                    outcome.ignored_unrendered += 1;
                    continue;
                };
                let event = NewMemoryEvent {
                    event_id: exposed_event_id(operation_id, &event_scope, knowledge_id)?,
                    event_kind: MemoryEventKind::Exposed,
                    knowledge_id: Some(knowledge_id.to_owned()),
                    revision_id: Some(revision_id.clone()),
                    capture_id: None,
                    occurred_at: request.occurred_at.clone(),
                    scope: event_scope.clone(),
                    decision_id: Some(manifest_decision.to_owned()),
                    payload: serde_json::json!({
                        "evidence": "render_manifest_v1",
                        "operation_id": operation_id,
                    }),
                };
                match append_access_memory_event_on_connection(&artifacts, connection, &event)? {
                    MemoryEventWrite::Inserted => outcome.inserted += 1,
                    MemoryEventWrite::Duplicate => outcome.duplicate += 1,
                }
            }
            return Ok(outcome);
        }

        // Opened / Applied：reference 路径要求同一 operation_id 下的精确曝光
        //（同 scope/object/rev 且 evidence 为 render_manifest_v1 或 operation_slice_v1），先整体校验再写入。
        for knowledge_id in &unique_ids {
            let Some(revision_id) = manifest_items.get(*knowledge_id) else {
                return Err(crate::search::decision_attribution_error());
            };
            let has_exposure = connection.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM canonical_memory_event_log
                    WHERE event_kind='exposed' AND decision_id=?1 AND knowledge_id=?2
                      AND revision_id=?3 AND scope_type=?4 AND scope_id=?5
                      AND json_extract(payload_json,'$.evidence') IN ('render_manifest_v1','operation_slice_v1')
                      AND json_extract(payload_json,'$.operation_id')=?6
                )",
                params![
                    manifest_decision,
                    knowledge_id,
                    revision_id,
                    event_scope.scope_type.as_str(),
                    event_scope.scope_id,
                    operation_id,
                ],
                |row| row.get::<_, bool>(0),
            )?;
            if !has_exposure {
                return Err(crate::search::decision_attribution_error());
            }
            // 严格核对 revision/scope/object 归属（render item 校验 + 原归属查询）。
            crate::memory_event::validated_exposed_revision_on_connection(
                &artifacts,
                connection,
                manifest_decision,
                knowledge_id,
                &event_scope,
                Some(revision_id),
            )?;
        }

        for knowledge_id in unique_ids {
            let revision_id = &manifest_items[knowledge_id];
            let derived =
                feedback_event_id(base_event_id.as_deref().unwrap_or_default(), knowledge_id);
            let event = NewMemoryEvent {
                event_id: derived,
                event_kind: match request.action {
                    RenderFeedbackAction::Opened => MemoryEventKind::Opened,
                    _ => MemoryEventKind::Applied,
                },
                knowledge_id: Some(knowledge_id.to_owned()),
                revision_id: Some(revision_id.clone()),
                capture_id: None,
                occurred_at: request.occurred_at.clone(),
                scope: event_scope.clone(),
                decision_id: Some(manifest_decision.to_owned()),
                payload: serde_json::json!({}),
            };
            match append_access_memory_event_on_connection(&artifacts, connection, &event)? {
                MemoryEventWrite::Inserted => outcome.inserted += 1,
                MemoryEventWrite::Duplicate => outcome.duplicate += 1,
            }
        }
        // 显式引用 KnowledgeId 解析保持与访问投影一致（非法 ID 在进入投影前报错）。

        Ok(outcome)
    })
}

/// 记录 Web 搜索页已在 DOM 展示的曝光。
///
/// 只处理 `knowledge_ids` 与本 operation 持久 `slice_json.items` 的交集；不在 slice 的 ID
/// 计入 `ignored_unrendered` 且不产生任何事件或 manifest item。`revision_id` 与 `decision_id`
/// 均取自服务端持久 slice/decision，payload 沿用 `operation_slice_v1`。
/// 同一事务内按持久 decision 的 epoch/scope 建立或核对 render manifest header，
/// 并将本次校验通过的 items 做增量并集写入 manifest items（不删除既有 item、不覆盖冲突行）。
///
/// `scope` 语义：
/// - `Some(scope)`：规范化后作为曝光事件 scope；持久 decision 为 scoped 时由
///   `validate_decision_exposure` 强制要求两者一致，不一致整批报错回滚。
/// - `None`：因事件表 `scope_type` 非空，事件统一落在 `MemoryScope::global()` 桶
///   （`scope_type='global', scope_id=''`），与显式 `Some(MemoryScope::global())` 等价。
///
/// 普通 `exposed` 事件不推进 `rank_state_epoch` 或 retrieval `G`；同一 `operation_id`
/// 重投命中确定性 `event_id` 幂等返回 `duplicate`，新 run（新 `operation_id`）可再次曝光。
pub fn record_search_slice_exposed(
    store: &Store,
    operation_id: &str,
    scope: Option<&MemoryScope>,
    knowledge_ids: &[String],
    occurred_at: Option<&str>,
) -> Result<RenderFeedbackOutcome> {
    let operation_id = gswiki_domain::OperationId::from_value(operation_id.trim())
        .map_err(EngineError::InvalidData)?;
    let event_scope = match scope {
        Some(scope) => MemoryScope::new(scope.scope_type, &scope.scope_id)?,
        None => MemoryScope::global(),
    };
    let artifacts = store.artifact_store()?;

    with_immediate_transaction(store, |connection| {
        let row: Option<(String, String, Option<String>, Option<String>)> = connection
            .query_row(
                "SELECT r.slice_json, r.snapshot_id, d.decision_id, d.chain_json
                 FROM canonical_search_run r
                 LEFT JOIN canonical_recall_decision d
                   ON d.query_hash = r.query_hash AND d.snapshot_id = r.snapshot_id
                 WHERE r.operation_id = ?1
                 ORDER BY CASE WHEN d.decision_id IS NOT NULL AND EXISTS (
                     SELECT 1 FROM audit_artifacts a
                     WHERE a.operation_id = r.operation_id AND a.kind = 'fusion_root'
                       AND a.hash = json_extract(d.fusion_root_json, '$.hash')
                 ) THEN 0 ELSE 1 END, d.rowid DESC
                 LIMIT 1",
                [operation_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((slice_json, snapshot_id, decision_id, chain_json)) = row else {
            return Err(EngineError::NotFound(
                "canonical search run not found for operation_id".into(),
            ));
        };
        let decision_id = decision_id.ok_or_else(|| {
            EngineError::InvalidState(
                "canonical search run has no matching canonical_recall_decision".into(),
            )
        })?;
        if decision_id.trim().is_empty() {
            return Err(EngineError::InvalidState(
                "canonical recall decision_id is empty".into(),
            ));
        }
        let chain_json = chain_json.ok_or_else(|| {
            EngineError::InvalidState("canonical recall decision has no chain_json".into())
        })?;
        let chain: serde_json::Value = serde_json::from_str(&chain_json)?;
        let rank_state_epoch = i64::try_from(
            chain
                .get("rank_state_epoch")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        )
        .map_err(|_| EngineError::InvalidData("rank_state_epoch exceeds i64".into()))?;
        // header scope 取自本次曝光规范化后的 event_scope，使后续同 scope 的
        // Opened/Applied 能通过 manifest_scope_matches。global 对应 manifest 的 (None, None)
        //（manifest_scope_matches 约定 None scope_type 只匹配 request_scope=None）。
        let (header_scope_type, header_scope_id) =
            if event_scope.scope_type == MemoryScopeType::Global {
                (None, None)
            } else {
                (
                    Some(event_scope.scope_type.as_str().to_owned()),
                    Some(event_scope.scope_id.clone()),
                )
            };

        let slice: gswiki_domain::KnowledgeSlice = serde_json::from_str(&slice_json)?;
        if slice.operation_id != operation_id || slice.snapshot_id.as_str() != snapshot_id {
            return Err(EngineError::InvalidState(
                "persisted search slice does not match its run row".into(),
            ));
        }
        let mut slice_revisions = BTreeMap::new();
        for item in &slice.items {
            let kid = item.knowledge_id.as_str();
            let rev = item.revision_id.as_str();
            if slice_revisions
                .insert(kid, rev)
                .is_some_and(|prev| prev != rev)
            {
                return Err(EngineError::InvalidState(
                    "search slice contains conflicting revisions for one knowledge_id".into(),
                ));
            }
        }

        let unique_ids: BTreeSet<&str> = knowledge_ids.iter().map(String::as_str).collect();
        let mut outcome = RenderFeedbackOutcome::default();
        let mut validated_items = Vec::new();
        for knowledge_id in unique_ids {
            let Some(revision_id) = slice_revisions.get(knowledge_id) else {
                outcome.ignored_unrendered += 1;
                continue;
            };
            crate::search::validate_decision_exposure(
                &artifacts,
                connection,
                &decision_id,
                operation_id.as_str(),
                knowledge_id,
                revision_id,
                &event_scope,
            )?;
            validated_items.push((knowledge_id.to_owned(), (*revision_id).to_owned()));
        }

        type ManifestHeader = (Option<String>, Option<i64>, Option<String>, Option<String>);
        let existing_header: Option<ManifestHeader> = connection
            .query_row(
                "SELECT decision_id,rank_state_epoch,scope_type,scope_id
                 FROM canonical_memory_render_operation WHERE operation_id=?1",
                [operation_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((existing_decision, existing_epoch, _, _)) = existing_header {
            // unscoped chain 允许在同一 operation 下对不同 scope 多次曝光；manifest header
            // 保留首次写入的 scope，不覆盖、不因后续 scope 不同而整批失败。
            if existing_decision.as_deref() != Some(decision_id.as_str())
                || existing_epoch != Some(rank_state_epoch)
            {
                return Err(EngineError::InvalidData(format!(
                    "render manifest header conflict for operation {operation_id}"
                )));
            }
        } else {
            connection.execute(
                "INSERT INTO canonical_memory_render_operation(
                    operation_id,decision_id,rank_state_epoch,scope_type,scope_id,created_at
                 ) VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    operation_id.as_str(),
                    decision_id,
                    rank_state_epoch,
                    header_scope_type,
                    header_scope_id,
                    chrono::Utc::now().to_rfc3339(),
                ],
            )?;
        }

        for (knowledge_id, revision_id) in &validated_items {
            let existing_revision: Option<String> = connection
                .query_row(
                    "SELECT revision_id FROM canonical_memory_render_item
                     WHERE operation_id=?1 AND knowledge_id=?2",
                    params![operation_id.as_str(), knowledge_id],
                    |row| row.get(0),
                )
                .optional()?;
            match existing_revision {
                Some(existing) if existing == *revision_id => {}
                Some(_) => {
                    return Err(EngineError::InvalidData(format!(
                        "render manifest item revision conflict for {knowledge_id}"
                    )));
                }
                None => {
                    connection.execute(
                        "INSERT INTO canonical_memory_render_item(
                            operation_id,knowledge_id,revision_id
                         ) VALUES (?1,?2,?3)",
                        params![operation_id.as_str(), knowledge_id, revision_id],
                    )?;
                }
            }
        }

        for (knowledge_id, revision_id) in &validated_items {
            let event = NewMemoryEvent {
                event_id: exposed_event_id(operation_id.as_str(), &event_scope, knowledge_id)?,
                event_kind: MemoryEventKind::Exposed,
                knowledge_id: Some(knowledge_id.clone()),
                revision_id: Some(revision_id.clone()),
                capture_id: None,
                occurred_at: occurred_at.map(str::to_owned),
                scope: event_scope.clone(),
                decision_id: Some(decision_id.clone()),
                payload: serde_json::json!({
                    "operation_id": operation_id.as_str(),
                    "evidence": "operation_slice_v1",
                }),
            };
            match append_access_memory_event_on_connection(&artifacts, connection, &event)? {
                MemoryEventWrite::Inserted => outcome.inserted += 1,
                MemoryEventWrite::Duplicate => outcome.duplicate += 1,
            }
        }
        Ok(outcome)
    })
}

fn feedback_event_id(base_event_id: &str, knowledge_id: &str) -> String {
    let identity = serde_json::to_vec(&(base_event_id, knowledge_id)).unwrap_or_default();
    format!(
        "mev_feedback_{}",
        gswiki_domain::ContentHash::from_bytes(&identity).hex_suffix()
    )
}

fn parse_scope_type(value: &str) -> Result<MemoryScopeType> {
    match value {
        "global" => Ok(MemoryScopeType::Global),
        "harness" => Ok(MemoryScopeType::Harness),
        "agent" => Ok(MemoryScopeType::Agent),
        "session" => Ok(MemoryScopeType::Session),
        _ => Err(crate::search::decision_attribution_error()),
    }
}
