//! Open semantic dimensions backed by versioned Canonical relation assertions.
//! The dimension layer is a typed projection over the relation store, never a second truth table.

use crate::{CanonicalEngine, CommandControl, CommandReceipt, EngineError, Result, Store};
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, DimensionKey, DimensionValue, KnowledgeId,
    ParticipantTarget, RelationPayload, RevisionId, RoleParticipant, SemanticDistribution,
    ValidInterval,
};
use rusqlite::params_from_iter;
use std::collections::{BTreeMap, HashSet};

pub const DIMENSION_SUBJECT_ROLE: &str = "dimension_subject";
pub const DIMENSION_VALUE_ROLE: &str = "dimension_value";

#[derive(Debug, Clone)]
pub struct DimensionInput {
    pub relation_id: KnowledgeId,
    pub subject_id: KnowledgeId,
    pub dimension: DimensionKey,
    pub target: ParticipantTarget,
    pub distribution: Option<SemanticDistribution>,
    pub valid: ValidInterval,
    pub control: CommandControl,
}

pub fn attach_dimension(store: &mut Store, input: DimensionInput) -> Result<CommandReceipt> {
    if matches!(&input.target, ParticipantTarget::Literal { value, .. } if value.trim().is_empty())
    {
        return Err(EngineError::InvalidData(
            "dimension literal value must not be empty".into(),
        ));
    }
    if let Some(distribution) = &input.distribution {
        distribution.validate().map_err(EngineError::InvalidData)?;
    }
    CanonicalEngine::new(store).publish(
        input.relation_id,
        CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Relation,
            claim_text: None,
            relation: Some(RelationPayload {
                predicate_id: input.dimension.predicate(),
                participants: vec![
                    RoleParticipant {
                        role_id: DIMENSION_SUBJECT_ROLE.into(),
                        ordinal: 0,
                        target: ParticipantTarget::Knowledge {
                            id: input.subject_id,
                            basis_revision: None,
                        },
                    },
                    RoleParticipant {
                        role_id: DIMENSION_VALUE_ROLE.into(),
                        ordinal: 1,
                        target: input.target,
                    },
                ],
                strength: None,
                distribution: input.distribution,
            }),
            valid: input.valid,
        }),
        None,
        input.control,
    )
}

#[derive(Debug)]
pub struct DimensionService<'a> {
    store: &'a Store,
}

