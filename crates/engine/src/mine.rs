//! Semantic relation mining.
//!
//! The graph had 97k relations and only 31 of them were semantic: everything else was
//! CO_OCCURS or CONTAINS, which are structural facts, not claims about how knowledge
//! depends on other knowledge. "Relations decide whether knowledge is correct and
//! usable" cannot hold on structural edges.
//!
//! ## Why this is a pipeline rather than one extractor
//!
//! Semantic extraction has a long tail: cue phrases, entity linking, LLM judgement,
//! later cross-document reconciliation. Building any one of those directly into a
//! command produces a new command per method and a new failure mode per method. The
//! pipeline fixes the invariant stages — load context once, validate predicates,
//! deduplicate, attach evidence, persist idempotently — and lets a method arrive as a
//! `RelationExtractor` impl. Adding an LLM extractor later means adding one impl and
//! registering it; nothing else moves.
//!
//! ## Boundaries that are not negotiable
//!
//! - A relation needs evidence. An extractor may return proposals without evidence and
//!   they are dropped, not stored with a null source.
//! - Every stored relation carries the extractor id in its idempotency key, so two
//!   methods proposing the same edge do not overwrite each other's provenance.
//! - Only predicates the catalogue knows are persisted; an unknown predicate is a bug
//!   in the extractor, surfaced in the report instead of stored.

use crate::evidence_backfill::ensure_evidence;
use crate::{CanonicalEngine, CommandControl, EngineError, Result, Store};
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ParticipantTarget,
    RelationPayload, RoleParticipant, ValidInterval,
};
use serde::Serialize;
use std::collections::BTreeMap;

/// One proposed edge, before the pipeline validates it.
#[derive(Debug, Clone, PartialEq)]
pub struct RelationProposal {
    pub subject: String,
    pub predicate: &'static str,
    pub object: String,
    /// Where the claim came from: `(source path, heading, excerpt)`.
    pub evidence: Option<(String, String, String)>,
    pub confidence: f64,
}

/// One claim the miners can read, with the concepts it mentions.
#[derive(Debug, Clone)]
pub struct MiningCandidate {
    pub knowledge_id: String,
    pub source_path: String,
    pub heading: String,
    pub text: String,
}

/// Context loaded once and shared by every extractor.
#[derive(Debug, Default)]
pub struct MiningContext {
    pub candidates: Vec<MiningCandidate>,
    /// Concept names long enough to be unambiguous, longest first so a longer concept
    /// wins over a shorter one that is its prefix.
    pub concepts: Vec<String>,
}

pub trait RelationExtractor {
    /// Stable identifier; it is part of every idempotency key this extractor produces.
    fn id(&self) -> &'static str;
    fn extract(&self, context: &MiningContext) -> Vec<RelationProposal>;
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MiningReport {
    pub candidates: u64,
    pub proposals: u64,
    pub inserted: u64,
    pub duplicates: u64,
    pub rejected: u64,
    pub by_predicate: BTreeMap<String, u64>,
    pub by_extractor: BTreeMap<String, u64>,
}

/// Cue phrases mapped to predicates.
///
/// Deliberately conservative: a cue must be a phrase that states the relation in prose,
/// not a word that merely co-occurs with it. `依赖` states a dependency; `使用` does not,
/// because it appears in almost every technical sentence.
const CUES: &[(&str, &str)] = &[
    ("导致", "CAUSES"),
    ("引起", "CAUSES"),
    ("造成", "CAUSES"),
    ("根本原因", "CAUSES"),
    ("依赖", "DEPENDS_ON"),
    ("前置条件", "DEPENDS_ON"),
    ("必须先", "DEPENDS_ON"),
    ("基于", "DERIVED_FROM"),
    ("依据", "DERIVED_FROM"),
    ("禁止", "CONSTRAINS"),
    ("不允许", "CONSTRAINS"),
    ("必须", "CONSTRAINS"),
    ("只能", "CONSTRAINS"),
    ("冲突", "CONTRADICTS"),
    ("矛盾", "CONTRADICTS"),
    ("替代", "SUPERSEDES"),
    ("废弃", "SUPERSEDES"),
    ("前提", "PRESUPPOSES"),
    ("使得", "ENABLES"),
];

/// Rule-based semantic extractor: a claim that states a relation between two known
/// concepts yields that relation.
pub struct CueExtractor;

impl RelationExtractor for CueExtractor {
    fn id(&self) -> &'static str {
        "cue_v1"
    }

