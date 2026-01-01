//! Evidence resolution and chain tracing for Canonical knowledge objects.
//! Links search results back to their original sources and evidence spans.

use crate::{EngineError, Result, Store};
use gswiki_domain::{EvidenceId, KnowledgeId, RevisionId, SourceId, SourceRevisionId};
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub evidence_id: EvidenceId,
    pub source_id: SourceId,
    pub source_revision_id: SourceRevisionId,
    pub connector: String,
    pub external_id: String,
    pub locator: String,
    pub excerpt: String,
    pub content_hash: String,
    pub observed_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceChain {
    pub knowledge_id: KnowledgeId,
    pub revision_id: RevisionId,
    pub effect: String,
    pub evidence: Vec<EvidenceRecord>,
}

#[derive(Debug)]
pub struct EvidenceService<'a> {
    store: &'a Store,
}

/// Input for registering evidence and linking it to a knowledge object revision.
#[derive(Debug)]
pub struct RegisterEvidenceInput<'a> {
    pub evidence_id: &'a EvidenceId,
    pub source_revision_id: &'a SourceRevisionId,
    pub locator: &'a str,
    pub excerpt: &'a str,
    pub content_hash: &'a str,
    pub subject_id: &'a KnowledgeId,
    pub subject_revision: &'a RevisionId,
    pub effect: &'a str,
}

