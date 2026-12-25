//! Derived knowledge dimensions: trust, time, and relation class.
//!
//! The Canonical payload is intentionally narrow — a concept is a name, aliases
//! and a summary; an assertion is text or a relation. Everything else the source
//! knew about a record (who vouched for it, when it was recorded, whether a
//! relation is semantic or mere co-occurrence) was dropped at promotion.
//!
//! That is a dimension gap, not a cosmetic one: an agent cannot ask "what was
//! true last month", cannot prefer verified knowledge over inferred, and cannot
//! tell a real dependency edge from two words appearing on the same page.
//!
//! Signals live in their own derived table so they stay rebuildable and never
//! mutate an immutable revision.

use crate::{EngineError, Result, Store};
use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension};

/// How strongly the origin of a knowledge object vouches for it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Authority {
    Unknown,
    Inferred,
    Stated,
    Verified,
    Confirmed,
}

impl Authority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Inferred => "inferred",
            Self::Stated => "stated",
            Self::Verified => "verified",
            Self::Confirmed => "confirmed",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "inferred" => Self::Inferred,
            "stated" => Self::Stated,
            "verified" => Self::Verified,
            "confirmed" => Self::Confirmed,
            _ => Self::Unknown,
        }
    }

    /// Ranking multiplier. Verified knowledge outranks a model's inference, but
    /// never so much that a relevant inferred result is buried entirely.
    pub fn weight(self) -> f64 {
        match self {
            Self::Unknown => 0.85,
            Self::Inferred => 0.9,
            Self::Stated => 1.0,
            Self::Verified => 1.15,
            Self::Confirmed => 1.25,
        }
    }
}

/// A relation is either a semantic claim or structural adjacency.
///
/// 94,117 of the imported relations are co-occurrence or containment. Treating
/// those as knowledge relations inflates the graph and misleads graph expansion:
/// "these two concepts appear in the same document" is not a claim about them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationClass {
    Semantic,
    Structural,
}