    fn extract(&self, context: &MiningContext) -> Vec<RelationProposal> {
        let mut proposals = Vec::new();
        for candidate in &context.candidates {
            let text = &candidate.text;
            // Concept mentions in order of appearance, so the relation direction can
            // follow the sentence rather than the concept list order.
            let mut mentions: Vec<(usize, &str)> = Vec::new();
            for concept in &context.concepts {
                for (position, _) in text.match_indices(concept.as_str()) {
                    mentions.push((position, concept.as_str()));
                }
            }
            mentions.sort_by_key(|(position, _)| *position);
            mentions.dedup_by_key(|(position, _)| *position);
            if mentions.len() < 2 {
                continue;
            }
            for (cue, predicate) in CUES {
                let Some(cue_at) = text.find(cue) else {
                    continue;
                };
                // Nearest concept before the cue is the subject; nearest after is the
                // object. Absent either side there is no stated relation.
                let subject = mentions
                    .iter()
                    .rfind(|(position, _)| *position < cue_at)
                    .map(|(_, name)| *name);
                let object = mentions
                    .iter()
                    .find(|(position, _)| *position > cue_at)
                    .map(|(_, name)| *name);
                let (Some(subject), Some(object)) = (subject, object) else {
                    continue;
                };
                if subject == object {
                    continue;
                }
                proposals.push(RelationProposal {
                    subject: subject.to_owned(),
                    predicate,
                    object: object.to_owned(),
                    evidence: Some((
                        candidate.source_path.clone(),
                        candidate.heading.clone(),
                        text.chars().take(240).collect(),
                    )),
                    confidence: 0.6,
                });
            }
        }
        proposals
    }
}

/// LLM extractor: asks the configured chat model for the relations a passage states.
///
/// The model is constrained to concepts that literally appear in the passage, so its
/// freedom is choosing the predicate, not inventing entities. Proposals still pass the
/// same pipeline gate as the cue extractor, including the evidence requirement.
pub struct LlmExtractor {
    chat: std::sync::Arc<dyn crate::model::Chat>,
    batch: usize,
}

impl LlmExtractor {
    pub fn new(chat: std::sync::Arc<dyn crate::model::Chat>, batch: usize) -> Self {
        Self { chat, batch }
    }
}

impl RelationExtractor for LlmExtractor {
    fn id(&self) -> &'static str {
        "llm_v1"
    }

    fn extract(&self, context: &MiningContext) -> Vec<RelationProposal> {
        let mut proposals = Vec::new();
        for chunk in context.candidates.chunks(self.batch.max(1)) {
            let mut prompt = String::from(
                "You extract relations that the text STATES.\n\
                 Return JSON: {\"relations\":[{\"subject\":..,\"predicate\":..,\"object\":..,\"quote\":..}]}\n\
                 Allowed predicates: CAUSES, DEPENDS_ON, CONTRADICTS, CONSTRAINS, SUPERSEDES, DERIVED_FROM, PRESUPPOSES, ENABLES.\n\
                 subject and object MUST be copied exactly from the candidate list. Only emit a relation the text states, never one you infer from similarity. Empty list is a valid answer.\n",
            );
            for (index, candidate) in chunk.iter().enumerate() {
                let concepts: Vec<&str> = context
                    .concepts
                    .iter()
                    .filter(|concept| candidate.text.contains(concept.as_str()))
                    .take(12)
                    .map(String::as_str)
                    .collect();
                if concepts.len() < 2 {
                    continue;
                }
                prompt.push_str(&format!(
                    "\n[{}] concepts: {}\ntext: {}\n",
                    index,
                    concepts.join(" | "),
                    candidate.text.chars().take(600).collect::<String>()
                ));
            }
            if !prompt.contains("concepts: ") {
                continue;
            }
            let raw = match self
                .chat
                .complete(&[crate::model::ChatMessage::user(prompt)], 2_000)
            {
                Ok(text) => text,
                Err(_) => continue,
            };
            let cleaned = raw
                .trim()
                .trim_start_matches("```json")
                .trim_start_matches("```")
                .trim_end_matches("```")
                .trim();
            let value = match serde_json::from_str::<serde_json::Value>(cleaned) {
                Ok(value) => value,
                Err(_) => continue,
            };
            let Some(items) = value.get("relations").and_then(|value| value.as_array()) else {
                continue;
            };
            for item in items {
                let (Some(subject), Some(predicate), Some(object)) = (
                    item.get("subject").and_then(|value| value.as_str()),
                    item.get("predicate").and_then(|value| value.as_str()),
                    item.get("object").and_then(|value| value.as_str()),
                ) else {
                    continue;
                };
                let Some(named) = PREDICATE_NAMES.iter().find(|name| **name == predicate) else {
                    continue;
                };
                let Some(candidate) = chunk.iter().find(|candidate| {
                    candidate.text.contains(subject) && candidate.text.contains(object)
                }) else {
                    continue;
                };
                proposals.push(RelationProposal {
                    subject: subject.to_owned(),
                    predicate: named,
                    object: object.to_owned(),
                    evidence: Some((
                        candidate.source_path.clone(),
                        candidate.heading.clone(),
                        candidate.text.chars().take(240).collect(),
                    )),
                    confidence: 0.75,
                });
            }
        }
        proposals
    }
}

