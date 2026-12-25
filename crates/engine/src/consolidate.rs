//! Consolidation: turn corroborated captures into Canonical knowledge.
//!
//! This is the bridge between the fast write path and the governed graph. It
//! runs on demand (`gswiki consolidate`) or from a Harness heartbeat, and it is
//! idempotent: a capture that already maps to a knowledge object is skipped.
//!
//! Promotion policy is deliberately conservative. A capture becomes a Concept
//! only when it carries a subject and enough corroboration; otherwise it stays
//! staged. Nothing here fabricates relations — it creates the object and links
//! the capture as evidence so the provenance survives.

use crate::canonical::CanonicalEngine;
use crate::{
    capture::{self, Capture},
    CommandControl, EngineError, EvidenceService, RegisterEvidenceInput, Result, Store,
};
use chrono::Utc;
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, EvidenceId, KnowledgeId, RevisionId,
    SourceId, SourceRevisionId, ValidInterval,
};
use rusqlite::{params, OptionalExtension};

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ConsolidationReport {
    pub promoted: u64,
    pub expired: u64,
    pub skipped: u64,
    pub merged: u64,
    #[serde(default)]
    pub promoted_knowledge_ids: Vec<String>,
}

/// Promote corroborated captures, expire stale ones, and merge exact duplicates.
///
/// `dry_run` reports what would happen without writing, so a Harness can show
/// the plan before committing.
pub fn consolidate(store: &mut Store, dry_run: bool) -> Result<ConsolidationReport> {
    let mut report = ConsolidationReport::default();

    // 1) Merge captures that duplicate an already-promoted knowledge object.
    //    Same subject + same kind + a promoted sibling means the observation adds
    //    corroboration, not a new object.
    let promoted: Vec<Capture> = capture::list_captures(store, None, Some("promoted"), 500)?;
    let skipped = count_promoted_duplicates(store, &promoted)?;
    report.skipped = skipped;

    // 2) Promote eligible pending captures.
    let candidates = capture::promotable(store, 100)?;
    for candidate in candidates {
        let subject = candidate
            .subject
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| capture::derive_subject(&candidate.content));
        if subject.is_empty() {
            // An old row with no derivable name cannot be promoted. The expiry
            // SQL removes it once stale instead of leaving it here forever.
            report.skipped += 1;
            continue;
        }
        if dry_run {
            report.promoted += 1;
            continue;
        }
        let knowledge_id = promote_capture(store, &candidate, &subject)?;
        report.promoted += 1;
        report
            .promoted_knowledge_ids
            .push(knowledge_id.as_str().to_owned());
    }

    // 3) Expire only after promotion. Captures beyond the promotion limit still
    // remain eligible and are protected by expire_stale's per-kind threshold.
    if !dry_run {
        report.expired = capture::expire_stale(store, 30)?;
    }

    Ok(report)
}

fn count_promoted_duplicates(store: &Store, promoted: &[Capture]) -> Result<u64> {
    let mut duplicates = 0_u64;
    for capture in promoted {
        if capture.knowledge_id.is_none() {
            continue;
        }
        let still: Option<String> = store
            .connection()
            .query_row(
                "SELECT capture_id FROM canonical_capture
                 WHERE harness_id=?1 AND kind=?2 AND normalized=?3
                   AND status='pending' LIMIT 1",
                params![
                    capture.harness_id,
                    capture.kind,
                    normalize(&capture.content)
                ],
                |row| row.get(0),
            )
            .ok();
        if still.is_some() {
            duplicates += 1;
        }
    }
    Ok(duplicates)
}

/// Stable identity shared by staging and normal capture promotion.
fn capture_knowledge_id(capture: &Capture, subject: &str) -> Result<KnowledgeId> {
    let identity = serde_json::to_vec(&(
        "capture-knowledge",
        2_u8,
        capture.kind.as_str(),
        subject,
        capture.content.trim(),
    ))?;
    knowledge_id_from_hash(&identity)
}

fn legacy_content_knowledge_id(content: &str) -> Result<KnowledgeId> {
    knowledge_id_from_hash(content.trim().as_bytes())
}

/// Identity used by the original consolidator. It remains a repair fallback so
/// an old partially published object never forces a replacement content object.
fn legacy_capture_knowledge_id(capture_id: &str) -> Result<KnowledgeId> {
    knowledge_id_from_hash(capture_id.as_bytes())
}

