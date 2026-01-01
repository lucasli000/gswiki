//! [修改内容→影响范围→验证方式]
//! 生成明确标记的合成展示工作区，覆盖概念、断言、关系与证据；不读取或修改旧库。
//! 固定知识 ID 与幂等操作保证重复执行不产生副本；单元测试验证重复播种。

use anyhow::Result;
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, EvidenceId, KnowledgeId, ParticipantTarget,
    RelationPayload, RevisionId, RoleParticipant, SourceId, SourceRevisionId, ValidInterval,
};
use gswiki_engine::{
    CanonicalEngine, CommandControl, EvidenceService, RegisterEvidenceInput, Store,
};
use serde_json::{json, Value};

fn id(value: &str) -> Result<KnowledgeId> {
    KnowledgeId::from_value(value).map_err(anyhow::Error::msg)
}

fn publish(
    canonical: &mut CanonicalEngine<'_>,
    knowledge_id: KnowledgeId,
    payload: CanonicalPayload,
    operation: &str,
) -> Result<RevisionId> {
    let receipt = canonical.publish(
        knowledge_id,
        payload,
        None,
        CommandControl::new("showcase", "seed synthetic showcase", operation),
    )?;
    Ok(receipt.head_revisions[0].revision_id.clone())
}

pub fn seed_showcase(root: &std::path::Path) -> Result<Value> {
    let mut store = Store::open(root)?;
    let mut revisions = std::collections::BTreeMap::new();
    let concepts = [
        (
            "gaussian",
            "Gaussian Splatting 高斯泼溅",
            "以带位置、尺度、颜色与透明度的高斯基元形成可导航的知识视觉投影。",
        ),
        (
            "canonical",
            "Canonical Graph 权威图谱",
            "权威知识与不可变修订的唯一事实来源，视觉资产不得反向改写。",
        ),
        (
            "evidence",
            "Evidence Chain 证据链",
            "把知识断言连接到来源修订、定位符、摘录和内容哈希。",
        ),
        (
            "snapshot",
            "Snapshot Isolation 快照隔离",
            "分页和场景读取固定在同一知识快照，避免并发发布改变结果。",
        ),
        (
            "replay",
            "Deterministic Replay 确定性重放",
            "通过内容寻址产物与确定性 CPU 参考渲染核验执行结果。",
        ),
        (
            "relation",
            "Relation Emergence 关系涌现",
            "仅将 Canonical Relation 的参与者映射为空间连线和流动粒子。",
        ),
        (
            "universe",
            "Knowledge Universe 知识宇宙",
            "用于检索、观察关系与追溯证据的三维工作台。",
        ),
        (
            "audit",
            "Full Audit 全审计",
            "保存全候选、可观察执行、场景状态和认证结果，不伪造模型隐藏推理。",
        ),
    ];
    {
        let mut canonical = CanonicalEngine::new(&mut store);
        for (key, name, summary) in concepts {
            let knowledge_id = id(&format!("kno_showcase_{key}"))?;
            let revision = publish(
                &mut canonical,
                knowledge_id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec!["showcase".into(), "知识".into()],
                    summary: summary.into(),
                },
                &format!("showcase-concept-{key}-v1"),
            )?;
            revisions.insert(knowledge_id, revision);
        }
        let claim_id = id("kno_showcase_projection_claim")?;
        let claim_revision = publish(
            &mut canonical,
            claim_id.clone(),
            CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some(
                    "高斯场景是可重建的有损知识投影，Canonical Graph 才是知识真值。".into(),
                ),
                relation: None,
                valid: ValidInterval::unknown(),
            }),
            "showcase-claim-projection-v1",
        )?;
        revisions.insert(claim_id, claim_revision);

        let relations = [
            ("visualizes", "知识_视觉化", "gaussian", "universe"),
            ("grounds", "知识_锚定", "gaussian", "evidence"),
            ("preserves", "知识_固定", "snapshot", "replay"),
            ("connects", "知识_连接", "relation", "canonical"),
            ("traces", "知识_追踪", "evidence", "audit"),
            ("projects", "知识_投影", "canonical", "gaussian"),
        ];
        for (key, predicate, from, to) in relations {
            let relation_id = id(&format!("kno_showcase_relation_{key}"))?;
            let revision = publish(
                &mut canonical,
                relation_id.clone(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Relation,
                    claim_text: None,
                    relation: Some(RelationPayload {
                        predicate_id: predicate.into(),
                        participants: vec![
                            RoleParticipant {
                                role_id: "subject".into(),
                                ordinal: 0,
                                target: ParticipantTarget::Knowledge {
                                    id: id(&format!("kno_showcase_{from}"))?,
                                    basis_revision: None,
                                },
                            },
                            RoleParticipant {
                                role_id: "object".into(),
                                ordinal: 1,
                                target: ParticipantTarget::Knowledge {
                                    id: id(&format!("kno_showcase_{to}"))?,
                                    basis_revision: None,
                                },
                            },
                        ],
                        strength: None,
                        distribution: None,
                    }),
                    valid: ValidInterval::unknown(),
                }),
                &format!("showcase-relation-{key}-v1"),
            )?;
            revisions.insert(relation_id, revision);
        }
    }

    let evidence = EvidenceService::new(&store);
    let source_id = SourceId::from_value("src_showcase_handbook").map_err(anyhow::Error::msg)?;
    let source_revision_id =
        SourceRevisionId::from_value("srev_showcase_handbook_v1").map_err(anyhow::Error::msg)?;
    evidence.register_source(&source_id, "synthetic_showcase", "showcase-handbook")?;
    evidence.register_source_revision(
        &source_revision_id,
        &source_id,
        Some("v1"),
        "sha256:synthetic-showcase-source",
        &chrono::Utc::now().to_rfc3339(),
    )?;
    let subject = id("kno_showcase_projection_claim")?;
    evidence.register_evidence(&RegisterEvidenceInput {
        evidence_id: &EvidenceId::from_value("evi_showcase_projection_note")
            .map_err(anyhow::Error::msg)?,
        source_revision_id: &source_revision_id,
        locator: "§2 Visual projection",
        excerpt: "场景是权威知识的可重建投影；坐标、透明度与排序不得写回知识真值。",
        content_hash: "sha256:synthetic-showcase-excerpt",
        subject_id: &subject,
        subject_revision: &revisions[&subject],
        effect: "supports",
    })?;
    Ok(json!({
        "status": "ready",
        "dataset": "synthetic_showcase_v1",
        "canonical_objects": revisions.len(),
        "relations": 6,
        "evidence": 1,
        "query": "知识",
        "warning": "Synthetic showcase data; not imported from the legacy memory database."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn showcase_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let first = seed_showcase(directory.path()).unwrap();
        let second = seed_showcase(directory.path()).unwrap();
        assert_eq!(first["canonical_objects"], 15);
        assert_eq!(second["canonical_objects"], 15);
        let store = Store::open(directory.path()).unwrap();
        let count: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM knowledge_object", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 15);
    }
}
