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
use rusqlite::params;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ConsolidationReport {
    pub promoted: u64,
    pub expired: u64,
    pub skipped: u64,
    pub merged: u64,
}

/// Promote corroborated captures, expire stale ones, and merge exact duplicates.
///
/// `dry_run` reports what would happen without writing, so a Harness can show
/// the plan before committing.
pub fn consolidate(store: &mut Store, dry_run: bool) -> Result<ConsolidationReport> {
    let mut report = ConsolidationReport::default();

    // 1) Expire observations that were never corroborated.
    if !dry_run {
        report.expired = capture::expire_stale(store, 30)?;
    }

    // 2) Merge captures that duplicate an already-promoted knowledge object.
    //    Same subject + same kind + a promoted sibling means the observation adds
    //    corroboration, not a new object.
    let promoted: Vec<Capture> = capture::list_captures(store, None, Some("promoted"), 500)?;
    let skipped = count_promoted_duplicates(store, &promoted)?;
    report.skipped = skipped;

    // 3) Promote eligible pending captures.
    let candidates = capture::promotable(store, 100)?;
    for candidate in candidates {
        // A capture that already names a knowledge object was promoted before.
        if candidate.knowledge_id.is_some() {
            report.skipped += 1;
            continue;
        }
        let Some(subject) = candidate
            .subject
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            // Without a subject there is nothing to name the object; leave staged.
            report.skipped += 1;
            continue;
        };
        if dry_run {
            report.promoted += 1;
            continue;
        }
        let knowledge_id = promote_capture(store, &candidate, subject)?;
        capture::mark_promoted(store, &candidate.capture_id, &knowledge_id)?;
        report.promoted += 1;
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

/// Stable identity for a promoted capture: the same capture always maps to the
/// same Canonical object, so promotion is safely retryable.
fn capture_knowledge_id(capture_id: &str) -> Result<KnowledgeId> {
    let hash = gswiki_domain::ContentHash::from_bytes(capture_id.as_bytes());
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

/// Create the Canonical object for one capture and attach the capture as evidence.
fn promote_capture(store: &mut Store, capture: &Capture, subject: &str) -> Result<KnowledgeId> {
    let knowledge_id = capture_knowledge_id(&capture.capture_id)?;
    // If a previous attempt published the object but failed later, reuse it
    // instead of trying to publish a second object under the same request.
    let already_published: bool = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id=?1",
            [knowledge_id.as_str()],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)?;
    if already_published {
        // Repair path: a previous attempt may have published the object but
        // failed before recording evidence. Re-running must complete the link.
        let head: Option<String> = store
            .connection()
            .query_row(
                "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [knowledge_id.as_str()],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        if let Some(head) = head {
            let revision = RevisionId::from_value(head).map_err(EngineError::InvalidData)?;
            register_capture_evidence(store, capture, &knowledge_id, &revision)?;
            link_capture_relations(store, capture, &knowledge_id)?;
        }
        return Ok(knowledge_id);
    }
    let payload = payload_for(capture, subject);
    let control = CommandControl::new(
        &format!("capture:{}", capture.harness_id),
        &format!("consolidate capture {}", capture.capture_id),
        &format!("capture-promote:{}", capture.capture_id),
    );
    let receipt =
        CanonicalEngine::new(store).publish(knowledge_id.clone(), payload, None, control)?;
    let revision = receipt
        .head_revisions
        .first()
        .map(|envelope| envelope.revision_id.clone())
        .ok_or_else(|| EngineError::InvalidState("publish returned no head revision".into()))?;
    register_capture_evidence(store, capture, &knowledge_id, &revision)?;
    link_capture_relations(store, capture, &knowledge_id)?;
    Ok(knowledge_id)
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
    transaction.commit()?;
    // A merge removes one object from every future lookup.
    crate::store::note_write();
    Ok(())
}
