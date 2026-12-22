//! Entity linking: extract entities from claim text via LLM, align to existing
//! concepts, and build MENTIONS relations between assertions and concepts.
//!
//! Reuses the judge chat channel and publish idempotency. Dry-run predicts the
//! exact candidates/inserted counts without writing.

use crate::model::{Chat, ChatMessage, Embedder};
use crate::store::Store;
use crate::{CanonicalEngine, CommandControl};
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ParticipantTarget,
    RelationPayload, RoleParticipant, ValidInterval,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct EntityLinkReport {
    pub candidates: usize,
    pub linked: usize,
    pub new_concepts: usize,
    pub skipped: usize,
}

/// Extract entities from a claim text via LLM (JSON array, ≤8 entities).
fn extract_entities(chat: &dyn Chat, claim_text: &str) -> Vec<String> {
    let prompt = format!(
        "从以下正文提取核心实体/概念（JSON 数组，≤8 个）。\n\
         要求：\n\
         1. 优先返回与已有概念库对齐的实体名（用概念的正式名称，不要自造别名）。\n\
         2. 只提取正文明确涉及的实体，不要推断未提及的。\n\
         3. 返回格式：[\"实体1\", \"实体2\", ...]，无实体时返回 []。\n\
         4. 排除通用词（如「系统」「方法」「技术」「架构」「问题」等泛化词）。\n\n\
         正文：{claim_text}"
    );
    let reply = match chat.complete(&[ChatMessage::user(prompt)], 300) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("entity-link chat.complete failed: {e}");
            return Vec::new();
        }
    };
    // Parse JSON array from reply (tolerant of markdown fences)
    let text = reply.trim();
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .unwrap_or(text);
    let text = text.strip_suffix("```").unwrap_or(text).trim();
    serde_json::from_str::<Vec<String>>(text).unwrap_or_default()
}

/// Align an entity name to an active concept by normalized name/alias exact match,
/// falling back to vector similarity.
fn align_concept(store: &Store, entity: &str, embedder: Option<&dyn Embedder>) -> Option<String> {
    // The head revision owns the payload; knowledge_object only owns lifecycle metadata.
    let mut stmt = store
        .connection()
        .prepare(
            "SELECT ko.knowledge_id FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision
         WHERE ko.kind='concept' AND ko.state='active'
         AND (LOWER(TRIM(json_extract(kr.payload_json,'$.value.name')))=LOWER(TRIM(?1))
              OR EXISTS (SELECT 1 FROM json_each(json_extract(kr.payload_json,'$.value.aliases'))
                         WHERE LOWER(TRIM(value))=LOWER(TRIM(?1))))
         ORDER BY ko.created_at,ko.knowledge_id
         LIMIT 1",
        )
        .ok()?;
    if let Ok(id) = stmt.query_row([entity], |row| row.get(0)) {
        return Some(id);
    }
    // Vector similarity fallback (entity embedding vs concept embedding, >0.85).
    let embedder = embedder?;
    let entity_vec = embedder.embed_one(entity).ok()?;
    let mut stmt = store
        .connection()
        .prepare(
            "SELECT knowledge_id, embedding FROM canonical_search_vector
         WHERE knowledge_id IN (SELECT knowledge_id FROM knowledge_object
                                WHERE kind='concept' AND state='active')",
        )
        .ok()?;
    let mut best: Option<(String, f32)> = None;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .ok()?;
    for row in rows.flatten() {
        let (concept_id, blob) = row;
        let concept_vec: Vec<f32> = blob
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let sim = cosine_similarity(&entity_vec, &concept_vec);
        if sim > 0.75 && best.as_ref().is_none_or(|(_, s)| sim > *s) {
            best = Some((concept_id, sim));
        }
    }
    best.map(|(id, _)| id)
}

fn normalize_entity(entity: &str) -> String {
    entity.trim().to_ascii_lowercase()
}

/// Create a new concept through Canonical publish, returning its knowledge_id.
fn create_concept(store: &mut Store, entity: &str) -> crate::Result<String> {
    // Defensive lookup keeps direct callers idempotent as well as the main linking loop.
    if let Some(existing) = align_concept(store, entity, None) {
        return Ok(existing);
    }
    let knowledge_id = KnowledgeId::new();
    let key = format!("entity-concept:{}", normalize_entity(entity));
    CanonicalEngine::new(store).publish(
        knowledge_id.clone(),
        CanonicalPayload::Concept {
            name: entity.trim().to_owned(),
            aliases: vec![],
            summary: String::new(),
        },
        None,
        CommandControl::new("entity-link", "publish extracted concept", &key),
    )?;
    Ok(knowledge_id.as_str().to_owned())
}

