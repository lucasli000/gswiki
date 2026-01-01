//! Budgeted, deterministic recall for local Harness clients.
//! Context text is extractive; it is not represented as model-generated synthesis.

use crate::skill::{self, SkillHit};
use crate::{
    DueMemory, MemoryService, OrganizationReport, OrganizerService, Result, SearchOutcome,
    SearchService, Store,
};
use gswiki_domain::QuerySpec;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallOutcome {
    pub search: SearchOutcome,
    /// Skills that either match the query or are referenced by a returned item.
    ///
    /// Pointers only: the body is loaded deliberately via `skill_get`, never
    /// attached to recall output.
    pub skills: Vec<SkillHit>,
    pub due_reviews: Vec<DueMemory>,
    pub organization: Option<OrganizationReport>,
    pub context_markdown: String,
    pub context_truncated: bool,
    pub context_kind: String,
}

pub fn recall(
    store: &mut Store,
    embedder: Option<&dyn crate::model::Embedder>,
    spec: QuerySpec,
    memory_limit: u32,
    include_diagnostics: bool,
    max_context_chars: u32,
) -> Result<RecallOutcome> {
    recall_scoped(
        store,
        "dsh",
        embedder,
        spec,
        memory_limit,
        include_diagnostics,
        max_context_chars,
    )
}

/// Recall with the caller's harness fixed.
///
/// Skill pointers are scoped to the harness that asked: a procedure owned by
/// another harness is not callable here, so surfacing it would be a false lead.
pub fn recall_scoped(
    store: &mut Store,
    harness: &str,
    embedder: Option<&dyn crate::model::Embedder>,
    spec: QuerySpec,
    memory_limit: u32,
    include_diagnostics: bool,
    max_context_chars: u32,
) -> Result<RecallOutcome> {
    let max_context_chars = max_context_chars.clamp(500, 20_000) as usize;
    let query_text = spec.text.clone();
    let mut service = SearchService::new(store);
    if let Some(embedder) = embedder {
        service = service.with_embedder(embedder);
    }
    let search = service.search(spec)?;
    // Skills are attached at recall time because that is when an agent is deciding
    // what to do next: a knowledge result alone says what something is, not how to
    // operate it.
    let skills = relevant_skills(store, harness, &query_text, &search, SKILL_POINTER_LIMIT)?;
    let due_reviews = MemoryService::new(&*store).due(memory_limit)?;
    let organization = if include_diagnostics {
        Some(OrganizerService::new(store).diagnose(20)?)
    } else {
        None
    };
    let (context_markdown, context_truncated) = render_context(
        &search,
        &skills,
        &due_reviews,
        organization.as_ref(),
        max_context_chars,
    );
    Ok(RecallOutcome {
        search,
        skills,
        due_reviews,
        organization,
        context_markdown,
        context_truncated,
        context_kind: "deterministic_extractive_recall".into(),
    })
}

/// How many skill pointers recall may attach. Small on purpose: a long list of
/// skills competes with the knowledge the caller actually asked for.
const SKILL_POINTER_LIMIT: usize = 3;

/// Skills worth pointing at for this recall.
///
/// Two sources, merged and de-duplicated: skills matching the query text, and
/// skills whose references resolved to one of the returned knowledge objects. The
/// second is the bridge between "what this is" and "how to operate it"; the first
/// catches cases where the knowledge slice does not include the referenced object.
fn relevant_skills(
    store: &Store,
    harness: &str,
    query: &str,
    search: &SearchOutcome,
    limit: usize,
) -> Result<Vec<SkillHit>> {
    // Only the caller's own procedures are offered: a skill from another harness
    // is not callable here, so pointing at it would be a false lead.
    let mut hits: Vec<SkillHit> =
        skill::search_filtered(store, query, limit as u32, Some(harness), None)?;
    for item in &search.slice.items {
        for hit in skill::skills_for_knowledge(store, item.knowledge_id.as_str())? {
            if hit.harness_id != harness {
                continue;
            }
            if !hits
                .iter()
                .any(|existing| existing.skill_id == hit.skill_id)
            {
                hits.push(hit);
            }
        }
    }
    // Prefer skills that are both relevant and trusted; a conflicted or stale
    // skill should not outrank a clean one matching the same query.
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit);
    Ok(hits)
}

fn render_context(
    search: &SearchOutcome,
    skills: &[SkillHit],
    due: &[DueMemory],
    organization: Option<&OrganizationReport>,
    max_chars: usize,
) -> (String, bool) {
    let mut output = String::new();
    let mut truncated = false;
    let mut push = |line: String| {
        if output.chars().count() + line.chars().count() <= max_chars {
            output.push_str(&line);
            true
        } else {
            truncated = true;
            false
        }
    };
    push(format!(
        "## 固定知识切片\n\n快照：`{}`\n\n",
        search.snapshot_id
    ));
    for item in &search.slice.items {
        let summary = clip(&item.summary, 500);
        if !push(format!(
            "- [{:?}] **{}** (`{}`)\n  {}\n",
            item.kind, item.title, item.knowledge_id, summary
        )) {
            break;
        }
    }
    if !skills.is_empty() && push("\n## 相关技能（仅指针，正文需显式加载）\n\n".into())
    {
        for skill in skills {
            if !push(format!(
                "- [{}] **{}** · 状态 {} · 路径 `{}`\n",
                skill.harness_id, skill.name, skill.state, skill.path
            )) {
                break;
            }
        }
    }
    if !due.is_empty() && push("\n## 到期复习\n\n".into()) {
        for memory in due {
            if !push(format!(
                "- {} (`{}`) · 到期 {} · 重要性 {:.2}\n",
                memory.title, memory.knowledge_id, memory.state.due_at, memory.state.importance
            )) {
                break;
            }
        }
    }
    if let Some(report) = organization {
        push(format!(
            "\n## 整理诊断\n\n- 重复标题组：{}\n- 孤立节点（本次扫描上限内）：{}\n- 当前修订缺证据（本次扫描上限内）：{}\n",
            report.duplicate_groups, report.orphan_objects, report.missing_evidence_revisions
        ));
    }
    if truncated {
        output.push_str("\n[上下文按预算截断；使用 cursor 获取后续切片。]\n");
    }
    (output, truncated)
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut result: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    result.push('…');
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::CanonicalPayload;

    #[test]
    fn recall_returns_budgeted_extractive_context() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        CanonicalEngine::new(&mut store)
            .publish(
                gswiki_domain::KnowledgeId::new(),
                CanonicalPayload::Concept {
                    name: "Recall Knowledge".into(),
                    aliases: vec![],
                    summary: "budgeted harness context".into(),
                },
                None,
                CommandControl::new("test", "publish", "recall-publish"),
            )
            .unwrap();
        let outcome = recall(
            &mut store,
            None,
            QuerySpec::for_text("Recall", 10),
            5,
            true,
            2_000,
        )
        .unwrap();
        assert!(outcome.context_markdown.contains("Recall Knowledge"));
        assert_eq!(outcome.context_kind, "deterministic_extractive_recall");
        assert!(outcome.organization.is_some());
    }
}
