use super::{
    canonical_summary, normalized_evidence, DatasetSplit, MiningContext, MiningNode,
    ModelEvaluation, PairHint, ProposalStatus, SummaryDraft, WorkshopService,
};
use crate::{
    cosine_similarity, CanonicalEngine, EngineError, EvidenceService, OrganizerService, Result,
    SearchService,
};
use gswiki_domain::{KnowledgeId, KnowledgeItem, QuerySpec};
use rusqlite::OptionalExtension;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

impl<'a> WorkshopService<'a> {
    /// Build a bounded, evidence-rich packet for an LLM. No Canonical writes occur here.
    /// Test-split nodes are hidden unless evaluation_mode is explicitly requested.
    pub fn mine(
        &mut self,
        query: &str,
        limit: u32,
        evaluation_mode: bool,
    ) -> Result<MiningContext> {
        let mut spec = QuerySpec::for_text(query, limit.clamp(1, 24));
        spec.max_depth = 1;
        let mut operation = SearchService::new(&mut *self.store).search(spec)?;
        let original_count = operation.slice.items.len();
        operation.slice.items.retain(|item| {
            evaluation_mode
                || DatasetSplit::for_value(item.knowledge_id.as_str()) != DatasetSplit::Test
        });
        let hidden = original_count - operation.slice.items.len();
        if hidden > 0 {
            operation.slice.coverage.returned = operation.slice.items.len() as u32;
            operation.slice.coverage.omitted += hidden as u64;
            operation.slice.coverage.complete = false;
            operation.slice.coverage.truncation_reason =
                Some("test split hidden to reduce evaluation leakage".into());
        }
        let diagnostics = OrganizerService::new(self.store).diagnose(20)?;
        let mut nodes = Vec::new();
        for item in &operation.slice.items {
            let evidence =
                EvidenceService::new(self.store).resolve(&item.knowledge_id, &item.revision_id)?;
            let summary_draft = if item.summary.trim().chars().count() < 8 {
                Some(self.summary_draft(&item.knowledge_id)?)
            } else {
                None
            };
            nodes.push(MiningNode {
                item: item.clone(),
                dataset_split: DatasetSplit::for_value(item.knowledge_id.as_str()),
                evidence,
                summary_draft,
            });
        }
        let pair_hints = self.pair_hints(&operation.slice.items)?;
        let evaluations = self.evaluations(evaluation_mode)?;
        Ok(MiningContext {
            operation,
            nodes,
            pair_hints,
            diagnostics,
            evaluation_mode,
            data_policy: json!({
                "pipeline": ["raw_samples", "candidate_pool", "deduplication", "quality_gate", "dataset_split", "canonical_publish", "recall_feedback", "recleaning"],
                "quality_independent_of_model_confidence": true,
                "quality_inputs": ["evidence_coverage", "independent_sources", "target_validity", "duplicate_detection"],
                "split_ratio": {"train": 0.70, "validation": 0.15, "test": 0.15},
                "leakage_guard": if evaluation_mode {
                    "test data exposed for explicit evaluation; do not tune prompts or thresholds on this response"
                } else {
                    "test-split nodes and metrics are hidden in default mining mode"
                },
                "active_learning": "pair hints near the semantic decision boundary receive higher review priority",
                "forgetting": "merge/prune preserve immutable revisions and redirect or lifecycle lineage"
            }),
            evaluations,
            proposal_contract: json!({
                "next_tools": ["knowledge_propose", "knowledge_review", "knowledge_apply"],
                "relation": {
                    "subject_id": "existing kno_ id",
                    "object_id": "existing kno_ id",
                    "predicate_id": "explicit relation predicate, not inferred by GS Wiki",
                    "rationale": "evidence-grounded explanation",
                    "confidence": "0..1; model self-confidence only, not a quality score",
                    "evidence_ids": ["existing evi_ id; at least one required"]
                },
                "cleaning": {
                    "merge": "requires exact head revision and same-meaning confirmation on apply",
                    "prune": "requires exact head revision and explicit confirmation on apply"
                },
                "summary": {
                    "knowledge_id": "existing concept or topic id",
                    "expected_revision": "current head revision",
                    "summary": "grounded 8..=500 character summary; do not add unsupported facts",
                    "rationale": "summarization and evidence choice",
                    "confidence": "0..1; model self-confidence only",
                    "evidence_ids": ["existing evi_ id; at least one required"]
                },
                "rule": "Pair hints are review candidates only. Never treat semantic similarity as a Canonical Relation."
            }),
        })
    }