impl<'a> EvidenceService<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// Resolve all evidence for a knowledge object at a specific revision.
    /// Returns evidence links grouped by effect (supports/refutes/contextualizes/unverified).
    pub fn resolve(
        &self,
        knowledge_id: &KnowledgeId,
        revision_id: &RevisionId,
    ) -> Result<Vec<EvidenceChain>> {
        let mut statement = self.store.connection().prepare(
            "SELECT cel.effect, ce.evidence_id, ce.source_revision_id, ce.locator, ce.excerpt,
                    ce.content_hash, cs.source_id, cs.connector, cs.external_id, csr.observed_at
             FROM canonical_evidence_link cel
             JOIN canonical_evidence ce ON ce.evidence_id = cel.evidence_id
             JOIN canonical_source_revision csr ON csr.source_revision_id = ce.source_revision_id
             JOIN canonical_source cs ON cs.source_id = csr.source_id
             WHERE cel.subject_id = ?1 AND cel.subject_revision = ?2
             ORDER BY cel.effect, ce.evidence_id",
        )?;
        let rows = statement.query_map(
            params![knowledge_id.as_str(), revision_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                ))
            },
        )?;

        let mut chains: std::collections::BTreeMap<String, Vec<EvidenceRecord>> =
            std::collections::BTreeMap::new();
        for row in rows {
            let (
                effect,
                evidence_id,
                source_revision_id,
                locator,
                excerpt,
                content_hash,
                source_id,
                connector,
                external_id,
                observed_at,
            ) = row?;
            let record = EvidenceRecord {
                evidence_id: EvidenceId::from_value(&evidence_id)
                    .map_err(EngineError::InvalidData)?,
                source_id: SourceId::from_value(&source_id).map_err(EngineError::InvalidData)?,
                source_revision_id: SourceRevisionId::from_value(&source_revision_id)
                    .map_err(EngineError::InvalidData)?,
                connector,
                external_id,
                locator,
                excerpt,
                content_hash,
                observed_at,
            };
            chains.entry(effect).or_default().push(record);
        }

        Ok(chains
            .into_iter()
            .map(|(effect, evidence)| EvidenceChain {
                knowledge_id: knowledge_id.clone(),
                revision_id: revision_id.clone(),
                effect,
                evidence,
            })
            .collect())
    }

    /// Resolve evidence for a knowledge object at its current head revision.
    pub fn resolve_current(&self, knowledge_id: &KnowledgeId) -> Result<Vec<EvidenceChain>> {
        let revision_id = self.store.connection().query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id = ?1 AND state = 'active'",
            [knowledge_id.as_str()],
            |row| row.get::<_, String>(0),
        )?;
        let revision_id = RevisionId::from_value(&revision_id).map_err(EngineError::InvalidData)?;
        self.resolve(knowledge_id, &revision_id)
    }

    /// Count evidence links for a knowledge object.
    pub fn count(&self, knowledge_id: &KnowledgeId) -> Result<u64> {
        let count: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM canonical_evidence_link WHERE subject_id = ?1",
            [knowledge_id.as_str()],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }

    /// Register a source and return its ID.
    pub fn register_source(
        &self,
        source_id: &SourceId,
        connector: &str,
        external_id: &str,
    ) -> Result<()> {
        self.store.connection().execute(
            "INSERT INTO canonical_source(source_id, connector, external_id, created_at)
             VALUES (?1, ?2, ?3, datetime('now'))
             ON CONFLICT(source_id) DO UPDATE SET
                connector = excluded.connector,
                external_id = excluded.external_id",
            params![source_id.as_str(), connector, external_id],
        )?;
        Ok(())
    }

    /// Register a source revision.
    pub fn register_source_revision(
        &self,
        source_revision_id: &SourceRevisionId,
        source_id: &SourceId,
        external_version: Option<&str>,
        content_hash: &str,
        observed_at: &str,
    ) -> Result<()> {
        self.store.connection().execute(
            "INSERT INTO canonical_source_revision(
                source_revision_id, source_id, external_version, content_hash, observed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(source_revision_id) DO UPDATE SET
                external_version = excluded.external_version,
                content_hash = excluded.content_hash,
                observed_at = excluded.observed_at",
            params![
                source_revision_id.as_str(),
                source_id.as_str(),
                external_version,
                content_hash,
                observed_at
            ],
        )?;
        Ok(())
    }

    /// Register evidence and link it to a knowledge object revision.
    pub fn register_evidence(&self, input: &RegisterEvidenceInput<'_>) -> Result<()> {
        self.store.connection().execute(
            "INSERT INTO canonical_evidence(
                evidence_id, source_revision_id, locator, excerpt, content_hash
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(evidence_id) DO UPDATE SET
                locator = excluded.locator,
                excerpt = excluded.excerpt,
                content_hash = excluded.content_hash",
            params![
                input.evidence_id.as_str(),
                input.source_revision_id.as_str(),
                input.locator,
                input.excerpt,
                input.content_hash
            ],
        )?;
        self.store.connection().execute(
            "INSERT INTO canonical_evidence_link(
                evidence_id, subject_id, subject_revision, effect
             ) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(evidence_id, subject_revision, effect) DO UPDATE SET
                subject_id = excluded.subject_id",
            params![
                input.evidence_id.as_str(),
                input.subject_id.as_str(),
                input.subject_revision.as_str(),
                input.effect
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::{CanonicalEngine, CommandControl};
    use gswiki_domain::CanonicalPayload;

    #[test]
    fn evidence_register_and_resolve() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let knowledge_id = KnowledgeId::new();
        let revision_id = {
            let mut canonical = CanonicalEngine::new(&mut store);
            canonical
                .publish(
                    knowledge_id.clone(),
                    CanonicalPayload::Concept {
                        name: "Evidence Test".into(),
                        aliases: vec![],
                        summary: "evidence chain".into(),
                    },
                    None,
                    CommandControl::new("evidence-test", "publish", "ev-1"),
                )
                .unwrap()
                .head_revisions[0]
                .revision_id
                .clone()
        };
        let service = EvidenceService::new(&store);
        let source_id = SourceId::new();
        let source_revision_id = SourceRevisionId::new();
        let evidence_id = EvidenceId::new();
        service
            .register_source(&source_id, "test", "test-source")
            .unwrap();
        service
            .register_source_revision(
                &source_revision_id,
                &source_id,
                Some("v1"),
                "hash123",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        service
            .register_evidence(&RegisterEvidenceInput {
                evidence_id: &evidence_id,
                source_revision_id: &source_revision_id,
                locator: "page 1",
                excerpt: "test excerpt",
                content_hash: "excerpt_hash",
                subject_id: &knowledge_id,
                subject_revision: &revision_id,
                effect: "supports",
            })
            .unwrap();
        let chains = service.resolve(&knowledge_id, &revision_id).unwrap();
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].effect, "supports");
        assert_eq!(chains[0].evidence.len(), 1);
        assert_eq!(chains[0].evidence[0].excerpt, "test excerpt");
        assert_eq!(service.count(&knowledge_id).unwrap(), 1);
    }
}
