//! Palace 兼容的遗留记忆工具实现（memory_write / 实体检索）。

use super::*;

/// Capture one observation and promote it immediately.
///
/// The palace's `memory_write` was a direct write. GS Wiki separates staging from
/// promotion, so this captures, raises corroboration to the promotion threshold
/// and drains the consolidator for that entry — same visible effect for callers,
/// same provenance for the graph.
pub(crate) fn write_memory(
    store: &mut gswiki_engine::Store,
    content: &str,
    kind: &str,
    tags: &[String],
    entities: &[String],
    harness: &str,
) -> gswiki_engine::Result<Value> {
    use gswiki_engine::capture::{capture, CaptureInput, CaptureKind};

    let capture_kind = match kind {
        "behavior" => CaptureKind::Preference,
        "knowledge" => CaptureKind::Fact,
        other => CaptureKind::parse(other).unwrap_or(CaptureKind::Fact),
    };
    let subject = entities
        .first()
        .cloned()
        .or_else(|| tags.first().cloned())
        .unwrap_or_else(|| "memory".to_owned());
    let result = capture(
        store,
        CaptureInput {
            content: content.to_owned(),
            kind: capture_kind,
            subject: Some(subject),
            session_id: None,
            harness_id: harness.to_owned(),
            tags: tags.to_vec(),
            source_ref: None,
            confidence: Some(0.9),
        },
    )?;
    let threshold = capture_kind.promotion_threshold();
    store.connection().execute(
        "UPDATE canonical_capture SET corroborations = MAX(corroborations, ?2)
         WHERE capture_id = ?1 AND status = 'pending'",
        rusqlite::params![result.capture_id.as_str(), i64::from(threshold)],
    )?;
    let report = gswiki_engine::consolidate(store, false)?;
    let record: Option<String> = store
        .connection()
        .query_row(
            "SELECT knowledge_id FROM canonical_capture WHERE capture_id = ?1",
            [result.capture_id.as_str()],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    Ok(json!({
        "capture_id": result.capture_id.as_str(),
        "knowledge_id": record,
        "promoted": report.promoted,
        "kind": capture_kind.as_str()
    }))
}

/// Knowledge objects whose title matches an entity name.
pub(crate) fn entity_memories(
    store: &gswiki_engine::Store,
    entity: &str,
    limit: u32,
) -> gswiki_engine::Result<Vec<Value>> {
    let mut statement = store.connection().prepare(
        "SELECT ko.knowledge_id, ko.kind,
                COALESCE(json_extract(kr.payload_json,'$.value.name'),
                         json_extract(kr.payload_json,'$.value.title'),
                         substr(json_extract(kr.payload_json,'$.value.claim_text'),1,200),''),
                COALESCE(json_extract(kr.payload_json,'$.value.summary'),'')
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.state='active'
           AND (json_extract(kr.payload_json,'$.value.name') = ?1
                OR json_extract(kr.payload_json,'$.value.name') LIKE ?2)
         LIMIT ?3",
    )?;
    let pattern = format!("%{entity}%");
    let rows = statement.query_map(
        rusqlite::params![entity, pattern, i64::from(limit.clamp(1, 200))],
        |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "type": row.get::<_, String>(1)?,
                "content": row.get::<_, String>(2)?,
                "summary": row.get::<_, String>(3)?
            }))
        },
    )?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Relations touching an entity, optionally filtered to one counterpart.
pub(crate) fn entity_relations(
    store: &gswiki_engine::Store,
    entity1: &str,
    entity2: Option<&str>,
) -> gswiki_engine::Result<Vec<Value>> {
    let mut statement = store.connection().prepare(
        "SELECT d.predicate, d.family, d.subject_id, d.object_id, d.cross_domain
         FROM canonical_relation_dim d
         WHERE d.subject_id IN (
                 SELECT ko.knowledge_id FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.state='active' AND json_extract(kr.payload_json,'$.value.name') = ?1)
           AND (?2 IS NULL OR d.object_id IN (
                 SELECT ko.knowledge_id FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.state='active' AND json_extract(kr.payload_json,'$.value.name') = ?2))
         LIMIT 100",
    )?;
    let rows = statement.query_map(rusqlite::params![entity1, entity2], |row| {
        Ok(json!({
            "predicate": row.get::<_, String>(0)?,
            "family": row.get::<_, String>(1)?,
            "subject_id": row.get::<_, String>(2)?,
            "object_id": row.get::<_, String>(3)?,
            "cross_domain": row.get::<_, i64>(4)? != 0
        }))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}