    /// Generate a deterministic extractive draft without calling a model or mutating Canonical data.
    pub fn summary_draft(&mut self, knowledge_id: &KnowledgeId) -> Result<SummaryDraft> {
        let object = CanonicalEngine::new(&mut *self.store).load(knowledge_id)?;
        let revision = object.head_revision.clone().ok_or_else(|| {
            EngineError::InvalidState("summary target has no head revision".into())
        })?;
        let current_summary = canonical_summary(&object.payload).to_owned();
        let chains = EvidenceService::new(self.store).resolve(knowledge_id, &revision)?;
        let evidence_ids = chains
            .iter()
            .flat_map(|chain| {
                chain
                    .evidence
                    .iter()
                    .map(|record| record.evidence_id.clone())
            })
            .collect::<Vec<_>>();
        let evidence_text = chains
            .iter()
            .flat_map(|chain| chain.evidence.iter())
            .map(|record| record.excerpt.as_str())
            .collect::<Vec<_>>()
            .join("。");
        let source = if current_summary.trim().is_empty() {
            evidence_text
        } else if evidence_text.trim().is_empty() {
            current_summary.clone()
        } else {
            format!("{current_summary}。{evidence_text}")
        };
        let draft = extractive_summary(&source, 240);
        Ok(SummaryDraft {
            knowledge_id: knowledge_id.clone(),
            expected_revision: revision,
            current_summary,
            status: if draft.chars().count() >= 8 {
                "ready".into()
            } else {
                "insufficient_text".into()
            },
            draft,
            method: "deterministic_extractive_v1".into(),
            evidence_ids: normalized_evidence(&evidence_ids),
        })
    }

