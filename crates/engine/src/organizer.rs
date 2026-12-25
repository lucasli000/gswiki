//! Read-only organization diagnostics. Suggestions never mutate or merge Canonical objects.

use crate::{Result, Store};
use gswiki_domain::KnowledgeId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrganizationSuggestion {
    pub kind: String,
    pub severity: String,
    pub title: String,
    pub knowledge_ids: Vec<KnowledgeId>,
    pub reason: String,
    pub recommended_action: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrganizationReport {
    pub duplicate_groups: u64,
    pub orphan_objects: u64,
    pub missing_evidence_revisions: u64,
    pub suggestions: Vec<OrganizationSuggestion>,
    pub truncated: bool,
}

#[derive(Debug)]
pub struct OrganizerService<'a> {
    store: &'a Store,
}

impl<'a> OrganizerService<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store }
    }

    pub fn diagnose(&self, limit: u32) -> Result<OrganizationReport> {
        let limit = limit.clamp(1, 100) as i64;
        let mut suggestions = Vec::new();
        let connection = self.store.connection();
        let mut duplicates = connection.prepare(
            "WITH current AS (
                SELECT ko.knowledge_id,LOWER(TRIM(COALESCE(
                    json_extract(kr.payload_json,'$.value.name'),
                    json_extract(kr.payload_json,'$.value.claim_text'),''))) AS normalized
                FROM knowledge_object ko JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision
                WHERE ko.state='active'
             ) SELECT normalized,GROUP_CONCAT(knowledge_id),COUNT(*) FROM current
             WHERE normalized<>'' GROUP BY normalized HAVING COUNT(*)>1
             ORDER BY COUNT(*) DESC,normalized LIMIT ?1",
        )?;
        let duplicate_rows = duplicates.query_map([limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut duplicate_groups = 0;
        for row in duplicate_rows {
            let (title, ids, _) = row?;
            duplicate_groups += 1;
            suggestions.push(OrganizationSuggestion {
                kind: "duplicate_title".into(),
                severity: "review".into(),
                title: format!("重复标题：{title}"),
                knowledge_ids: parse_ids(&ids),
                reason: "当前头修订具有完全相同的规范化名称或文本；可能是重复，也可能是有意同名。"
                    .into(),
                recommended_action:
                    "人工核对证据和语义后，再通过幂等 CleaningChangeSet 合并或保留。".into(),
            });
        }

        let mut orphans = connection.prepare(
            "SELECT ko.knowledge_id FROM knowledge_object ko
             WHERE ko.state='active'
               AND NOT EXISTS(SELECT 1 FROM relation_participant rp WHERE rp.revision_id=ko.head_revision)
               AND NOT EXISTS(
                   SELECT 1 FROM relation_participant rp
                   JOIN knowledge_object ro ON ro.head_revision=rp.revision_id AND ro.state='active'
                   WHERE rp.target_id=ko.knowledge_id
               ) ORDER BY ko.knowledge_id LIMIT ?1",
        )?;
        let orphan_rows = orphans.query_map([limit], |row| row.get::<_, String>(0))?;
        let mut orphan_objects = 0;
        for row in orphan_rows {
            orphan_objects += 1;
            let id = row?;
            suggestions.push(OrganizationSuggestion {
                kind: "orphan_object".into(),
                severity: "info".into(),
                title: "孤立知识节点".into(),
                knowledge_ids: parse_ids(&id),
                reason: "当前头修订既没有发出活动关系，也没有被活动关系引用。".into(),
                recommended_action: "检查是否应接入 Topic、Relation，或作为独立参考知识保留。"
                    .into(),
            });
        }

        let mut missing = connection.prepare(
            "SELECT ko.knowledge_id FROM knowledge_object ko
             WHERE ko.state='active' AND NOT EXISTS(
                 SELECT 1 FROM canonical_evidence_link cel WHERE cel.subject_revision=ko.head_revision
             ) ORDER BY ko.knowledge_id LIMIT ?1",
        )?;
        let missing_rows = missing.query_map([limit], |row| row.get::<_, String>(0))?;
        let mut missing_evidence_revisions = 0;
        for row in missing_rows {
            missing_evidence_revisions += 1;
            let id = row?;
            suggestions.push(OrganizationSuggestion {
                kind: "missing_evidence".into(),
                severity: "review".into(),
                title: "当前修订未绑定证据".into(),
                knowledge_ids: parse_ids(&id),
                reason: "证据链接按修订保存；旧修订有证据不代表当前修订也有。".into(),
                recommended_action: "补充来源修订和证据摘录，或明确标记为待验证知识。".into(),
            });
        }
        Ok(OrganizationReport {
            duplicate_groups,
            orphan_objects,
            missing_evidence_revisions,
            truncated: suggestions.len() >= (limit as usize) * 3,
            suggestions,
        })
    }
}

fn parse_ids(ids: &str) -> Vec<KnowledgeId> {
    ids.split(',')
        .filter_map(|id| KnowledgeId::from_value(id).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::CanonicalPayload;

    #[test]
    fn reports_duplicates_orphans_and_missing_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        for index in 0..2 {
            CanonicalEngine::new(&mut store)
                .publish(
                    KnowledgeId::new(),
                    CanonicalPayload::Concept {
                        name: "Same Title".into(),
                        aliases: vec![],
                        summary: format!("draft {index}"),
                    },
                    None,
                    CommandControl::new("test", "publish", &format!("organize-{index}")),
                )
                .unwrap();
        }
        let report = OrganizerService::new(&store).diagnose(20).unwrap();
        assert_eq!(report.duplicate_groups, 1);
        assert_eq!(report.orphan_objects, 2);
        assert_eq!(report.missing_evidence_revisions, 2);
        assert!(report.suggestions.len() >= 3);
    }

    #[test]
    fn same_predicate_relation_triples_are_not_reported_as_duplicate_titles() {
        use gswiki_domain::{
            AssertionForm, AssertionPayload, ParticipantTarget, RelationPayload, RoleParticipant,
            ValidInterval,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        for index in 0..2 {
            CanonicalEngine::new(&mut store)
                .publish(
                    KnowledgeId::new(),
                    CanonicalPayload::Assertion(AssertionPayload {
                        form: AssertionForm::Relation,
                        claim_text: None,
                        relation: Some(RelationPayload {
                            predicate_id: "CO_OCCURS".into(),
                            participants: vec![RoleParticipant {
                                role_id: "entity".into(),
                                ordinal: 0,
                                target: ParticipantTarget::Literal {
                                    value: format!("entity-{index}"),
                                    unit: None,
                                },
                            }],
                            strength: None,
                            distribution: None,
                        }),
                        valid: ValidInterval::unknown(),
                    }),
                    None,
                    CommandControl::new("test", "publish", &format!("relation-{index}")),
                )
                .unwrap();
        }
        let report = OrganizerService::new(&store).diagnose(20).unwrap();
        assert_eq!(report.duplicate_groups, 0);
        assert!(report
            .suggestions
            .iter()
            .all(|suggestion| suggestion.kind != "duplicate_title"));
    }
}