fn knowledge_id_from_hash(bytes: &[u8]) -> Result<KnowledgeId> {
    let hash = gswiki_domain::ContentHash::from_bytes(bytes);
    let value = hash
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(hash.as_str());
    KnowledgeId::from_value(format!("kno_capture_{}", &value[..24]))
        .map_err(EngineError::InvalidData)
}

fn normalize(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Publish or repair one capture, then mark it promoted. Both the normal
/// consolidator and immediate staging writes use this exact path.
pub(crate) fn promote_capture(
    store: &mut Store,
    capture: &Capture,
    subject: &str,
) -> Result<KnowledgeId> {
    if capture.subject.as_deref().map(str::trim) != Some(subject) {
        store.connection().execute(
            "UPDATE canonical_capture SET subject=?2 WHERE capture_id=?1",
            params![capture.capture_id, subject],
        )?;
    }
    let recorded_id = capture
        .knowledge_id
        .as_deref()
        .map(|value| KnowledgeId::from_value(value).map_err(EngineError::InvalidData))
        .transpose()?;
    let semantic_id = capture_knowledge_id(capture, subject)?;
    let legacy_content_id = legacy_content_knowledge_id(&capture.content)?;
    let legacy_capture_id = legacy_capture_knowledge_id(&capture.capture_id)?;
    let desired_payload = payload_for(capture, subject);

    let (knowledge_id, existing_head) = if let Some(recorded_id) = recorded_id {
        let head = head_revision(store, &recorded_id)?;
        (recorded_id, head)
    } else {
        let mut selected = None;
        if let Some(head) = head_revision(store, &semantic_id)? {
            if current_payload(store, &semantic_id)?.as_ref() != Some(&desired_payload) {
                return Err(EngineError::InvalidState(format!(
                    "semantic capture identity {} has an incompatible payload",
                    semantic_id.as_str()
                )));
            }
            selected = Some((semantic_id.clone(), Some(head)));
        }
        if selected.is_none() {
            for legacy_id in [legacy_content_id, legacy_capture_id] {
                if let Some(head) = head_revision(store, &legacy_id)? {
                    if legacy_reuse_compatible(
                        store,
                        capture,
                        subject,
                        &legacy_id,
                        &desired_payload,
                    )? {
                        selected = Some((legacy_id, Some(head)));
                        break;
                    }
                }
            }
        }
        selected.unwrap_or((semantic_id, None))
    };

    let revision = if let Some(revision) = existing_head {
        revision
    } else {
        let control = CommandControl::new(
            &format!("capture:{}", capture.harness_id),
            &format!("consolidate capture {}", capture.capture_id),
            &format!("capture-promote:{}", capture.capture_id),
        );
        let receipt = CanonicalEngine::new(store).publish(
            knowledge_id.clone(),
            desired_payload,
            None,
            control,
        )?;
        receipt
            .head_revisions
            .first()
            .map(|envelope| envelope.revision_id.clone())
            .ok_or_else(|| EngineError::InvalidState("publish returned no head revision".into()))?
    };

    register_capture_evidence(store, capture, &knowledge_id, &revision)?;
    link_capture_relations(store, capture, &knowledge_id)?;
    mark_capture_memory_kind(store, capture, &knowledge_id)?;
    if capture.status == "pending" {
        capture::mark_promoted(store, &capture.capture_id, &knowledge_id)?;
    }
    Ok(knowledge_id)
}

fn head_revision(store: &Store, knowledge_id: &KnowledgeId) -> Result<Option<RevisionId>> {
    let head = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [knowledge_id.as_str()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    head.map(|value| RevisionId::from_value(value).map_err(EngineError::InvalidData))
        .transpose()
}

fn current_payload(store: &Store, knowledge_id: &KnowledgeId) -> Result<Option<CanonicalPayload>> {
    let payload: Option<String> = store
        .connection()
        .query_row(
            "SELECT kr.payload_json FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision
             WHERE ko.knowledge_id=?1",
            [knowledge_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    payload
        .map(|value| serde_json::from_str(&value).map_err(EngineError::from))
        .transpose()
}

/// Legacy ids omitted semantic fields, so both the object payload and every
/// capture already mapped to it must agree before another observation can join.
fn legacy_reuse_compatible(
    store: &Store,
    capture: &Capture,
    subject: &str,
    knowledge_id: &KnowledgeId,
    desired_payload: &CanonicalPayload,
) -> Result<bool> {
    let actual_payload = current_payload(store, knowledge_id)?;
    let legacy_staging_assertion = capture.source_ref.as_deref() == Some("staging")
        && matches!(
            actual_payload.as_ref(),
            Some(CanonicalPayload::Assertion(payload))
                if payload.form == AssertionForm::Claim
                    && payload.claim_text.as_deref() == Some(capture.content.trim())
        );
    if actual_payload.as_ref() != Some(desired_payload) && !legacy_staging_assertion {
        return Ok(false);
    }
    let mut statement = store.connection().prepare(
        "SELECT kind,subject,content FROM canonical_capture
         WHERE knowledge_id=?1 AND capture_id<>?2",
    )?;
    let rows = statement.query_map(params![knowledge_id.as_str(), capture.capture_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (other_kind, other_subject, other_content) = row?;
        let other_subject = other_subject
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| capture::derive_subject(&other_content));
        if other_kind != capture.kind
            || other_subject != subject
            || other_content.trim() != capture.content.trim()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn mark_capture_memory_kind(
    store: &Store,
    capture: &Capture,
    knowledge_id: &KnowledgeId,
) -> Result<()> {
    crate::memory_kind::ensure_table(store)?;
    let expected = crate::memory_kind::MemoryKind::from_capture_kind(&capture.kind);
    let existing: Option<(Option<String>, String)> = store
        .connection()
        .query_row(
            "SELECT source_kind,memory_kind FROM canonical_memory_kind WHERE knowledge_id=?1",
            [knowledge_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if existing.is_some_and(|(source_kind, memory_kind)| {
        source_kind
            .as_deref()
            .is_some_and(|source| source != capture.kind.as_str())
            || memory_kind != expected.as_str()
    }) {
        return Ok(());
    }
    crate::memory_kind::mark_kind(
        store,
        knowledge_id.as_str(),
        expected,
        Some(&capture.kind),
        capture.session_id.as_deref(),
        capture.confidence,
    )
}

/// Record the capture as evidence for the promoted object.
///
/// Kept separate so the promotion retry path can complete a half-finished run
/// without publishing a second object.
fn register_capture_evidence(
    store: &Store,
    capture: &Capture,
    knowledge_id: &KnowledgeId,
    revision: &RevisionId,
) -> Result<()> {
    // The capture itself is the source. Registering it through EvidenceService
    // keeps the promoted object traceable to who observed it and when, using the
    // same source/revision/evidence model as every other knowledge object.
    let content_hash = gswiki_domain::ContentHash::from_bytes(capture.content.as_bytes());
    let source_id = SourceId::from_value(format!("src_harness_{}", capture.harness_id))
        .map_err(EngineError::InvalidData)?;
    let source_revision_id =
        SourceRevisionId::from_value(format!("srev_capture_{}", capture.capture_id))
            .map_err(EngineError::InvalidData)?;
    let evidence_id = EvidenceId::from_value(format!("evi_{}", capture.capture_id))
        .map_err(EngineError::InvalidData)?;
    let service = EvidenceService::new(store);
    service.register_source(
        &source_id,
        "harness_capture",
        &format!("harness:{}", capture.harness_id),
    )?;
    service.register_source_revision(
        &source_revision_id,
        &source_id,
        Some(&capture.created_at),
        content_hash.as_str(),
        &capture.created_at,
    )?;
    service.register_evidence(&RegisterEvidenceInput {
        evidence_id: &evidence_id,
        source_revision_id: &source_revision_id,
        locator: capture.source_ref.as_deref().unwrap_or(&capture.capture_id),
        excerpt: &capture.content,
        content_hash: content_hash.as_str(),
        subject_id: knowledge_id,
        subject_revision: revision,
        effect: "supports",
    })?;
    Ok(())
}

/// Predicate that expresses what a capture kind asserts about its subject.
fn capture_predicate(kind: &str) -> &'static str {
    match kind {
        "preference" => "PREFERS",
        "decision" => "DECIDES",
        "gotcha" => "TRAPS",
        "reference" => "CITES",
        _ => "ABOUT",
    }
}

/// Link a promoted capture to existing knowledge its text refers to.
///
/// This is the part that keeps the graph growing: without it every capture is an
/// isolated node, and the relation dimension freezes while the node count climbs.
/// Edges come from the lexical index (real co-occurrence), never from embeddings,
/// because a similarity score is not evidence of a relation.
fn link_capture_relations(
    store: &mut Store,
    capture: &Capture,
    knowledge_id: &KnowledgeId,
) -> Result<u64> {
    let terms = notable_terms(&capture.content);
    if terms.is_empty() {
        return Ok(0);
    }
    // Candidate targets: high-signal concepts/topics matching the capture text.
    let mut candidates: Vec<KnowledgeId> = Vec::new();
    for term in terms.iter().take(6) {
        let mut statement = store.connection().prepare(
            "SELECT ko.knowledge_id FROM knowledge_object ko
             JOIN canonical_search_document sd ON sd.knowledge_id = ko.knowledge_id
             WHERE ko.state='active' AND ko.kind IN ('concept','topic')
               AND ko.knowledge_id <> ?1
               AND sd.title LIKE ?2
             ORDER BY LENGTH(sd.title) LIMIT 4",
        )?;
        let rows = statement
            .query_map(params![knowledge_id.as_str(), format!("%{term}%")], |row| {
                row.get::<_, String>(0)
            })?;
        for row in rows {
            let id = KnowledgeId::from_value(row?).map_err(EngineError::InvalidData)?;
            if !candidates.contains(&id) {
                candidates.push(id);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(0);
    }

    let predicate = capture_predicate(&capture.kind);
    let mut created = 0_u64;
    for target in candidates.into_iter().take(4) {
        let relation_id = KnowledgeId::new();
        let payload = CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Relation,
            claim_text: None,
            relation: Some(gswiki_domain::RelationPayload {
                predicate_id: predicate.to_owned(),
                participants: vec![
                    gswiki_domain::RoleParticipant {
                        role_id: "subject".to_owned(),
                        ordinal: 0,
                        target: gswiki_domain::ParticipantTarget::Knowledge {
                            id: knowledge_id.clone(),
                            basis_revision: None,
                        },
                    },
                    gswiki_domain::RoleParticipant {
                        role_id: "object".to_owned(),
                        ordinal: 1,
                        target: gswiki_domain::ParticipantTarget::Knowledge {
                            id: target.clone(),
                            basis_revision: None,
                        },
                    },
                ],
                strength: None,
                distribution: None,
            }),
            valid: ValidInterval::unknown(),
        });
        let control = CommandControl::new(
            "consolidation",
            &format!("link capture {}", capture.capture_id),
            &format!("capture-link:{}:{:?}", capture.capture_id, target),
        );
        match CanonicalEngine::new(store).publish(relation_id, payload, None, control) {
            Ok(_) => created += 1,
            // A failed edge must not abort promotion; the capture itself landed.
            Err(_) => continue,
        }
    }
    Ok(created)
}

/// Pull the most distinctive tokens out of a short observation.
///
/// Deliberately simple: captures are one or two sentences, and the goal is an
/// observable link to existing knowledge, not entity resolution.
fn notable_terms(content: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for raw in content.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | '，'
                    | '。'
                    | '；'
                    | ';'
                    | '：'
                    | ':'
                    | '('
                    | ')'
                    | '（'
                    | '）'
                    | '`'
                    | '"'
                    | '\''
            )
    }) {
        let term = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
        if term.chars().count() < 3 || term.chars().count() > 32 {
            continue;
        }
        let lowered = term.to_lowercase();
        if terms.contains(&lowered) {
            continue;
        }
        terms.push(lowered);
    }
    terms
}

fn payload_for(capture: &Capture, subject: &str) -> CanonicalPayload {
    match capture.kind.as_str() {
        "preference" | "decision" => CanonicalPayload::Topic {
            name: subject.to_owned(),
            description: capture.content.clone(),
        },
        "gotcha" | "fact" => CanonicalPayload::Concept {
            name: subject.to_owned(),
            aliases: Vec::new(),
            summary: capture.content.clone(),
        },
        _ => CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Claim,
            claim_text: Some(capture.content.clone()),
            relation: None,
            valid: ValidInterval::unknown(),
        }),
    }
}

/// Ranking weight for a knowledge object, combining review state and usage.
///
/// Memory that is never retrieved should fade; memory that is retrieved and
/// reviewed should rise. This is what makes recall improve over time instead of
/// returning the same static ordering forever.
pub fn recency_weight(store: &Store, knowledge_id: &KnowledgeId) -> Result<f64> {
    let row: Option<(f64, i64, Option<String>, Option<String>)> = store
        .connection()
        .query_row(
            "SELECT importance, COALESCE(access_count,0), last_accessed_at, last_reviewed_at
             FROM canonical_memory_state WHERE knowledge_id=?1",
            [knowledge_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .ok();
    let Some((importance, access_count, last_accessed, last_reviewed)) = row else {
        // Never touched: neutral, slightly discounted so reviewed knowledge wins ties.
        return Ok(0.9);
    };
    let now = Utc::now();
    let last = last_accessed.or(last_reviewed);
    let freshness = match last.as_deref().and_then(parse_time) {
        Some(timestamp) => {
            let days = (now - timestamp).num_seconds().max(0) as f64 / 86_400.0;
            // Half-life of 45 days on recency.
            (-days / 45.0).exp().clamp(0.2, 1.0)
        }
        None => 0.5,
    };
    let usage = (1.0 + access_count as f64).ln() / 4.0;
    Ok((importance * 0.5 + usage * 0.3 + freshness * 0.2).clamp(0.0, 1.3))
}

fn parse_time(value: &str) -> Option<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

/// Merge a duplicate knowledge object into a survivor.
///
/// Used by cleaning proposals after explicit confirmation. Records the redirect
/// so old identifiers keep resolving instead of dangling.
pub fn merge_objects(
    store: &mut Store,
    survivor: &KnowledgeId,
    duplicate: &KnowledgeId,
    reason: &str,
) -> Result<()> {
    if survivor == duplicate {
        return Err(EngineError::InvalidData(
            "cannot merge an object into itself".into(),
        ));
    }
    let transaction = store.connection_mut().transaction()?;
    let duplicate_active: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id=?1 AND state='active'",
        [duplicate.as_str()],
        |row| row.get(0),
    )?;
    if duplicate_active == 0 {
        return Err(EngineError::NotFound(format!(
            "active knowledge {duplicate}"
        )));
    }
    transaction.execute(
        "INSERT OR REPLACE INTO identity_redirect(source_id,target_id,changeset_id,created_at)
         VALUES (?1,?2,?3,?4)",
        params![
            duplicate.as_str(),
            survivor.as_str(),
            format!(
                "merge:{}",
                gswiki_domain::ContentHash::from_bytes(reason.as_bytes()).hex_suffix()
            ),
            Utc::now().to_rfc3339()
        ],
    )?;
    transaction.execute(
        "UPDATE knowledge_object SET state='merged', updated_at=?2 WHERE knowledge_id=?1",
        params![duplicate.as_str(), Utc::now().to_rfc3339()],
    )?;
    crate::retrieval::advance_retrieval_generation(&transaction)?;
    transaction.commit()?;
    // A merge removes one object from every future lookup.
    crate::store::note_write();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CaptureInput, CaptureKind};

    #[test]
    fn consolidate_reports_promoted_knowledge_ids_and_dry_run_reports_none() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let input = CaptureInput {
            harness_id: "test-harness".into(),
            session_id: None,
            kind: CaptureKind::Preference,
            content: "Promoted preference keeps exact knowledge id reporting".into(),
            subject: Some("Promotion reporting".into()),
            tags: vec![],
            source_ref: None,
            confidence: None,
        };
        capture::capture(&mut store, input.clone()).unwrap();
        capture::capture(&mut store, input).unwrap();

        let preview = consolidate(&mut store, true).unwrap();
        assert!(preview.promoted_knowledge_ids.is_empty());
        let report = consolidate(&mut store, false).unwrap();
        assert_eq!(report.promoted, 1);
        assert_eq!(report.promoted_knowledge_ids.len(), 1);
        let promoted = capture::list_captures(&store, None, Some("promoted"), 10).unwrap();
        assert_eq!(
            report.promoted_knowledge_ids[0],
            promoted[0].knowledge_id.clone().unwrap()
        );
        let legacy_json = serde_json::json!({"promoted":0,"expired":0,"skipped":0,"merged":0});
        let decoded: ConsolidationReport = serde_json::from_value(legacy_json).unwrap();
        assert!(decoded.promoted_knowledge_ids.is_empty());
    }
}
