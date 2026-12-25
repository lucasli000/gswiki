//! Claim integrity: grounding, conflict and usability.
//!
//! Correctness in a knowledge base is not a property of individual claims. A
//! claim is reliable when independent sources agree, unusable when something
//! contradicts it, and worthless when nobody can tell which version is current.
//! All three are *relational* properties, which is why the graph had no way to
//! express them before.
//!
//! Measured on the live corpus when this was written:
//!
//! - every one of 125,807 evidence links resolved to a single source, so no
//!   claim had cross-source corroboration
//! - 25 explicit `CONTRADICTS` edges existed for 126,010 claims
//! - 102 names referred to two or more distinct objects
//! - 23,314 claims carried a validity window
//!
//! The point of this module is to stop those facts from being invisible. It
//! computes, per claim, what is actually known about its reliability and states
//! the reason, rather than letting a single witness read as verified fact.
//!
//! Nothing here decides truth. It reports support, conflict and currency so a
//! reader — human or model — can decide.

use crate::{Result, Store};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// What is known about a claim's standing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Grounding {
    /// No evidence attached.
    Unsupported,
    /// One source only. Reads as fact but is single-witness testimony.
    SingleSource,
    /// Two independent sources agree.
    Corroborated,
    /// Three or more independent sources agree.
    WellCorroborated,
}

impl Grounding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::SingleSource => "single_source",
            Self::Corroborated => "corroborated",
            Self::WellCorroborated => "well_corroborated",
        }
    }

    pub fn from_counts(evidence: u32, sources: u32) -> Self {
        if evidence == 0 {
            return Self::Unsupported;
        }
        match sources {
            0 | 1 => Self::SingleSource,
            2 => Self::Corroborated,
            _ => Self::WellCorroborated,
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Unsupported => "无证据支撑，不可直接采信",
            Self::SingleSource => "单一来源，未经交叉验证",
            Self::Corroborated => "两个独立来源一致",
            Self::WellCorroborated => "三个以上独立来源一致",
        }
    }

    /// Weight applied to a claim when it participates in a chain or a summary.
    pub fn weight(self) -> f64 {
        match self {
            Self::Unsupported => 0.2,
            Self::SingleSource => 0.6,
            Self::Corroborated => 0.85,
            Self::WellCorroborated => 1.0,
        }
    }
}

/// Whether the claim can be used as-is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictState {
    /// Nothing known against it.
    Clear,
    /// An explicit contradiction or an unresolved duplicate exists.
    Conflicted,
    /// A later claim supersedes this one.
    Superseded,
    /// The validity window has ended.
    Expired,
}

impl ConflictState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clear => "clear",
            Self::Conflicted => "conflicted",
            Self::Superseded => "superseded",
            Self::Expired => "expired",
        }
    }

    pub fn usable(self) -> bool {
        self == Self::Clear
    }
}

/// Per-claim integrity record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimIntegrity {
    pub knowledge_id: String,
    pub grounding: String,
    pub evidence_count: u32,
    pub independent_sources: u32,
    pub source_ids: Vec<String>,
    pub conflict_state: String,
    /// Claims this one disagrees with, with the reason each link was found.
    pub conflicts_with: Vec<ConflictLink>,
    /// Claim that replaced this one, when newer information exists.
    pub superseded_by: Option<String>,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
    /// Composite 0..1 usability score.
    pub usability: f64,
    /// Human-readable reasons, one per factor that moved the score.
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictLink {
    pub knowledge_id: String,
    pub reason: String,
    pub title: String,
}

