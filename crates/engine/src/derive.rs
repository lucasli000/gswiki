//! Derive verifiable relations from the reading projection.
//!
//! The imported graph is 99.96% co-occurrence and containment: two words on the
//! same page is not a claim about them. But the reading projection carries a real
//! fact the graph never captured — which concepts a document actually covers.
//!
//! This module turns that into Canonical relations:
//!
//! - one Topic per document (stable id derived from the document id)
//! - `DOCUMENTED_IN` from each section's knowledge object to that Topic
//!
//! These are provenance relations, not guesses: the evidence is the source file
//! and section the text came from. They make graph traversal useful — from one
//! concept you can reach the document, and through it the sibling concepts that
//! were written about together in an authored structure rather than by mere
//! token adjacency.

use crate::{
    canonical::CanonicalEngine, CommandControl, EngineError, EvidenceService,
    RegisterEvidenceInput, Result, Store,
};
use chrono::Utc;
use gswiki_domain::{
    CanonicalPayload, ContentHash, EvidenceId, KnowledgeId, RelationPayload, RevisionId,
    RoleParticipant, SourceId, SourceRevisionId, ValidInterval,
};
use rusqlite::params;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DerivationReport {
    /// Document topics created for documents that had none.
    pub documents_linked: u64,
    /// `DOCUMENTED_IN` relations published.
    pub relations_created: u64,
    /// Relations that already existed and were left alone.
    pub relations_existing: u64,
    /// Sections skipped because their knowledge object is gone.
    pub sections_skipped: u64,
}

/// Stable Topic identity for a document.
///
/// Derived from the document id so a rebuild after re-import lands on the same
/// object instead of creating a duplicate topic every run.
pub fn document_topic_id(document_id: &str) -> Result<KnowledgeId> {
    let hash = ContentHash::from_bytes(document_id.as_bytes());
    let value = hash
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(hash.as_str());
    KnowledgeId::from_value(format!("kno_document_{}", &value[..24]))
        .map_err(EngineError::InvalidData)
}

/// Stable relation identity for `(knowledge, document)`.
fn documented_in_id(knowledge_id: &str, document_id: &str) -> Result<KnowledgeId> {
    let hash = ContentHash::from_bytes(format!("{knowledge_id}:{document_id}").as_bytes());
    let value = hash
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(hash.as_str());
    KnowledgeId::from_value(format!("kno_documented_{}", &value[..24]))
        .map_err(EngineError::InvalidData)
}

struct DocumentRow {
    document_id: String,
    title: String,
    source_path: String,
    summary: String,
}

/// Derive document topics and `DOCUMENTED_IN` relations.
///
/// Idempotent: relation ids are stable, so a re-run reports the existing count
/// instead of duplicating edges.
pub fn derive_document_relations(store: &mut Store) -> Result<DerivationReport> {
    let mut report = DerivationReport::default();
    let documents = load_documents(store)?;

    for document in documents {
        let topic_id = document_topic_id(&document.document_id)?;
        ensure_document_topic(store, &topic_id, &document)?;
        report.documents_linked += 1;

        let sections = section_links(store, &document.document_id)?;
        for (knowledge_id, heading, section_index) in sections {
            if !object_is_active(store, &knowledge_id)? {
                report.sections_skipped += 1;
                continue;
            }
            let relation_id = documented_in_id(&knowledge_id, &document.document_id)?;
            if object_exists(store, relation_id.as_str())? {
                report.relations_existing += 1;
                continue;
            }
            publish_documented_in(
                store,
                &relation_id,
                &knowledge_id,
                &topic_id,
                &document,
                &heading,
                section_index,
            )?;
            report.relations_created += 1;
        }
    }

    Ok(report)
}