fn mentions_exists(store: &Store, assertion_id: &str, concept_id: &str) -> crate::Result<bool> {
    let exists: bool = store.connection().query_row(
        "SELECT EXISTS(
            SELECT 1
            FROM knowledge_object ko
            JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
            JOIN relation_participant assertion_end
              ON assertion_end.revision_id = kr.revision_id AND assertion_end.target_id = ?1
            JOIN relation_participant concept_end
              ON concept_end.revision_id = kr.revision_id AND concept_end.target_id = ?2
            WHERE ko.state = 'active'
              AND ko.kind = 'assertion'
              AND json_extract(kr.payload_json, '$.value.form') = 'relation'
              AND UPPER(json_extract(kr.payload_json, '$.value.relation.predicate_id')) = 'MENTIONS'
         )",
        [assertion_id, concept_id],
        |row| row.get(0),
    )?;
    Ok(exists)
}

/// Publish a Canonical MENTIONS relation from an assertion to a concept.
fn publish_mentions(store: &mut Store, assertion_id: &str, concept_id: &str) -> crate::Result<()> {
    if mentions_exists(store, assertion_id, concept_id)? {
        return Ok(());
    }
    let assertion =
        KnowledgeId::from_value(assertion_id).map_err(crate::EngineError::InvalidData)?;
    let concept = KnowledgeId::from_value(concept_id).map_err(crate::EngineError::InvalidData)?;
    let payload = CanonicalPayload::Assertion(AssertionPayload {
        form: AssertionForm::Relation,
        claim_text: None,
        relation: Some(RelationPayload {
            predicate_id: "MENTIONS".into(),
            participants: vec![
                RoleParticipant {
                    role_id: "subject".into(),
                    ordinal: 0,
                    target: ParticipantTarget::Knowledge {
                        id: assertion,
                        basis_revision: None,
                    },
                },
                RoleParticipant {
                    role_id: "object".into(),
                    ordinal: 1,
                    target: ParticipantTarget::Knowledge {
                        id: concept,
                        basis_revision: None,
                    },
                },
            ],
            strength: None,
            distribution: None,
        }),
        valid: ValidInterval::unknown(),
    });
    let key = format!("entity-link:mentions:{assertion_id}:{concept_id}");
    CanonicalEngine::new(store).publish(
        KnowledgeId::new(),
        payload,
        None,
        CommandControl::new("entity-link", "publish MENTIONS relation", &key),
    )?;
    Ok(())
}

/// Cosine similarity between two f32 vectors.
fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a * norm_b)
}