    pub fn evaluations(&self, include_test: bool) -> Result<Vec<ModelEvaluation>> {
        let mut statement = self.store.connection().prepare(
            "SELECT model,dataset_split,status,COUNT(*),
                    AVG(CAST(json_extract(validation_json,'$.quality.score') AS REAL))
             FROM canonical_workshop_proposal
             WHERE ?1 OR dataset_split<>'test'
             GROUP BY model,dataset_split,status
             ORDER BY model,dataset_split,status",
        )?;
        let rows = statement.query_map([include_test], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, f64>(4)?,
            ))
        })?;
        let mut grouped: BTreeMap<(String, String), ModelEvaluation> = BTreeMap::new();
        for row in rows {
            let (model, split, status, count, mean_quality) = row?;
            let count = count.max(0) as u64;
            let entry = grouped
                .entry((model.clone(), split.clone()))
                .or_insert_with(|| ModelEvaluation {
                    model,
                    dataset_split: DatasetSplit::from_str(&split).unwrap_or(DatasetSplit::Train),
                    total: 0,
                    proposed: 0,
                    needs_evidence: 0,
                    rejected: 0,
                    applied: 0,
                    mean_quality: 0.0,
                });
            entry.total += count;
            entry.mean_quality = if entry.total == 0 {
                0.0
            } else {
                ((entry.mean_quality * (entry.total - count) as f64) + mean_quality * count as f64)
                    / entry.total as f64
            };
            match ProposalStatus::from_str(&status)? {
                ProposalStatus::Proposed => entry.proposed += count,
                ProposalStatus::NeedsEvidence => entry.needs_evidence += count,
                ProposalStatus::Rejected => entry.rejected += count,
                ProposalStatus::Applied => entry.applied += count,
            }
        }
        Ok(grouped.into_values().collect())
    }

    fn pair_hints(&self, items: &[KnowledgeItem]) -> Result<Vec<PairHint>> {
        let tokens: BTreeMap<String, BTreeSet<String>> = items
            .iter()
            .map(|item| {
                (
                    item.knowledge_id.to_string(),
                    token_set(&format!("{} {}", item.title, item.summary)),
                )
            })
            .collect();
        let embeddings = self.embeddings(items)?;
        let mut hints = Vec::new();
        for (index, left) in items.iter().enumerate() {
            for right in items.iter().skip(index + 1) {
                if left.kind == gswiki_domain::KnowledgeKind::Assertion
                    && right.kind == gswiki_domain::KnowledgeKind::Assertion
                {
                    continue;
                }
                let shared: Vec<String> = tokens
                    .get(left.knowledge_id.as_str())
                    .into_iter()
                    .flat_map(|left_tokens| {
                        tokens
                            .get(right.knowledge_id.as_str())
                            .into_iter()
                            .flat_map(move |right_tokens| left_tokens.intersection(right_tokens))
                    })
                    .take(6)
                    .cloned()
                    .collect();
                let semantic_score = match (
                    embeddings.get(left.knowledge_id.as_str()),
                    embeddings.get(right.knowledge_id.as_str()),
                ) {
                    (Some(left), Some(right)) => Some(cosine_similarity(left, right)),
                    _ => None,
                };
                if !shared.is_empty() || semantic_score.is_some_and(|score| score >= 0.55) {
                    let (review_priority, priority_reason) = match semantic_score {
                        Some(score) => (
                            1.0 - (score - 0.55).abs().clamp(0.0, 1.0),
                            "semantic_boundary_uncertainty",
                        ),
                        None => (
                            0.5 + shared.len() as f64 * 0.05,
                            "shared_terms_without_vector_evidence",
                        ),
                    };
                    hints.push(PairHint {
                        subject_id: left.knowledge_id.clone(),
                        object_id: right.knowledge_id.clone(),
                        shared_terms: shared,
                        semantic_score,
                        review_priority,
                        priority_reason: priority_reason.into(),
                    });
                }
            }
        }
        hints.sort_by(|left, right| {
            right
                .review_priority
                .total_cmp(&left.review_priority)
                .then_with(|| {
                    right
                        .semantic_score
                        .unwrap_or(0.0)
                        .total_cmp(&left.semantic_score.unwrap_or(0.0))
                })
                .then_with(|| right.shared_terms.len().cmp(&left.shared_terms.len()))
                .then_with(|| left.subject_id.cmp(&right.subject_id))
                .then_with(|| left.object_id.cmp(&right.object_id))
        });
        hints.truncate(40);
        Ok(hints)
    }

    fn embeddings(&self, items: &[KnowledgeItem]) -> Result<BTreeMap<String, Vec<f32>>> {
        let mut result = BTreeMap::new();
        for item in items {
            let blob: Option<Vec<u8>> = self
                .store
                .connection()
                .query_row(
                    "SELECT embedding FROM canonical_search_vector WHERE knowledge_id=?1",
                    [item.knowledge_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(blob) = blob {
                if blob.len().is_multiple_of(4) {
                    result.insert(
                        item.knowledge_id.to_string(),
                        blob.chunks_exact(4)
                            .map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap_or([0; 4])))
                            .collect(),
                    );
                }
            }
        }
        Ok(result)
    }
}

fn extractive_summary(source: &str, max_chars: usize) -> String {
    let normalized = source.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut output = String::new();
    let mut sentences = 0;
    for sentence in normalized.split_inclusive(['.', '!', '?', '。', '！', '？']) {
        let sentence = sentence.trim();
        if sentence.is_empty() {
            continue;
        }
        let separator = usize::from(!output.is_empty());
        if output.chars().count() + separator + sentence.chars().count() > max_chars {
            break;
        }
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(sentence);
        sentences += 1;
        if sentences == 2 {
            break;
        }
    }
    if output.is_empty() {
        output = normalized.chars().take(max_chars).collect();
    }
    output
}

fn token_set(text: &str) -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    for word in text
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| word.len() >= 4 && word.is_ascii())
    {
        tokens.insert(word.to_lowercase());
    }
    let cjk: Vec<char> = text
        .chars()
        .filter(|character| ('\u{4e00}'..='\u{9fff}').contains(character))
        .collect();
    for pair in cjk.windows(2) {
        let value: String = pair.iter().collect();
        if ![
            "知识", "关系", "当前", "通过", "一个", "进行", "修订", "使用",
        ]
        .contains(&value.as_str())
        {
            tokens.insert(value);
        }
    }
    tokens
}