fn load_documents(store: &Store) -> Result<Vec<DocumentRow>> {
    let mut statement = store.connection().prepare(
        "SELECT document_id, title, source_path, summary
         FROM canonical_document ORDER BY document_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(DocumentRow {
            document_id: row.get(0)?,
            title: row.get(1)?,
            source_path: row.get(2)?,
            summary: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn section_links(store: &Store, document_id: &str) -> Result<Vec<(String, String, i64)>> {
    let mut statement = store.connection().prepare(
        "SELECT knowledge_id, heading, section_index
         FROM canonical_document_section
         WHERE document_id = ?1 AND knowledge_id IS NOT NULL
         ORDER BY section_index",
    )?;
    let rows = statement.query_map([document_id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn object_exists(store: &Store, knowledge_id: &str) -> Result<bool> {
    let count: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id = ?1",
        [knowledge_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// Version namespace for derivation idempotency keys.
///
/// A receipt binds the key to one request hash. When the derived payload changes
/// shape (title/description/relation participants), replaying the old key is a
/// conflict, not a retry. Bump this prefix whenever derivation semantics change;
/// old keys stay as history instead of colliding with the new request.
const DERIVATION_KEY_VERSION: &str = "v2";

fn object_is_active(store: &Store, knowledge_id: &str) -> Result<bool> {
    let count: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id = ?1 AND state='active'",
        [knowledge_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// Publish the document Topic, or refresh its derived description.
fn ensure_document_topic(
    store: &mut Store,
    topic_id: &KnowledgeId,
    document: &DocumentRow,
) -> Result<()> {
    // The description is derived from the reading projection; an absolute local
    // path there leaks the operator's layout without adding meaning.
    let description = if document.summary.trim().is_empty() {
        let name = document
            .source_path
            .rsplit('/')
            .next()
            .unwrap_or(&document.source_path);
        format!("来源文档：{name}")
    } else {
        document.summary.clone()
    };

    if object_exists(store, topic_id.as_str())? {
        let existing: Option<String> = store
            .connection()
            .query_row(
                "SELECT kr.payload_json FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.knowledge_id = ?1",
                [topic_id.as_str()],
                |row| row.get(0),
            )
            .ok();
        let needs_refresh = existing
            .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
            .and_then(|value| {
                value
                    .get("value")
                    .and_then(|value| value.get("description"))
                    .and_then(|description| description.as_str())
                    .map(str::to_owned)
            })
            .map(|current| current != description)
            .unwrap_or(false);
        if !needs_refresh {
            return Ok(());
        }
        let description_digest = ContentHash::from_bytes(description.as_bytes())
            .hex_suffix()
            .to_owned();
        let payload = CanonicalPayload::Topic {
            name: document.title.clone(),
            description,
        };
        let control = CommandControl::new(
            "derivation",
            &format!("refresh document topic {}", document.document_id),
            &format!(
                "derive-topic-refresh:{DERIVATION_KEY_VERSION}:{}:{description_digest}",
                document.document_id
            ),
        );
        let expected = store
            .connection()
            .query_row(
                "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [topic_id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
            .and_then(|value| RevisionId::from_value(value).ok());
        CanonicalEngine::new(store).publish(topic_id.clone(), payload, expected, control)?;
        return Ok(());
    }

    let payload = CanonicalPayload::Topic {
        name: document.title.clone(),
        description,
    };
    let control = CommandControl::new(
        "derivation",
        &format!("create document topic {}", document.document_id),
        &format!(
            "derive-topic:{DERIVATION_KEY_VERSION}:{}",
            document.document_id
        ),
    );
    CanonicalEngine::new(store).publish(topic_id.clone(), payload, None, control)?;
    Ok(())
}

fn publish_documented_in(
    store: &mut Store,
    relation_id: &KnowledgeId,
    knowledge_id: &str,
    topic_id: &KnowledgeId,
    document: &DocumentRow,
    heading: &str,
    section_index: i64,
) -> Result<()> {
    let subject = KnowledgeId::from_value(knowledge_id).map_err(EngineError::InvalidData)?;
    let payload = CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
        form: gswiki_domain::AssertionForm::Relation,
        claim_text: None,
        relation: Some(RelationPayload {
            predicate_id: "DOCUMENTED_IN".to_owned(),
            participants: vec![
                RoleParticipant {
                    role_id: "subject".to_owned(),
                    ordinal: 0,
                    target: gswiki_domain::ParticipantTarget::Knowledge {
                        id: subject,
                        basis_revision: None,
                    },
                },
                RoleParticipant {
                    role_id: "document".to_owned(),
                    ordinal: 1,
                    target: gswiki_domain::ParticipantTarget::Knowledge {
                        id: topic_id.clone(),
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
        "derivation",
        &format!("derive DOCUMENTED_IN for {}", document.document_id),
        &format!(
            "derive-doc-in:{DERIVATION_KEY_VERSION}:{}:{}",
            document.document_id, section_index
        ),
    );
    let receipt =
        CanonicalEngine::new(store).publish(relation_id.clone(), payload, None, control)?;
    let revision = receipt
        .head_revisions
        .first()
        .map(|envelope| envelope.revision_id.clone())
        .ok_or_else(|| EngineError::InvalidState("relation published without revision".into()))?;

    // Evidence is the authored source, not a statistical score.
    let content_hash = ContentHash::from_bytes(document.source_path.as_bytes());
    let source_id =
        SourceId::from_value("src_document_projection").map_err(EngineError::InvalidData)?;
    let source_revision_id =
        SourceRevisionId::from_value(format!("srev_document_{}", &content_hash.hex_suffix()))
            .map_err(EngineError::InvalidData)?;
    let evidence_id = EvidenceId::from_value(format!(
        "evi_document_{}",
        &ContentHash::from_bytes(format!("{}:{}", document.document_id, section_index).as_bytes())
            .hex_suffix()
    ))
    .map_err(EngineError::InvalidData)?;
    let service = EvidenceService::new(store);
    service.register_source(&source_id, "reading_projection", "gswiki://documents")?;
    service.register_source_revision(
        &source_revision_id,
        &source_id,
        None,
        content_hash.as_str(),
        &Utc::now().to_rfc3339(),
    )?;
    service.register_evidence(&RegisterEvidenceInput {
        evidence_id: &evidence_id,
        source_revision_id: &source_revision_id,
        locator: &document.source_path,
        excerpt: &format!("{} §{}", document.title, heading),
        content_hash: content_hash.as_str(),
        subject_id: relation_id,
        subject_revision: &revision,
        effect: "supports",
    })?;
    Ok(())
}

/// Link each section's evidence to its document topic.
///
/// A topic is derived from a document, so the document's section evidence is its
/// evidence. Without this the topic is ungrounded and any summary proposal on it
/// is rejected by the quality gate as "requires evidence linked to the target".
pub fn link_topic_evidence(store: &Store) -> Result<u64> {
    let mut statement = store.connection().prepare(
        "SELECT t.knowledge_id, el.evidence_id
         FROM canonical_document d
         JOIN knowledge_object t ON t.state='active' AND t.kind='topic'
         JOIN knowledge_revision tr ON tr.revision_id = t.head_revision
         JOIN canonical_document_section s ON s.document_id = d.document_id
         JOIN canonical_evidence_link el ON el.subject_id = s.knowledge_id
         WHERE json_extract(tr.payload_json,'$.value.name') = d.title",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut pairs = Vec::new();
    for row in rows {
        pairs.push(row?);
    }
    drop(statement);

    let mut linked = 0_u64;
    for (topic_id, evidence_id) in pairs {
        let Some(revision) = store
            .connection()
            .query_row(
                "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [&topic_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        else {
            continue;
        };
        let inserted = store.connection().execute(
            "INSERT OR IGNORE INTO canonical_evidence_link(
                evidence_id, subject_id, subject_revision, effect
             ) VALUES (?1,?2,?3,'supports')",
            rusqlite::params![evidence_id, topic_id, revision],
        )?;
        linked += inserted as u64;
    }
    Ok(linked)
}

/// Coverage report for the derived layer.
pub fn derivation_report(store: &Store) -> Result<serde_json::Value> {
    let count =
        |sql: &str| -> Result<i64> { Ok(store.connection().query_row(sql, [], |row| row.get(0))?) };
    Ok(serde_json::json!({
        "document_topics": count(
            "SELECT COUNT(*) FROM knowledge_object WHERE state='active' AND knowledge_id LIKE 'kno\\_document\\_%' ESCAPE '\\'"
        )?,
        "documented_in_relations": count(
            "SELECT COUNT(*) FROM knowledge_object WHERE state='active' AND knowledge_id LIKE 'kno\\_documented\\_%' ESCAPE '\\'"
        )?,
        "documents_reachable": count(
            "SELECT COUNT(DISTINCT document_id) FROM canonical_document"
        )?,
    }))
}

/// Count relations by predicate for the dimension report.
pub fn predicate_counts(store: &Store) -> Result<Vec<(String, i64)>> {
    let mut statement = store.connection().prepare(
        "SELECT json_extract(kr.payload_json,'$.value.relation.predicate_id') AS predicate,
                COUNT(DISTINCT ko.knowledge_id)
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.state='active'
           AND json_extract(kr.payload_json,'$.value.form')='relation'
         GROUP BY predicate
         ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map(params![], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?.unwrap_or_default(),
            row.get(1)?,
        ))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}