impl<'a> DimensionService<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store }
    }

    pub fn for_knowledge(&self, knowledge_id: &KnowledgeId) -> Result<Vec<DimensionValue>> {
        Ok(self
            .for_subjects(std::slice::from_ref(knowledge_id))?
            .remove(knowledge_id)
            .unwrap_or_default())
    }

    pub fn for_subjects(
        &self,
        subjects: &[KnowledgeId],
    ) -> Result<BTreeMap<KnowledgeId, Vec<DimensionValue>>> {
        if subjects.is_empty() {
            return Ok(BTreeMap::new());
        }
        let placeholders = std::iter::repeat_n("?", subjects.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT subject.target_id,relation.knowledge_id,relation.head_revision,
                    value.target_id,value.basis_revision,value.literal_value,value.literal_unit,
                    relation_revision.payload_json,
                    (SELECT COUNT(*) FROM canonical_evidence_link evidence
                     WHERE evidence.subject_revision=relation.head_revision)
             FROM knowledge_object relation
             JOIN knowledge_revision relation_revision ON relation_revision.revision_id=relation.head_revision
             JOIN relation_participant subject ON subject.revision_id=relation.head_revision
             JOIN relation_participant value ON value.revision_id=relation.head_revision
             WHERE relation.state='active'
               AND subject.role_id=?1 AND value.role_id=?2
               AND subject.target_id IN ({placeholders})
             ORDER BY subject.target_id,relation.knowledge_id"
        );
        let mut statement = self.store.connection().prepare(&sql)?;
        let arguments = std::iter::once(DIMENSION_SUBJECT_ROLE)
            .chain(std::iter::once(DIMENSION_VALUE_ROLE))
            .chain(subjects.iter().map(KnowledgeId::as_str));
        let rows = statement.query_map(params_from_iter(arguments), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?;
        let mut output = BTreeMap::new();
        for row in rows {
            let (
                subject,
                relation_id,
                revision_id,
                target_id,
                basis_revision,
                literal_value,
                literal_unit,
                payload_json,
                evidence_count,
            ) = row?;
            let payload: CanonicalPayload = serde_json::from_str(&payload_json)?;
            let CanonicalPayload::Assertion(assertion) = payload else {
                continue;
            };
            let Some(relation) = assertion.relation else {
                continue;
            };
            let Some(dimension) = DimensionKey::from_predicate(&relation.predicate_id) else {
                continue;
            };
            let target = if let Some(target_id) = target_id {
                ParticipantTarget::Knowledge {
                    id: KnowledgeId::from_value(&target_id).map_err(EngineError::InvalidData)?,
                    basis_revision: basis_revision
                        .map(|value| RevisionId::from_value(&value))
                        .transpose()
                        .map_err(EngineError::InvalidData)?,
                }
            } else {
                ParticipantTarget::Literal {
                    value: literal_value.unwrap_or_default(),
                    unit: literal_unit,
                }
            };
            output
                .entry(typed_id(&subject)?)
                .or_insert_with(Vec::new)
                .push(DimensionValue {
                    relation_id: typed_id(&relation_id)?,
                    revision_id: RevisionId::from_value(&revision_id)
                        .map_err(EngineError::InvalidData)?,
                    dimension,
                    target,
                    distribution: relation.distribution,
                    valid: assertion.valid,
                    evidence_count: evidence_count.max(0) as u64,
                });
        }
        Ok(output)
    }

    pub fn keys(&self, limit: u32) -> Result<Vec<(DimensionKey, u64)>> {
        let limit = limit.clamp(1, 200) as i64;
        let mut statement = self.store.connection().prepare(
            "SELECT json_extract(revision.payload_json,'$.value.relation.predicate_id') AS predicate,
                    COUNT(*)
             FROM knowledge_object relation
             JOIN knowledge_revision revision ON revision.revision_id=relation.head_revision
             WHERE relation.state='active' AND predicate LIKE 'dimension:%'
             GROUP BY predicate ORDER BY predicate LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut keys = Vec::new();
        for row in rows {
            let (predicate, count) = row?;
            if let Some(key) = DimensionKey::from_predicate(&predicate) {
                keys.push((key, count.max(0) as u64));
            }
        }
        Ok(keys)
    }

    pub fn subject_ids_for_dimension(
        &self,
        dimension: &DimensionKey,
    ) -> Result<HashSet<KnowledgeId>> {
        let mut statement = self.store.connection().prepare(
            "SELECT subject.target_id FROM knowledge_object relation
             JOIN knowledge_revision revision ON revision.revision_id=relation.head_revision
             JOIN relation_participant subject ON subject.revision_id=relation.head_revision
             WHERE relation.state='active' AND subject.role_id=?1
               AND json_extract(revision.payload_json,'$.value.relation.predicate_id')=?2",
        )?;
        let rows = statement
            .query_map([DIMENSION_SUBJECT_ROLE, &dimension.predicate()], |row| {
                row.get::<_, String>(0)
            })?;
        Ok(rows
            .filter_map(|row| row.ok().and_then(|id| typed_id(&id).ok()))
            .collect())
    }
}

fn typed_id(value: &str) -> Result<KnowledgeId> {
    KnowledgeId::from_value(value)
        .map_err(EngineError::InvalidData)
        .and_then(|id| {
            if id.as_str() == value {
                Ok(id)
            } else {
                Err(EngineError::InvalidData(
                    "invalid stored knowledge id".into(),
                ))
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CommandControl;
    use gswiki_domain::CanonicalPayload;

    fn concept(store: &mut Store, name: &str, key: &str) -> KnowledgeId {
        let id = KnowledgeId::new();
        CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: name.into(),
                },
                None,
                CommandControl::new("test", "publish", key),
            )
            .unwrap();
        id
    }

    #[test]
    fn attaches_literal_entity_and_custom_numeric_dimensions() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let subject = concept(&mut store, "Subject", "dimension-subject");
        let tool = concept(&mut store, "Tool", "dimension-tool");
        for (key, dimension, target, distribution) in [
            (
                "background",
                DimensionKey::new(DimensionKey::BACKGROUND).unwrap(),
                ParticipantTarget::Literal {
                    value: "distributed knowledge".into(),
                    unit: None,
                },
                None,
            ),
            (
                "tool",
                DimensionKey::new(DimensionKey::TOOL).unwrap(),
                ParticipantTarget::Knowledge {
                    id: tool.clone(),
                    basis_revision: None,
                },
                None,
            ),
            (
                "custom",
                DimensionKey::new("domain:physics:energy").unwrap(),
                ParticipantTarget::Literal {
                    value: "energy".into(),
                    unit: Some("joule".into()),
                },
                Some(SemanticDistribution {
                    mean: Some(42.0),
                    variance: Some(4.0),
                    weight: 0.7,
                }),
            ),
        ] {
            attach_dimension(
                &mut store,
                DimensionInput {
                    relation_id: KnowledgeId::new(),
                    subject_id: subject.clone(),
                    dimension,
                    target,
                    distribution,
                    valid: ValidInterval::unknown(),
                    control: CommandControl::new("test", "attach dimension", key),
                },
            )
            .unwrap();
        }
        let service = DimensionService::new(&store);
        let values = service.for_knowledge(&subject).unwrap();
        assert_eq!(values.len(), 3);
        assert_eq!(service.keys(10).unwrap().len(), 3);
        assert_eq!(
            service
                .subject_ids_for_dimension(&DimensionKey::new("domain:physics:energy").unwrap())
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            vec![subject]
        );
    }
}