/// Run entity linking over form=claim assertions (dry-run predicts, real run writes).
pub fn entity_link(
    store: &mut Store,
    chat: Option<&dyn Chat>,
    embedder: Option<&dyn Embedder>,
    limit: usize,
    dry_run: bool,
) -> crate::Result<EntityLinkReport> {
    let Some(chat) = chat else {
        return Ok(EntityLinkReport::default());
    };
    let mut report = EntityLinkReport::default();
    let mut pending_new = std::collections::HashSet::new();
    // Select form=claim assertions with claim_text (non-empty)
    let rows: Vec<(String, String)> = {
        let mut stmt = store.connection().prepare(
            "SELECT ko.knowledge_id, json_extract(kr.payload_json,'$.value.claim_text')
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state='active' AND ko.kind='assertion'
               AND json_extract(kr.payload_json,'$.value.form')='claim'
               AND json_extract(kr.payload_json,'$.value.claim_text') IS NOT NULL
             LIMIT ?1",
        )?;
        let mapped = stmt.query_map([limit as i64], |row| Ok((row.get(0)?, row.get(1)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    report.candidates = rows.len();
    for (assertion_id, claim_text) in rows {
        if claim_text.trim().is_empty() {
            report.skipped += 1;
            continue;
        }
        let entities = extract_entities(chat, &claim_text);
        if entities.is_empty() {
            report.skipped += 1;
            continue;
        }
        for entity in entities {
            let entity = entity.trim();
            if entity.is_empty() || entity.len() < 2 {
                continue;
            }
            if let Some(concept_id) = align_concept(store, entity, embedder) {
                // MENTIONS is a Canonical relation object so graph expansion can
                // classify it as semantic after signal rebuild.
                if !dry_run {
                    publish_mentions(store, &assertion_id, &concept_id)?;
                }
                report.linked += 1;
            } else if !dry_run {
                // Unaligned entity: publish a concept and a MENTIONS relation.
                let concept_id = create_concept(store, entity)?;
                publish_mentions(store, &assertion_id, &concept_id)?;
                report.new_concepts += 1;
            } else {
                // A real run would create once and align later occurrences to it.
                // Mirror that behavior without writing so dry-run counts stay faithful.
                if pending_new.insert(entity.to_ascii_lowercase()) {
                    report.new_concepts += 1;
                } else {
                    report.linked += 1;
                }
            }
        }
    }
    if !dry_run {
        crate::rebuild_signals(store)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
    };

    struct RepeatedEntityChat;

    impl Chat for RepeatedEntityChat {
        fn complete(&self, _messages: &[ChatMessage], _max_tokens: u32) -> crate::Result<String> {
            Ok(r#"["Interest Rate", " interest rate "]"#.into())
        }

        fn model(&self) -> &str {
            "test"
        }
    }

    #[test]
    fn entity_link_report_default() {
        let report = super::EntityLinkReport::default();
        assert_eq!(report.candidates, 0);
        assert_eq!(report.linked, 0);
    }

    #[test]
    fn create_concept_reuses_the_same_normalized_name() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();

        let first = create_concept(&mut store, "  Interest Rate Swap ").unwrap();
        let second = create_concept(&mut store, "interest rate swap").unwrap();

        assert_eq!(first, second);
        let count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object WHERE kind='concept' AND state='active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn dry_run_counts_a_repeated_new_entity_once() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        CanonicalEngine::new(&mut store)
            .publish(
                KnowledgeId::new(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some("Interest rates affect pricing.".into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("entity-test", "fixture", "repeated-entity"),
            )
            .unwrap();

        let report = entity_link(&mut store, Some(&RepeatedEntityChat), None, 10, true).unwrap();

        assert_eq!(report.new_concepts, 1);
        assert_eq!(report.linked, 1);
    }

    struct SecretEntityChat;

    impl Chat for SecretEntityChat {
        fn complete(&self, _messages: &[ChatMessage], _max_tokens: u32) -> crate::Result<String> {
            Ok(r#"["SecretConcept"]"#.into())
        }

        fn model(&self) -> &str {
            "test"
        }
    }

    fn publish_claim(store: &mut Store, text: &str, key: &str) -> KnowledgeId {
        let id = KnowledgeId::new();
        CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some(text.into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("entity-test", "fixture", key),
            )
            .unwrap();
        id
    }

    #[test]
    fn entity_link_writes_concepts_through_canonical_changesets() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let claim_id = publish_claim(
            &mut store,
            "Rates moved after the policy meeting.",
            "canon-claim",
        );
        let claim_revision: String = store
            .connection()
            .query_row(
                "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [claim_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();

        entity_link(&mut store, Some(&SecretEntityChat), None, 10, false).unwrap();

        let concept_id: String = store
            .connection()
            .query_row(
                "SELECT ko.knowledge_id FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.kind='concept' AND ko.state='active'
                   AND json_extract(kr.payload_json,'$.value.name')='SecretConcept'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let changeset_count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM cleaning_changeset WHERE status='committed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            changeset_count >= 2,
            "concept and relation publishes must leave Canonical changesets, got {changeset_count}"
        );
        let claim_head: String = store
            .connection()
            .query_row(
                "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [claim_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            claim_head, claim_revision,
            "entity linking must not mutate the claim revision in place"
        );
        let claim_mentions: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM relation_participant
                 WHERE revision_id=?1 AND role_id='mentions'",
                [&claim_revision],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            claim_mentions, 0,
            "MENTIONS must live on a relation object, not on the claim revision"
        );
        let relation_objects: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.kind='assertion' AND ko.state='active'
                   AND json_extract(kr.payload_json,'$.value.form')='relation'
                   AND UPPER(json_extract(kr.payload_json,'$.value.relation.predicate_id'))='MENTIONS'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(relation_objects, 1);
        let _ = concept_id;
    }

    #[test]
    fn entity_link_mentions_are_visible_to_default_graph_expansion() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let claim_id = publish_claim(
            &mut store,
            "Policy meetings change funding costs.",
            "graph-claim",
        );
        entity_link(&mut store, Some(&SecretEntityChat), None, 10, false).unwrap();
        crate::rebuild_signals(&mut store).unwrap();

        let concept_id: String = store
            .connection()
            .query_row(
                "SELECT ko.knowledge_id FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.kind='concept' AND ko.state='active'
                   AND json_extract(kr.payload_json,'$.value.name')='SecretConcept'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        let mut query = gswiki_domain::QuerySpec::for_text("Policy meetings", 10);
        query.max_depth = 1;
        let outcome = crate::SearchService::new(&mut store).search(query).unwrap();
        let found: Vec<_> = outcome
            .slice
            .items
            .iter()
            .map(|item| item.knowledge_id.as_str().to_owned())
            .collect();
        assert!(found.iter().any(|id| id == claim_id.as_str()));
        assert!(
            found.iter().any(|id| id == &concept_id),
            "default graph expansion must reach the mentioned concept, got {found:?}"
        );
    }
}