/// Predicates an extractor is allowed to propose, kept as a list so the LLM is
/// constrained to the catalogue rather than free-forming identifiers.
const PREDICATE_NAMES: &[&str] = &[
    "CAUSES",
    "DEPENDS_ON",
    "CONTRADICTS",
    "CONSTRAINS",
    "SUPERSEDES",
    "DERIVED_FROM",
    "PRESUPPOSES",
    "ENABLES",
];

/// Extractors active in this build.
///
/// An LLM extractor is added by implementing `RelationExtractor` and returning it here;
/// the pipeline below needs no change.
pub fn default_extractors() -> Vec<Box<dyn RelationExtractor>> {
    vec![Box::new(CueExtractor)]
}

/// Extractors including the configured chat model, when one is available.
///
/// Registration is the only step a new method needs; the pipeline, evidence rule and
/// idempotency are unchanged.
pub fn extractors_with_llm(
    chat: Option<std::sync::Arc<dyn crate::model::Chat>>,
) -> Vec<Box<dyn RelationExtractor>> {
    let mut extractors = default_extractors();
    if let Some(chat) = chat {
        extractors.push(Box::new(LlmExtractor::new(chat, 8)));
    }
    extractors
}

fn load_context(store: &Store, limit: usize) -> Result<MiningContext> {
    let mut context = MiningContext::default();
    {
        let mut statement = store.connection().prepare(
            "SELECT s.knowledge_id, s.source_path, s.heading, s.content
             FROM canonical_imported_section s
             JOIN knowledge_object ko ON ko.knowledge_id = s.knowledge_id
             WHERE ko.state = 'active'
             ORDER BY LENGTH(s.content) DESC
             LIMIT ?1",
        )?;
        let rows = statement.query_map([limit as i64], |row| {
            Ok(MiningCandidate {
                knowledge_id: row.get(0)?,
                source_path: row.get(1)?,
                heading: row.get(2)?,
                text: row.get(3)?,
            })
        })?;
        for row in rows {
            context.candidates.push(row?);
        }
    }
    // Concepts that can be matched in prose: short names produce noise and are skipped.
    let mut statement = store.connection().prepare(
        "SELECT json_extract(kr.payload_json,'$.value.name')
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.kind='concept' AND ko.state='active'
           AND LENGTH(TRIM(json_extract(kr.payload_json,'$.value.name'))) >= 4",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut concepts: Vec<String> = rows.collect::<std::result::Result<Vec<_>, _>>()?;
    concepts.retain(|name| !name.trim().is_empty());
    concepts.sort_by_key(|name| std::cmp::Reverse(name.chars().count()));
    concepts.dedup();
    context.concepts = concepts;
    Ok(context)
}

/// Resolve a concept name to its knowledge object id.
fn concept_index(store: &Store) -> Result<Vec<(String, String)>> {
    let mut statement = store.connection().prepare(
        "SELECT json_extract(kr.payload_json,'$.value.name'), ko.knowledge_id
         FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.kind='concept' AND ko.state='active'",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn publish_relation(
    store: &mut Store,
    subject: &KnowledgeId,
    object: &KnowledgeId,
    predicate: &str,
    extractor: &str,
) -> Result<()> {
    let payload = CanonicalPayload::Assertion(AssertionPayload {
        form: AssertionForm::Relation,
        claim_text: None,
        relation: Some(RelationPayload {
            predicate_id: predicate.to_owned(),
            participants: vec![
                RoleParticipant {
                    role_id: "subject".to_owned(),
                    ordinal: 0,
                    target: ParticipantTarget::Knowledge {
                        id: subject.clone(),
                        basis_revision: None,
                    },
                },
                RoleParticipant {
                    role_id: "object".to_owned(),
                    ordinal: 1,
                    target: ParticipantTarget::Knowledge {
                        id: object.clone(),
                        basis_revision: None,
                    },
                },
            ],
            strength: None,
            distribution: None,
        }),
        valid: ValidInterval::unknown(),
    });
    // Identity is (extractor, subject, predicate, object): two methods may propose the
    // same edge, and both provenances deserve to exist rather than overwrite each other.
    let key = format!(
        "mine:{extractor}:{predicate}:{}:{}",
        subject.as_str(),
        object.as_str()
    );
    CanonicalEngine::new(store).publish(
        KnowledgeId::new(),
        payload,
        None,
        CommandControl::new("relation_mine", &format!("mine {predicate}"), &key),
    )?;
    Ok(())
}

/// Run every extractor through the fixed pipeline.
pub fn mine(
    store: &mut Store,
    extractors: &[Box<dyn RelationExtractor>],
    limit: usize,
    dry_run: bool,
) -> Result<MiningReport> {
    let context = load_context(store, limit)?;
    let mut report = MiningReport {
        candidates: context.candidates.len() as u64,
        ..Default::default()
    };
    if context.candidates.is_empty() {
        return Err(EngineError::InvalidData(
            "no imported sections to mine; run import-docs first".into(),
        ));
    }
    let index: BTreeMap<String, String> = concept_index(store)?.into_iter().collect();

    for extractor in extractors {
        let proposals = extractor.extract(&context);
        report.proposals += proposals.len() as u64;
        report
            .by_extractor
            .insert(extractor.id().to_owned(), proposals.len() as u64);
        let mut seen: std::collections::BTreeSet<(String, String, String)> =
            std::collections::BTreeSet::new();
        for proposal in proposals {
            let (Some(subject_id), Some(object_id)) = (
                index.get(&proposal.subject).cloned(),
                index.get(&proposal.object).cloned(),
            ) else {
                report.rejected += 1;
                continue;
            };
            if !seen.insert((
                subject_id.clone(),
                proposal.predicate.to_owned(),
                object_id.clone(),
            )) {
                report.duplicates += 1;
                continue;
            }
            // Evidence is mandatory: a relation without a source is an opinion.
            let Some((path, heading, excerpt)) = proposal.evidence else {
                report.rejected += 1;
                continue;
            };
            if dry_run {
                // dry-run 必须预测实跑的 already-bound 行为：幂等键
                // （mine:extractor:predicate:subject:object）已存在的关系
                // 实跑时判 duplicates，不能虚报为 inserted。
                let key = format!(
                    "mine:{}:{}:{}:{}",
                    extractor.id(),
                    proposal.predicate,
                    subject_id,
                    object_id
                );
                let exists: bool = store.connection().query_row(
                    "SELECT EXISTS(SELECT 1 FROM cleaning_changeset WHERE idempotency_key=?1)",
                    [&key],
                    |row| row.get(0),
                )?;
                if exists {
                    report.duplicates += 1;
                } else {
                    report.inserted += 1;
                    *report
                        .by_predicate
                        .entry(proposal.predicate.to_owned())
                        .or_default() += 1;
                }
                continue;
            }
            let subject = KnowledgeId::from_value(&subject_id)
                .map_err(|error| EngineError::InvalidData(error.to_string()))?;
            let object = KnowledgeId::from_value(&object_id)
                .map_err(|error| EngineError::InvalidData(error.to_string()))?;
            match publish_relation(store, &subject, &object, proposal.predicate, extractor.id()) {
                Ok(()) => {
                    ensure_evidence(store, &subject_id, &path, &heading, &excerpt)?;
                    report.inserted += 1;
                    *report
                        .by_predicate
                        .entry(proposal.predicate.to_owned())
                        .or_default() += 1;
                }
                Err(error) => {
                    if error.to_string().contains("already bound") {
                        report.duplicates += 1;
                    } else {
                        report.rejected += 1;
                    }
                }
            }
        }
    }
    Ok(report)
}

/// 实体提取可行性验证（R101-102）：用 chat.complete 对一段知识正文提取实体，
/// 验证 LLM 返回的 JSON 质量（数组合规、实体名合理）。`#[ignore]` 手动运行：
/// `cargo test -p gswiki-engine entity_extract_probe -- --ignored`（需有效 provider）。
/// 实体链接 dry-run 成本实测（R107）：对副本的 100 个 form=claim 对象做提取，
/// 统计调用次数、JSON 合规率、实体对齐命中率——验证成本估算与提取质量。
#[cfg(test)]
mod entity_link_dryrun {
    #[test]
    #[ignore]
    fn dryrun_100_claims_cost_and_quality() {
        let root = std::env::var("GSWIKI_ROOT").unwrap_or_else(|_| ".".into());
        let root_path = std::path::Path::new(&root);
        let config = crate::model::load_config(root_path).unwrap();
        let registry = crate::model::ModelRegistry::build(config, root_path);
        let Some(chat) = registry.chat.clone() else {
            eprintln!("no chat provider; skip");
            return;
        };
        let store = crate::Store::open(root_path).unwrap();
        let claims: Vec<(String, String)> = store.connection()
            .prepare("SELECT ko.knowledge_id, json_extract(kr.payload_json,'$.value.claim_text')
                      FROM knowledge_object ko JOIN knowledge_revision kr ON kr.revision_id=ko.head_revision
                      WHERE ko.state='active' AND json_extract(kr.payload_json,'$.value.form')='claim'
                        AND length(json_extract(kr.payload_json,'$.value.claim_text')) > 50
                      LIMIT 100")
            .unwrap()
            .query_map([], |row| Ok((row.get::<_,String>(0)?, row.get::<_,String>(1)?)))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        let mut calls = 0;
        let mut json_ok = 0;
        let mut entity_total = 0;
        for (_kid, claim) in &claims {
            let prompt = format!(
                "从下面这段知识正文里提取涉及的核心实体/概念（产品名、技术组件、协议名、领域术语等），返回 JSON 数组（最多 8 个）。要求：\n1. 优先返回与已有概念库对齐的实体名（用概念的正式名称，不要自造别名）。\n2. 只提取正文明确涉及的实体，不要推断未提及的。\n3. 排除通用词：如「stage」「模板」「场景」「规则」「机制」等泛化词不是特有实体，不要提取。\n4. 返回格式：[\"实体1\", \"实体2\", ...]，无实体时返回 []。\n\n正文：\n{claim}"
            );
            let messages = vec![crate::model::ChatMessage::user(&prompt)];
            if let Ok(response) = chat.complete(&messages, 300) {
                calls += 1;
                if let Ok(entities) = serde_json::from_str::<Vec<String>>(response.trim()) {
                    json_ok += 1;
                    entity_total += entities.len();
                }
            }
        }
        eprintln!("dry-run 100 个 form=claim 对象：");
        eprintln!("  LLM 调用: {} 次", calls);
        eprintln!(
            "  JSON 合规率: {}/{} = {:.1}%",
            json_ok,
            calls,
            json_ok as f64 / calls.max(1) as f64 * 100.0
        );
        eprintln!(
            "  提取实体总数: {} 个（平均每对象 {:.1} 个）",
            entity_total,
            entity_total as f64 / json_ok.max(1) as f64
        );
        eprintln!("  全量成本估算: 15,940 对象 × 1 次 = 15,940 次调用");
    }
}

#[cfg(test)]
mod entity_extract_probe {
    #[test]
    #[ignore]
    fn probe_entity_extraction_quality() {
        let root = std::env::var("GSWIKI_ROOT").unwrap_or_else(|_| ".".into());
        let config = crate::model::load_config(std::path::Path::new(&root)).unwrap();
        let registry = crate::model::ModelRegistry::build(config, std::path::Path::new(&root));
        let Some(chat) = registry.chat.clone() else {
            eprintln!("no chat provider; skip");
            return;
        };
        let claims = [
            "场景：把风控规则灰度推到全量。机制：jump-gray-task 的 stage 是目标阶段序号，模板阶段索引从 0 起、共 N 档；stage=N-1（最后一档，如 100% 外灰）表示全量。灰度模板选择必须查实际关联任务，不能凭名称猜。",
            "wgpu 是 Rust GPU 的事实标准，跨平台 Vulkan/Metal/D3D12/OpenGL/WebGPU。Naga 着色器编译器把 WGSL 翻译成各平台原生着色语言，wgpu-hal 是硬件抽象层。",
            "HKEX OTP-C 持续交易时段的买卖盘受理规则：限价盘（Limit Order）按价格优先时间优先撮合，增强限价盘（Enhanced Limit Order）允许同时配对最多 10 档，特别限价盘（Special Limit Order）必须立即成交否则取消。",
        ];
        for claim in claims {
            let prompt = format!(
                "从下面这段知识正文里提取涉及的核心实体/概念（产品名、技术组件、协议名、领域术语等），返回 JSON 数组（最多 8 个）。要求：\n1. 优先返回与已有概念库对齐的实体名（用概念的正式名称，不要自造别名）。\n2. 只提取正文明确涉及的实体，不要推断未提及的。\n3. **排除通用词**：如「stage」「模板」「场景」「规则」「机制」等泛化词不是特有实体，不要提取。\n4. 返回格式：[\"实体1\", \"实体2\", ...]，无实体时返回 []。\n\n正文：\n{claim}"
            );
            let messages = vec![crate::model::ChatMessage::user(&prompt)];
            let response = chat.complete(&messages, 300).unwrap();
            eprintln!("实体提取返回: {response}");
            let parsed: Result<Vec<String>, _> = serde_json::from_str(response.trim());
            match parsed {
                Ok(entities) => {
                    assert!(entities.len() <= 8, "实体数应 ≤8");
                    assert!(
                        entities.iter().all(|e| !e.is_empty() && e.len() <= 100),
                        "实体名应非空且 ≤100 字"
                    );
                    eprintln!("提取实体（{} 个）: {:?}", entities.len(), entities);
                }
                Err(error) => panic!("LLM 返回非 JSON 数组: {error}; 原文: {response}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> MiningContext {
        MiningContext {
            candidates: vec![MiningCandidate {
                knowledge_id: "kno_a".into(),
                source_path: "a.md".into(),
                heading: "H".into(),
                text: "规则过严导致误杀，依赖人工复核".into(),
            }],
            concepts: vec!["人工复核".into(), "规则过严".into()],
        }
    }

    #[test]
    fn extracts_a_stated_causal_relation() {
        let proposals = CueExtractor.extract(&context());
        assert!(proposals
            .iter()
            .any(|p| p.predicate == "CAUSES" && p.subject == "规则过严" && p.object == "人工复核"));
    }

    #[test]
    fn a_claim_with_one_concept_yields_nothing() {
        let mut ctx = context();
        ctx.concepts = vec!["规则过严".into()];
        assert!(CueExtractor.extract(&ctx).is_empty());
    }

    #[test]
    fn extractor_id_is_stable() {
        assert_eq!(CueExtractor.id(), "cue_v1");
    }

    /// dry-run 必须与实跑一致：首次预测插入数=实跑插入数，
    /// 实跑后 dry-run 不得再把已绑定关系虚报为 inserted。
    #[test]
    fn dry_run_prediction_matches_real_mining() {
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::CanonicalPayload;
        let directory = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(directory.path()).unwrap();
        for (id, name) in [("kno_subj", "规则过严"), ("kno_obj", "人工复核")] {
            CanonicalEngine::new(&mut store)
                .publish(
                    KnowledgeId::from_value(id.to_string()).unwrap(),
                    CanonicalPayload::Concept {
                        name: name.into(),
                        aliases: vec![],
                        summary: format!("{name} 的足够长摘要内容超过二十字"),
                    },
                    None,
                    CommandControl::new("test", "publish", id),
                )
                .unwrap();
        }
        CanonicalEngine::new(&mut store)
            .publish(
                KnowledgeId::from_value("kno_a".to_string()).unwrap(),
                CanonicalPayload::Assertion(gswiki_domain::AssertionPayload {
                    form: gswiki_domain::AssertionForm::Claim,
                    claim_text: Some("规则过严导致误杀，依赖人工复核".into()),
                    relation: None,
                    valid: gswiki_domain::ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", "kno_a"),
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_imported_section(
                    knowledge_id,source_path,heading,content,content_hash,imported_at
                 ) VALUES ('kno_a','a.md','H','规则过严导致误杀，依赖人工复核','h1','2026-01-01')",
                [],
            )
            .unwrap();
        let extractors: Vec<Box<dyn RelationExtractor>> = vec![Box::new(CueExtractor)];

        let predicted = mine(&mut store, &extractors, 10, true).unwrap();
        assert!(
            predicted.inserted > 0,
            "首次 dry-run 应预测插入: {predicted:?}"
        );
        let real = mine(&mut store, &extractors, 10, false).unwrap();
        assert_eq!(
            real.inserted, predicted.inserted,
            "实跑与 dry-run 预测必须一致"
        );
        let after = mine(&mut store, &extractors, 10, true).unwrap();
        assert_eq!(after.inserted, 0, "实跑后 dry-run 不得再报插入: {after:?}");
        assert!(
            after.duplicates >= predicted.inserted,
            "已绑定关系应全部判 duplicates: {after:?}"
        );
    }
}