impl RelationClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Semantic => "semantic",
            Self::Structural => "structural",
        }
    }

    /// Binary view used by the signal layer.
    ///
    /// Derived from `relation::classify` so there is one taxonomy, not two. The
    /// prior implementation kept its own predicate list and drifted from the
    /// relation layer as soon as multi-label types were introduced.
    pub fn classify(predicate: &str) -> Self {
        let spec = crate::relation::classify(predicate);
        if spec.knowledge_types().is_empty() {
            Self::Structural
        } else {
            Self::Semantic
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Signal {
    pub knowledge_id: String,
    pub revision_id: String,
    pub authority: String,
    pub confidence: f64,
    pub relation_class: String,
    pub recorded_from: Option<String>,
    pub recorded_to: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SignalReport {
    pub signals: u64,
    pub with_time: u64,
    pub semantic_relations: u64,
    pub structural_relations: u64,
}

/// Rebuild signal rows for every active knowledge object.
///
/// Reads only the raw import plus the promoted payloads, so it can run at any
/// time and never depends on prior signal state.
pub fn rebuild_signals(store: &mut Store) -> Result<SignalReport> {
    let transaction = store.connection_mut().transaction()?;
    const EFFECTIVE_PROJECTION: &str = "SELECT json_array(
            knowledge_id,revision_id,authority,confidence,relation_class,recorded_from,recorded_to
         ) FROM canonical_signal ORDER BY knowledge_id";
    let before = crate::retrieval::projection_fingerprint(&transaction, EFFECTIVE_PROJECTION)?;
    transaction.execute("DELETE FROM canonical_signal", [])?;

    // [修改内容→影响范围→验证方式] Legacy verification words are claims, not
    // verification: assertion_assessment has no verdict and cannot promote them.
    // The signal regression test fixes this conservative mapping.
    transaction.execute(
        "INSERT INTO canonical_signal(
            knowledge_id, revision_id, authority, confidence, relation_class,
            recorded_from, recorded_to, updated_at
         )
         SELECT
            l.knowledge_id,
            l.revision_id,
            CASE
                WHEN LOWER(TRIM(COALESCE(json_extract(r.raw_json, '$.authority'), '')))
                     IN ('verified','confirmed') THEN 'stated'
                ELSE COALESCE(
                    json_extract(r.raw_json, '$.authority'),
                    CASE WHEN json_extract(r.raw_json, '$.confidence') IS NOT NULL
                         THEN 'stated' ELSE 'unknown' END
                )
            END,
            COALESCE(json_extract(r.raw_json, '$.confidence'), 0.5),
            'none',
            COALESCE(
                json_extract(r.raw_json, '$.created_at'),
                json_extract(r.raw_json, '$.last_validated')
            ),
            NULL,
            ?1
         FROM canonical_legacy_link l
         JOIN legacy_records r
           ON r.importer = l.importer AND r.external_id = l.external_id
         WHERE l.link_kind = 'node'
         ON CONFLICT(knowledge_id) DO UPDATE SET
            authority = excluded.authority,
            confidence = excluded.confidence,
            recorded_from = excluded.recorded_from,
            updated_at = excluded.updated_at",
        params![Utc::now().to_rfc3339()],
    )?;

    // Objects that were not imported from a legacy source (captures promoted by
    // consolidation) still need a signal row, or they rank below everything else
    // and cannot be time-filtered.
    transaction.execute(
        "INSERT INTO canonical_signal(
            knowledge_id, revision_id, authority, confidence, relation_class,
            recorded_from, recorded_to, updated_at
         )
         SELECT ko.knowledge_id, ko.head_revision, 'stated', 0.6, 'none',
                NULL, NULL, ?1
         FROM knowledge_object ko
         WHERE ko.state = 'active'
           AND ko.head_revision IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM canonical_signal s WHERE s.knowledge_id = ko.knowledge_id
           )
         ON CONFLICT(knowledge_id) DO NOTHING",
        params![Utc::now().to_rfc3339()],
    )?;

    // Relation objects: classify by predicate and carry the raw weight as
    // confidence when the source provided one.
    let relations: Vec<(String, String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT ko.knowledge_id, ko.head_revision, kr.payload_json
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state = 'active' AND ko.kind = 'assertion'
               AND json_extract(kr.payload_json, '$.value.form') = 'relation'",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let now = Utc::now().to_rfc3339();
    for (knowledge_id, revision_id, payload) in relations {
        let value: serde_json::Value = serde_json::from_str(&payload)?;
        let predicate = value
            .get("value")
            .and_then(|value| value.get("relation"))
            .and_then(|relation| relation.get("predicate_id"))
            .and_then(|predicate| predicate.as_str())
            .unwrap_or("");
        let class = RelationClass::classify(predicate);
        let strength = value
            .get("value")
            .and_then(|value| value.get("relation"))
            .and_then(|relation| relation.get("strength"))
            .and_then(|strength| strength.get("value"))
            .and_then(|value| value.as_f64())
            .unwrap_or(0.5);
        transaction.execute(
            "INSERT INTO canonical_signal(
                knowledge_id, revision_id, authority, confidence, relation_class,
                recorded_from, recorded_to, updated_at
             ) VALUES (?1,?2,'stated',?3,?4,NULL,NULL,?5)
             ON CONFLICT(knowledge_id) DO UPDATE SET
                confidence = excluded.confidence,
                relation_class = excluded.relation_class,
                updated_at = excluded.updated_at",
            params![knowledge_id, revision_id, strength, class.as_str(), now],
        )?;
    }

    // Terminal objects (retracted/merged/deprecated) no longer get an "active" row, so a
    // time query had no way to learn they expired. Record when their validity ended:
    // `updated_at` is the best available timestamp for the state change.
    transaction.execute(
        "INSERT INTO canonical_signal(
            knowledge_id, revision_id, authority, confidence, relation_class,
            recorded_from, recorded_to, updated_at
         )
         SELECT ko.knowledge_id, COALESCE(ko.head_revision,''), 'stated', 0.6, 'none',
                NULL, ko.updated_at, ?1
         FROM knowledge_object ko
         WHERE ko.state <> 'active'
         ON CONFLICT(knowledge_id) DO UPDATE SET
            recorded_to = excluded.recorded_to,
            updated_at = excluded.updated_at",
        params![now],
    )?;

    let report = {
        let signals: i64 =
            transaction.query_row("SELECT COUNT(*) FROM canonical_signal", [], |row| {
                row.get(0)
            })?;
        let with_time: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM canonical_signal WHERE recorded_from IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        let semantic: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM canonical_signal WHERE relation_class = 'semantic'",
            [],
            |row| row.get(0),
        )?;
        let structural: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM canonical_signal WHERE relation_class = 'structural'",
            [],
            |row| row.get(0),
        )?;
        SignalReport {
            signals: signals as u64,
            with_time: with_time as u64,
            semantic_relations: semantic as u64,
            structural_relations: structural as u64,
        }
    };
    let after = crate::retrieval::projection_fingerprint(&transaction, EFFECTIVE_PROJECTION)?;
    if before == after {
        transaction.rollback()?;
    } else {
        crate::retrieval::advance_retrieval_generation(&transaction)?;
        transaction.commit()?;
    }
    Ok(report)
}