/// Materialise integrity for every active claim.
///
/// Cheap enough to re-run on demand: it is a handful of aggregate queries over
/// indexed tables, not a model pass.
pub fn rebuild(store: &Store) -> Result<IntegrityReport> {
    // [修改内容→影响范围→验证方式] Only current-head supports feed grounding;
    // conflicts remain independent; covered by the current-head integrity regression test.
    let mut support: HashMap<String, (u32, Vec<String>)> = HashMap::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT el.subject_id,
                    COUNT(*) AS evidence_count,
                    GROUP_CONCAT(DISTINCT COALESCE(sr.source_id, 'unknown')) AS sources
             FROM canonical_evidence_link el
             JOIN knowledge_object ko
               ON ko.knowledge_id = el.subject_id
              AND ko.head_revision = el.subject_revision
              AND ko.state = 'active'
             JOIN canonical_evidence e ON e.evidence_id = el.evidence_id
             LEFT JOIN canonical_source_revision sr
               ON sr.source_revision_id = e.source_revision_id
             WHERE el.effect = 'supports'
             GROUP BY el.subject_id",
        )?;
        let rows = statement.query_map([], |row| {
            let id: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            let sources: Option<String> = row.get(2)?;
            Ok((id, count, sources))
        })?;
        for row in rows {
            let (id, count, sources) = row?;
            let list: Vec<String> = sources
                .unwrap_or_default()
                .split(',')
                .filter(|value| !value.trim().is_empty())
                .map(|value| value.trim().to_owned())
                .collect();
            support.insert(id, (count.max(0) as u32, list));
        }
    }

    // Validity windows from signals.
    let mut windows: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT knowledge_id, recorded_from, recorded_to FROM canonical_signal
             WHERE recorded_from IS NOT NULL OR recorded_to IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (id, from, to) = row?;
            windows.insert(id, (from, to));
        }
    }

    // Explicit contradictions recorded as relation edges.
    let mut conflicts: HashMap<String, Vec<ConflictLink>> = HashMap::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT d.subject_id, d.object_id,
                    COALESCE(json_extract(kr.payload_json,'$.value.name'),
                             substr(json_extract(kr.payload_json,'$.value.claim_text'),1,80),'')
             FROM canonical_relation_dim d
             LEFT JOIN knowledge_object ko ON ko.knowledge_id = d.object_id
             LEFT JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE d.family = 'conflict' AND d.subject_id IS NOT NULL AND d.object_id IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (subject, object, title) = row?;
            conflicts.entry(subject).or_default().push(ConflictLink {
                knowledge_id: object,
                reason: "explicit CONTRADICTS edge".into(),
                title,
            });
        }
    }

    // Duplicate names: distinct objects sharing a name disagree about identity.
    let mut duplicates: HashMap<String, Vec<(String, String)>> = HashMap::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT json_extract(kr.payload_json,'$.value.name') AS name,
                    ko.knowledge_id, ko.kind
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state='active' AND ko.kind IN ('concept','topic')
               AND json_extract(kr.payload_json,'$.value.name') IS NOT NULL
             ORDER BY name",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (name, knowledge_id, kind) = row?;
            duplicates
                .entry(name)
                .or_default()
                .push((knowledge_id, kind));
        }
    }
    for (name, objects) in &duplicates {
        if objects.len() < 2 {
            continue;
        }
        for (knowledge_id, _) in objects {
            let others: Vec<ConflictLink> = objects
                .iter()
                .filter(|(other, _)| other != knowledge_id)
                .map(|(other, _)| ConflictLink {
                    knowledge_id: other.clone(),
                    reason: format!(
                        "same name `{name}` refers to {} distinct objects",
                        objects.len()
                    ),
                    title: name.clone(),
                })
                .collect();
            conflicts
                .entry(knowledge_id.clone())
                .or_default()
                .extend(others);
        }
    }

    let now = chrono::Utc::now().to_rfc3339();
    let mut counts = (0_u64, 0_u64, 0_u64, 0_u64, 0_u64);
    let transaction = store.connection().unchecked_transaction()?;
    const EFFECTIVE_PROJECTION: &str = "SELECT json_array(
            knowledge_id,grounding,evidence_count,independent_sources,source_ids,
            conflict_state,conflict_count,superseded_by,valid_from,valid_to,usability,reasons
         ) FROM canonical_claim_state ORDER BY knowledge_id";
    let before = crate::retrieval::projection_fingerprint(&transaction, EFFECTIVE_PROJECTION)?;
    transaction.execute("DELETE FROM canonical_claim_state", [])?;
    {
        let mut statement = transaction.prepare(
            "INSERT INTO canonical_claim_state(
                knowledge_id, grounding, evidence_count, independent_sources, source_ids,
                conflict_state, conflict_count, superseded_by, valid_from, valid_to,
                usability, reasons, computed_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        )?;
        let mut claim_statement = store
            .connection()
            .prepare("SELECT ko.knowledge_id FROM knowledge_object ko WHERE ko.state='active'")?;
        let claim_rows = claim_statement.query_map([], |row| row.get::<_, String>(0))?;
        for claim in claim_rows {
            let knowledge_id = claim?;
            let (evidence_count, source_ids) = support
                .get(&knowledge_id)
                .cloned()
                .unwrap_or((0, Vec::new()));
            let independent = source_ids.len() as u32;
            let grounding = Grounding::from_counts(evidence_count, independent);

            let (valid_from, valid_to) =
                windows.get(&knowledge_id).cloned().unwrap_or((None, None));
            let expired = valid_to
                .as_deref()
                .map(|value| value < now.as_str())
                .unwrap_or(false);

            let links = conflicts.get(&knowledge_id).cloned().unwrap_or_default();
            let conflict_state = if expired {
                ConflictState::Expired
            } else if !links.is_empty() {
                ConflictState::Conflicted
            } else {
                ConflictState::Clear
            };

            let mut reasons = Vec::new();
            if evidence_count == 0 {
                reasons.push("no evidence attached".to_owned());
            } else if independent <= 1 {
                reasons.push("all evidence traces to one source".to_owned());
            } else {
                reasons.push(format!("{independent} independent sources agree"));
            }
            if !links.is_empty() {
                reasons.push(format!("{} conflicting claim(s)", links.len()));
            }
            if expired {
                reasons.push("validity window has ended".to_owned());
            }
            if valid_from.is_none() && valid_to.is_none() {
                reasons.push("no validity window recorded".to_owned());
            }

            let mut usability = grounding.weight();
            if !conflict_state.usable() {
                usability *= 0.35;
            }
            if valid_from.is_none() && valid_to.is_none() {
                // No currency information: usable, but cannot be relied on for
                // time-sensitive questions.
                usability *= 0.9;
            }
            usability = usability.clamp(0.0, 1.0);

            match grounding {
                Grounding::Unsupported => counts.0 += 1,
                Grounding::SingleSource => counts.1 += 1,
                Grounding::Corroborated => counts.2 += 1,
                Grounding::WellCorroborated => counts.3 += 1,
            }
            if !conflict_state.usable() {
                counts.4 += 1;
            }

            statement.execute(params![
                knowledge_id,
                grounding.as_str(),
                evidence_count,
                independent,
                serde_json::to_string(&source_ids).unwrap_or_else(|_| "[]".into()),
                conflict_state.as_str(),
                links.len() as i64,
                Option::<String>::None,
                valid_from,
                valid_to,
                usability,
                serde_json::to_string(&reasons).unwrap_or_else(|_| "[]".into()),
                now
            ])?;
        }
    }
    let after = crate::retrieval::projection_fingerprint(&transaction, EFFECTIVE_PROJECTION)?;
    if before == after {
        transaction.rollback()?;
    } else {
        crate::retrieval::advance_retrieval_generation(&transaction)?;
        transaction.commit()?;
    }
    crate::outbox::record_projection(store, "claim_state")?;

    Ok(IntegrityReport {
        claims: counts.0 + counts.1 + counts.2 + counts.3,
        unsupported: counts.0,
        single_source: counts.1,
        corroborated: counts.2,
        well_corroborated: counts.3,
        conflicted_or_expired: counts.4,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityReport {
    pub claims: u64,
    pub unsupported: u64,
    pub single_source: u64,
    pub corroborated: u64,
    pub well_corroborated: u64,
    pub conflicted_or_expired: u64,
}

/// Integrity for one claim.
pub fn integrity_for(store: &Store, knowledge_id: &str) -> Result<Option<ClaimIntegrity>> {
    let mut statement = store.connection().prepare(
        "SELECT knowledge_id, grounding, evidence_count, independent_sources, source_ids,
                conflict_state, superseded_by, valid_from, valid_to, usability, reasons
         FROM canonical_claim_state WHERE knowledge_id=?1",
    )?;
    let mut rows = statement.query_map([knowledge_id], map_claim_integrity)?;
    Ok(rows.next().transpose()?)
}

/// Read complete integrity rows for one candidate page with a single query.
pub(crate) fn integrity_for_many(
    store: &Store,
    knowledge_ids: &[String],
) -> Result<HashMap<String, ClaimIntegrity>> {
    if knowledge_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = knowledge_ids
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT knowledge_id, grounding, evidence_count, independent_sources, source_ids,
                conflict_state, superseded_by, valid_from, valid_to, usability, reasons
         FROM canonical_claim_state
         WHERE knowledge_id IN ({placeholders})"
    );
    let param_refs: Vec<&dyn rusqlite::ToSql> = knowledge_ids
        .iter()
        .map(|id| id as &dyn rusqlite::ToSql)
        .collect();
    let mut statement = store.connection().prepare(&sql)?;
    let rows = statement.query_map(param_refs.as_slice(), map_claim_integrity)?;
    let mut integrity = HashMap::new();
    for row in rows {
        let state = row?;
        integrity.insert(state.knowledge_id.clone(), state);
    }
    Ok(integrity)
}

fn map_claim_integrity(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClaimIntegrity> {
    let sources: String = row.get(4)?;
    let reasons: String = row.get(10)?;
    Ok(ClaimIntegrity {
        knowledge_id: row.get(0)?,
        grounding: row.get(1)?,
        evidence_count: row.get::<_, i64>(2)? as u32,
        independent_sources: row.get::<_, i64>(3)? as u32,
        source_ids: serde_json::from_str(&sources).unwrap_or_default(),
        conflict_state: row.get(5)?,
        conflicts_with: Vec::new(),
        superseded_by: row.get(6)?,
        valid_from: row.get(7)?,
        valid_to: row.get(8)?,
        usability: row.get(9)?,
        reasons: serde_json::from_str(&reasons).unwrap_or_default(),
    })
}

/// Claims whose integrity is compromised, most severe first.
pub fn conflicts(store: &Store, limit: u32) -> Result<Vec<serde_json::Value>> {
    let mut statement = store.connection().prepare(
        "SELECT s.knowledge_id, s.conflict_state, s.conflict_count, s.usability,
                COALESCE(json_extract(kr.payload_json,'$.value.name'),
                         json_extract(kr.payload_json,'$.value.title'),
                         substr(json_extract(kr.payload_json,'$.value.claim_text'),1,90),'')
         FROM canonical_claim_state s
         JOIN knowledge_object ko ON ko.knowledge_id = s.knowledge_id
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE s.conflict_state <> 'clear'
         ORDER BY s.conflict_count DESC, s.usability ASC
         LIMIT ?1",
    )?;
    let rows = statement.query_map([limit.min(500) as i64], |row| {
        Ok(serde_json::json!({
            "knowledge_id": row.get::<_, String>(0)?,
            "conflict_state": row.get::<_, String>(1)?,
            "conflict_count": row.get::<_, i64>(2)?,
            "usability": row.get::<_, f64>(3)?,
            "title": row.get::<_, String>(4)?
        }))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Aggregate view for the audit panel.
pub fn report(store: &Store) -> Result<serde_json::Value> {
    let mut by_grounding = Vec::new();
    let mut statement = store.connection().prepare(
        "SELECT grounding, COUNT(*) FROM canonical_claim_state GROUP BY 1 ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (grounding, count) = row?;
        by_grounding.push(serde_json::json!({
            "grounding": grounding,
            "count": count,
            "hint": Grounding::from_counts(1, if grounding == "corroborated" { 2 } else if grounding == "well_corroborated" { 3 } else if grounding == "unsupported" { 0 } else { 1 }).hint()
        }));
    }
    let total: i64 =
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM canonical_claim_state", [], |row| {
                row.get(0)
            })?;
    let conflicted: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_claim_state WHERE conflict_state <> 'clear'",
        [],
        |row| row.get(0),
    )?;
    let no_window: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_claim_state WHERE valid_from IS NULL AND valid_to IS NULL",
        [],
        |row| row.get(0),
    )?;
    let average_usability: f64 = store
        .connection()
        .query_row(
            "SELECT COALESCE(AVG(usability), 0) FROM canonical_claim_state",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0.0);
    Ok(serde_json::json!({
        "claims": total,
        "conflicted_or_expired": conflicted,
        "without_validity_window": no_window,
        "average_usability": average_usability,
        "by_grounding": by_grounding
    }))
}

/// Batch integrity lookup for decorating search results.
pub fn batch_integrity(
    store: &Store,
    knowledge_ids: &[String],
) -> Result<HashMap<String, (String, f64)>> {
    let mut out = HashMap::new();
    let mut statement = store
        .connection()
        .prepare("SELECT grounding, usability FROM canonical_claim_state WHERE knowledge_id=?1")?;
    for knowledge_id in knowledge_ids {
        if let Ok(row) = statement.query_row([knowledge_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        }) {
            out.insert(knowledge_id.clone(), row);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl, EvidenceService, RegisterEvidenceInput};
    use gswiki_domain::{
        CanonicalPayload, EvidenceId, KnowledgeId, RevisionId, SourceId, SourceRevisionId,
    };

    fn publish_concept(
        store: &mut Store,
        knowledge_id: &KnowledgeId,
        name: &str,
        expected_revision: Option<RevisionId>,
        key: &str,
    ) -> RevisionId {
        CanonicalEngine::new(store)
            .publish(
                knowledge_id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: format!("{name} summary"),
                },
                expected_revision,
                CommandControl::new("integrity-test", "publish test concept", key),
            )
            .unwrap()
            .head_revisions[0]
            .revision_id
            .clone()
    }

    fn attach_evidence(
        store: &Store,
        knowledge_id: &KnowledgeId,
        revision_id: &RevisionId,
        effect: &str,
        source_name: &str,
    ) {
        let source = SourceId::new();
        let source_revision = SourceRevisionId::new();
        let evidence = EvidenceId::new();
        let service = EvidenceService::new(store);
        service
            .register_source(&source, "integrity-test", source_name)
            .unwrap();
        service
            .register_source_revision(
                &source_revision,
                &source,
                Some("1"),
                "source-hash",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        service
            .register_evidence(&RegisterEvidenceInput {
                evidence_id: &evidence,
                source_revision_id: &source_revision,
                locator: "synthetic passage",
                excerpt: "synthetic evidence",
                content_hash: "evidence-hash",
                subject_id: knowledge_id,
                subject_revision: revision_id,
                effect,
            })
            .unwrap();
    }

    #[test]
    fn grounding_from_single_source_is_not_corroborated() {
        assert_eq!(Grounding::from_counts(1, 1), Grounding::SingleSource);
        assert_eq!(Grounding::from_counts(3, 1), Grounding::SingleSource);
    }

    #[test]
    fn grounding_counts_distinct_sources() {
        assert_eq!(Grounding::from_counts(2, 2), Grounding::Corroborated);
        assert_eq!(Grounding::from_counts(3, 3), Grounding::WellCorroborated);
        assert_eq!(Grounding::from_counts(0, 0), Grounding::Unsupported);
    }

    #[test]
    fn conflicted_claims_lose_usability() {
        assert!(Grounding::WellCorroborated.weight() > Grounding::SingleSource.weight());
        assert!(!ConflictState::Conflicted.usable());
    }

    #[test]
    fn rebuild_counts_only_current_support_and_keeps_conflict_independent() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let claim = KnowledgeId::new();
        let other = KnowledgeId::new();
        let old_revision = publish_concept(&mut store, &claim, "Claim", None, "integrity-v1");
        publish_concept(&mut store, &other, "Other", None, "integrity-other");
        attach_evidence(&store, &claim, &old_revision, "supports", "old-source-a");
        attach_evidence(&store, &claim, &old_revision, "supports", "old-source-b");
        let head = publish_concept(
            &mut store,
            &claim,
            "Claim revised",
            Some(old_revision),
            "integrity-v2",
        );
        attach_evidence(&store, &claim, &head, "refutes", "current-refutation");
        attach_evidence(&store, &claim, &head, "unverified", "current-unverified");
        attach_evidence(&store, &claim, &head, "supports", "current-support");
        store
            .connection()
            .execute(
                "INSERT INTO canonical_relation_dim(
                relation_id,predicate,family,polarity,symmetry,transitivity,
                strength,level,modality,subject_id,object_id,computed_at
             ) VALUES (
                'rel_integrity_conflict','CONTRADICTS','conflict','negative','symmetric','none',
                'strong','object','asserted',?1,?2,'2026-01-01T00:00:00Z'
             )",
                params![claim.as_str(), other.as_str()],
            )
            .unwrap();

        rebuild(&store).unwrap();

        let state = integrity_for(&store, claim.as_str()).unwrap().unwrap();
        assert_eq!(
            state.evidence_count, 1,
            "old and non-supporting evidence must not count"
        );
        assert_eq!(state.independent_sources, 1);
        assert_eq!(state.grounding, Grounding::SingleSource.as_str());
        assert_eq!(state.conflict_state, ConflictState::Conflicted.as_str());
        assert!(
            (state.usability - 0.189).abs() < 1e-9,
            "one current source with an independent conflict: {}",
            state.usability
        );
    }
}