/// Trust multiplier for one knowledge object, defaulting to neutral.
pub fn authority_weight(store: &Store, knowledge_id: &str) -> Result<f64> {
    let authority: Option<String> = store
        .connection()
        .query_row(
            "SELECT authority FROM canonical_signal WHERE knowledge_id=?1",
            [knowledge_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(authority
        .map(|value| Authority::parse(&value).weight())
        .unwrap_or(1.0))
}

/// Three-valued validity at an instant.
///
/// The old API returned a bool and failed open: a missing row or unparsable timestamp
/// answered "valid", so a retracted object was indistinguishable from a live one. Unknown
/// is kept separate so callers can decide (the search filter keeps unknowns, but no
/// longer reports them as valid).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validity {
    Valid,
    Invalid,
    Unknown,
}

/// Whether a knowledge object is within its recorded validity window at `at`.
pub fn validity_at(store: &Store, knowledge_id: &str, at: DateTime<Utc>) -> Result<Validity> {
    let window: Option<(Option<String>, Option<String>)> = store
        .connection()
        .query_row(
            "SELECT recorded_from, recorded_to FROM canonical_signal WHERE knowledge_id=?1",
            [knowledge_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((from, to)) = window else {
        return Ok(Validity::Unknown);
    };
    if let Some(from) = from.as_deref().and_then(parse_time) {
        if at < from {
            return Ok(Validity::Invalid);
        }
    }
    if let Some(to) = to.as_deref().and_then(parse_time) {
        if at > to {
            return Ok(Validity::Invalid);
        }
    }
    Ok(Validity::Valid)
}

fn parse_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

/// Resolve an identifier through merge redirects.
///
/// Merged objects stay resolvable: a Harness that cached an old ID should get the
/// survivor, not a 404.
pub fn resolve_identity(store: &Store, knowledge_id: &str) -> Result<(String, bool)> {
    let mut current = knowledge_id.to_owned();
    let mut redirected = false;
    for _ in 0..16 {
        let target: Option<String> = store
            .connection()
            .query_row(
                "SELECT target_id FROM identity_redirect WHERE source_id=?1",
                [&current],
                |row| row.get(0),
            )
            .optional()?;
        match target {
            Some(next) => {
                current = next;
                redirected = true;
            }
            None => break,
        }
    }
    Ok((current, redirected))
}

/// Signal lookup for API responses.
pub fn load_signal(store: &Store, knowledge_id: &str) -> Result<Option<Signal>> {
    Ok(store
        .connection()
        .query_row(
            "SELECT knowledge_id, revision_id, authority, confidence, relation_class,
                    recorded_from, recorded_to
             FROM canonical_signal WHERE knowledge_id=?1",
            [knowledge_id],
            |row| {
                Ok(Signal {
                    knowledge_id: row.get(0)?,
                    revision_id: row.get(1)?,
                    authority: row.get(2)?,
                    confidence: row.get(3)?,
                    relation_class: row.get(4)?,
                    recorded_from: row.get(5)?,
                    recorded_to: row.get(6)?,
                })
            },
        )
        .optional()?)
}

/// A point-in-time view of the graph.
///
/// Returns knowledge recorded at or before `at`, with anything recorded later
/// excluded. This is what makes "what did we know in June" answerable.
pub fn timeline(store: &Store, at: DateTime<Utc>, limit: u32) -> Result<Vec<Signal>> {
    let limit = i64::from(limit.clamp(1, 500));
    let cutoff = at.to_rfc3339();
    let mut statement = store.connection().prepare(
        "SELECT s.knowledge_id, s.revision_id, s.authority, s.confidence,
                s.relation_class, s.recorded_from, s.recorded_to
         FROM canonical_signal s
         JOIN knowledge_object ko ON ko.knowledge_id = s.knowledge_id AND ko.state='active'
         WHERE s.recorded_from IS NULL OR s.recorded_from <= ?1
         ORDER BY s.recorded_from DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![cutoff, limit], |row| {
        Ok(Signal {
            knowledge_id: row.get(0)?,
            revision_id: row.get(1)?,
            authority: row.get(2)?,
            confidence: row.get(3)?,
            relation_class: row.get(4)?,
            recorded_from: row.get(5)?,
            recorded_to: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Validate a predicate string for relation publication.
pub fn normalize_predicate(predicate: &str) -> Result<String> {
    let trimmed = predicate.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return Err(EngineError::InvalidData(
            "predicate must contain 1..=64 characters".into(),
        ));
    }
    Ok(trimmed.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl, PruneMode};

    #[test]
    fn a_pruned_object_reports_invalid_after_its_expiry() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let knowledge_id = gswiki_domain::KnowledgeId::new();
        let receipt = CanonicalEngine::new(&mut store)
            .publish(
                knowledge_id.clone(),
                gswiki_domain::CanonicalPayload::Concept {
                    name: "Expiring Concept".into(),
                    aliases: vec![],
                    summary: "this will be retracted".into(),
                },
                None,
                CommandControl::new("signal-test", "publish", "signal-1"),
            )
            .unwrap();
        let revision = receipt.head_revisions[0].revision_id.clone();
        CanonicalEngine::new(&mut store)
            .prune(
                knowledge_id.clone(),
                revision,
                PruneMode::Retracted,
                CommandControl::new("signal-test", "retract", "signal-2"),
            )
            .unwrap();
        rebuild_signals(&mut store).unwrap();
        let now = Utc::now();
        // Before the recorded end the object was valid; after it, invalid. A missing
        // `recorded_to` used to make this answer "valid" forever.
        assert_eq!(
            validity_at(
                &store,
                knowledge_id.as_str(),
                now - chrono::Duration::hours(1)
            )
            .unwrap(),
            Validity::Valid
        );
        assert_eq!(
            validity_at(
                &store,
                knowledge_id.as_str(),
                now + chrono::Duration::hours(1)
            )
            .unwrap(),
            Validity::Invalid
        );
        // An object with no signal row is Unknown, not silently Valid.
        assert_eq!(
            validity_at(&store, "kno_absent", now).unwrap(),
            Validity::Unknown
        );
    }

    #[test]
    fn legacy_verification_words_are_stated_even_with_an_assessment_row() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let mut knowledge_ids = Vec::new();
        for (index, legacy_authority) in ["verified", "confirmed"].into_iter().enumerate() {
            let knowledge_id = gswiki_domain::KnowledgeId::new();
            let revision = CanonicalEngine::new(&mut store)
                .publish(
                    knowledge_id.clone(),
                    gswiki_domain::CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
                        form: gswiki_domain::AssertionForm::Claim,
                        claim_text: Some(format!("Synthetic legacy claim {index}")),
                        relation: None,
                        valid: gswiki_domain::ValidInterval::unknown(),
                    }),
                    None,
                    CommandControl::new(
                        "signal-test",
                        "publish legacy-backed claim",
                        &format!("legacy-authority-{index}"),
                    ),
                )
                .unwrap()
                .head_revisions[0]
                .revision_id
                .clone();
            let external_id = format!("legacy-{index}");
            store
                .connection()
                .execute(
                    "INSERT INTO legacy_records(
                    importer,external_id,legacy_kind,raw_json,content_hash,
                    normalization_status,updated_at
                 ) VALUES ('signal-test',?1,'claim',?2,?3,'promoted',?4)",
                    params![
                        external_id,
                        serde_json::json!({"authority": legacy_authority, "confidence": 0.95})
                            .to_string(),
                        format!("hash-{index}"),
                        Utc::now().to_rfc3339()
                    ],
                )
                .unwrap();
            store
                .connection()
                .execute(
                    "INSERT INTO canonical_legacy_link(
                    importer,external_id,link_kind,knowledge_id,revision_id,
                    source_content_hash,evidence_id,promoted_at
                 ) VALUES ('signal-test',?1,'node',?2,?3,?4,?5,?6)",
                    params![
                        external_id,
                        knowledge_id.as_str(),
                        revision.as_str(),
                        format!("hash-{index}"),
                        format!("evi_legacy_{index}"),
                        Utc::now().to_rfc3339()
                    ],
                )
                .unwrap();
            store
                .connection()
                .execute(
                    "INSERT INTO assertion_assessment(
                    assessment_id,assertion_revision,assessor,method,method_version,
                    confidence,created_at
                 ) VALUES (?1,?2,'human-reviewer','manual_review','v1',0.99,?3)",
                    params![
                        format!("assessment-{index}"),
                        revision.as_str(),
                        Utc::now().to_rfc3339()
                    ],
                )
                .unwrap();
            knowledge_ids.push(knowledge_id);
        }

        rebuild_signals(&mut store).unwrap();

        for knowledge_id in knowledge_ids {
            let signal = load_signal(&store, knowledge_id.as_str()).unwrap().unwrap();
            assert_eq!(signal.authority, Authority::Stated.as_str());
            assert_eq!(signal.confidence, 0.95);
        }
    }
}
