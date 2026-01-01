//! Duplicate adjudication: the LLM as the administrator's proxy.
//!
//! The wiki cannot merge knowledge on similarity alone, and a human cannot read 873
//! duplicate-title groups. This is the third option: the model proposes a verdict per
//! pair, every verdict is evidence-bound, cached, and never applied automatically.
//!
//! ## Why this is built for stability rather than for reach
//!
//! - **Rule first.** A pair is only sent to the model when both sides carry evidence.
//!   A verdict without evidence is `insufficient` by rule, never by asking the model
//!   to guess.
//! - **Cached per revision.** A pair whose two revisions are unchanged is never re-sent.
//!   A new revision invalidates the verdict, so a cached "different" cannot keep
//!   suppressing a pair that has since become identical.
//! - **Fail-open.** If the provider is down, the run reports it and the pairs stay
//!   pending. Governance must not block on a third-party endpoint.
//! - **Schema-bound.** The reply is validated against `Verdict`; anything else is a
//!   rejection, not a partial write.
//!
//! ## Why it is efficient
//!
//! The instruction block is a single constant that precedes every request, with the
//! pair appended, so a provider with prefix caching reuses the instruction tokens
//! across pairs. Pairs are sent one per call on purpose: batching several adjudications
//! into one completion made the model answer the batch, not the items.

use crate::model::{Chat, ChatMessage};
use crate::{EngineError, Result, Store};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Instruction prefix. Constant per deployment so it can be cached by the provider and
/// reused across every pair in the run.
pub const JUDGE_SYSTEM: &str = "You adjudicate whether two knowledge objects from a maintained wiki state the same thing.\n\
Answer only with JSON: {\"verdict\":\"same\"|\"different\"|\"insufficient\",\"rationale\":\"<=200 chars\"}.\n\
Rules:\n\
- same: both state the same fact, even if worded differently.\n\
- different: they conflict or cover different facts.\n\
- insufficient: the quoted text does not let you decide. Prefer this over guessing.\n\
- Never use outside knowledge. Judge only the quoted text.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Same,
    Different,
    Insufficient,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Different => "different",
            Self::Insufficient => "insufficient",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct JudgeReport {
    pub pairs_seen: u64,
    pub pairs_cached: u64,
    pub pairs_without_evidence: u64,
    pub calls: u64,
    pub same: u64,
    pub different: u64,
    pub insufficient: u64,
    pub failed: u64,
    pub provider_unavailable: bool,
    pub by_process: BTreeMap<String, u64>,
}

/// One duplicate-title pair with the text on each side.
struct Pair {
    name: String,
    left_id: String,
    right_id: String,
    left_text: String,
    right_text: String,
}

fn load_pairs(store: &Store, limit: usize) -> Result<Vec<Pair>> {
    let mut statement = store.connection().prepare(
        "SELECT title,
                MIN(knowledge_id), MAX(knowledge_id),
                MIN(summary), MAX(summary)
         FROM canonical_search_document
         WHERE kind = 'assertion' AND LENGTH(TRIM(summary)) >= 40
         GROUP BY title HAVING COUNT(*) > 1
         ORDER BY COUNT(*) DESC
         LIMIT ?1",
    )?;
    let rows = statement.query_map([limit as i64], |row| {
        Ok(Pair {
            name: row.get(0)?,
            left_id: row.get(1)?,
            right_id: row.get(2)?,
            left_text: row.get(3)?,
            right_text: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Does this knowledge object carry at least one evidence row?
///
/// Evidence is linked through the claim's revision for imported sections, so the check
/// is by revision id, not by knowledge id.
fn has_evidence(store: &Store, knowledge_id: &str) -> Result<bool> {
    // Evidence is attached to an object and pinned to the revision that was current when
    // it was registered. Joining on `head_revision` silently dropped evidence after any
    // revision (a summary update made an evidenced claim look unsupported). The link
    // table carries the object id, which is the correct scope for "does this object have
    // evidence"; the revision column stays for provenance.
    let count: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_evidence_link WHERE subject_id = ?1",
        [knowledge_id],
        |row| row.get(0),
    )?;
    if count > 0 {
        return Ok(true);
    }
    // Imported sections record their own provenance; that counts as evidence too.
    let imported: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_imported_section WHERE knowledge_id = ?1",
        [knowledge_id],
        |row| row.get(0),
    )?;
    Ok(imported > 0)
}

/// Current head revision of an object, if it has one.
fn head_revision(store: &Store, knowledge_id: &str) -> Result<Option<String>> {
    let value: Option<Option<String>> = store
        .connection()
        .query_row(
            "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
            [knowledge_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.flatten())
}

fn cached_verdict(store: &Store, name: &str, left: &str, right: &str) -> Result<Option<Verdict>> {
    let left_revision = head_revision(store, left)?;
    let right_revision = head_revision(store, right)?;
    // `IS` (not `=`) so NULL revisions still match the stored NULL/empty case.
    let raw: Option<String> = store
        .connection()
        .query_row(
            "SELECT verdict FROM canonical_duplicate_verdict
             WHERE name = ?1 AND left_id = ?2 AND right_id = ?3
               AND left_revision IS ?4 AND right_revision IS ?5",
            params![name, left, right, left_revision, right_revision],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.and_then(|value| match value.as_str() {
        "same" => Some(Verdict::Same),
        "different" => Some(Verdict::Different),
        "insufficient" => Some(Verdict::Insufficient),
        _ => None,
    }))
}

fn store_verdict(
    store: &Store,
    name: &str,
    left: &str,
    right: &str,
    verdict: Verdict,
    rationale: &str,
    model: &str,
) -> Result<()> {
    store.connection().execute(
        "INSERT OR REPLACE INTO canonical_duplicate_verdict(
            name, left_id, right_id, verdict, rationale, model, decided_at,
            left_revision, right_revision
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            name,
            left,
            right,
            verdict.as_str(),
            rationale,
            model,
            chrono::Utc::now().to_rfc3339(),
            head_revision(store, left)?,
            head_revision(store, right)?
        ],
    )?;
    Ok(())
}

fn parse_verdict(raw: &str) -> Option<(Verdict, String)> {
    let cleaned = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    let value: serde_json::Value = serde_json::from_str(cleaned).ok()?;
    let verdict = match value.get("verdict")?.as_str()? {
        "same" => Verdict::Same,
        "different" => Verdict::Different,
        "insufficient" => Verdict::Insufficient,
        _ => return None,
    };
    let rationale = value
        .get("rationale")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect();
    Some((verdict, rationale))
}

/// Adjudicate duplicate-title pairs. Proposals only: nothing is merged here.
pub fn judge_duplicates(
    store: &mut Store,
    chat: Option<&dyn Chat>,
    limit: usize,
    dry_run: bool,
) -> Result<JudgeReport> {
    let pairs = load_pairs(store, limit)?;
    let mut report = JudgeReport {
        pairs_seen: pairs.len() as u64,
        ..Default::default()
    };
    if pairs.is_empty() {
        return Err(EngineError::InvalidData(
            "no duplicate-title pairs to adjudicate".into(),
        ));
    }
    let Some(chat) = chat else {
        report.provider_unavailable = true;
        return Ok(report);
    };

    for pair in pairs {
        if cached_verdict(store, &pair.name, &pair.left_id, &pair.right_id)?.is_some() {
            report.pairs_cached += 1;
            continue;
        }
        // Rule first: no evidence on either side means no verdict, without a call.
        if !has_evidence(store, &pair.left_id)? || !has_evidence(store, &pair.right_id)? {
            report.pairs_without_evidence += 1;
            if !dry_run {
                store_verdict(
                    store,
                    &pair.name,
                    &pair.left_id,
                    &pair.right_id,
                    Verdict::Insufficient,
                    "one side has no evidence",
                    "rule",
                )?;
            }
            continue;
        }
        if dry_run {
            report.calls += 1;
            continue;
        }
        // Instruction prefix stays constant so a provider with prefix caching reuses it.
        let prompt = format!(
            "{JUDGE_SYSTEM}\n\nPair title: {}\nLEFT:\n{}\nRIGHT:\n{}",
            pair.name, pair.left_text, pair.right_text
        );
        report.calls += 1;
        let reply = match chat.complete(&[ChatMessage::user(prompt)], 400) {
            Ok(reply) => reply,
            Err(error) => {
                eprintln!("judge chat.complete failed: {error}");
                report.failed += 1;
                // Fail open: the pair stays pending rather than becoming a false verdict.
                continue;
            }
        };
        let Some((verdict, rationale)) = parse_verdict(&reply) else {
            report.failed += 1;
            continue;
        };
        match verdict {
            Verdict::Same => report.same += 1,
            Verdict::Different => report.different += 1,
            Verdict::Insufficient => report.insufficient += 1,
        }
        *report.by_process.entry(pair.name.clone()).or_default() += 1;
        store_verdict(
            store,
            &pair.name,
            &pair.left_id,
            &pair.right_id,
            verdict,
            &rationale,
            chat.model(),
        )?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl, Store};
    use gswiki_domain::{CanonicalPayload, KnowledgeId};

    fn publish(store: &mut Store, id: &KnowledgeId, name: &str, summary: &str, key: &str) {
        CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: summary.into(),
                },
                None,
                CommandControl::new("judge-test", "publish", key),
            )
            .unwrap();
    }

    #[test]
    fn a_new_revision_invalidates_a_cached_verdict() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let left = KnowledgeId::new();
        let right = KnowledgeId::new();
        publish(
            &mut store,
            &left,
            "Same Title",
            "first body long enough",
            "judge-1",
        );
        publish(
            &mut store,
            &right,
            "Same Title",
            "second body long enough",
            "judge-2",
        );
        store_verdict(
            &store,
            "Same Title",
            left.as_str(),
            right.as_str(),
            Verdict::Different,
            "ruled",
            "test",
        )
        .unwrap();
        assert_eq!(
            cached_verdict(&store, "Same Title", left.as_str(), right.as_str()).unwrap(),
            Some(Verdict::Different)
        );
        // Publishing a new revision on either side makes the old judgement stale: the
        // cached "different" must no longer suppress the pair.
        let head: String = store
            .connection()
            .query_row(
                "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [left.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let revision = gswiki_domain::RevisionId::from_value(head).unwrap();
        CanonicalEngine::new(&mut store)
            .publish(
                left.clone(),
                CanonicalPayload::Concept {
                    name: "Same Title".into(),
                    aliases: vec![],
                    summary: "changed body that is long enough".into(),
                },
                Some(revision),
                CommandControl::new("judge-test", "update", "judge-3"),
            )
            .unwrap();
        assert_eq!(
            cached_verdict(&store, "Same Title", left.as_str(), right.as_str()).unwrap(),
            None
        );
    }

    #[test]
    fn evidence_on_an_older_revision_still_counts_for_the_object() {
        use crate::{EvidenceService, RegisterEvidenceInput};
        use gswiki_domain::{EvidenceId, SourceId, SourceRevisionId};
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let id = KnowledgeId::new();
        let receipt = CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "Evidenced Concept".into(),
                    aliases: vec![],
                    summary: "a claim that carries evidence".into(),
                },
                None,
                CommandControl::new("judge-test", "publish", "evidence-1"),
            )
            .unwrap();
        let first_revision = receipt.head_revisions[0].revision_id.clone();
        let evidence = EvidenceId::new();
        let source = SourceId::new();
        let source_revision = SourceRevisionId::new();
        let service = EvidenceService::new(&store);
        service
            .register_source(&source, "test", "judge-evidence-source")
            .unwrap();
        service
            .register_source_revision(
                &source_revision,
                &source,
                Some("1"),
                "hash",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        service
            .register_evidence(&RegisterEvidenceInput {
                evidence_id: &evidence,
                source_revision_id: &source_revision,
                locator: "paragraph 1",
                excerpt: "the source supports this claim",
                content_hash: "excerpt-hash",
                subject_id: &id,
                subject_revision: &first_revision,
                effect: "supports",
            })
            .unwrap();
        assert!(has_evidence(&store, id.as_str()).unwrap());
        // A later revision (e.g. an accepted summary proposal) must not erase the evidence.
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "Evidenced Concept".into(),
                    aliases: vec![],
                    summary: "an updated summary".into(),
                },
                Some(first_revision),
                CommandControl::new("judge-test", "update", "evidence-2"),
            )
            .unwrap();
        assert!(
            has_evidence(&store, id.as_str()).unwrap(),
            "evidence attached to an older revision still belongs to the object"
        );
    }

    #[test]
    fn parses_a_bare_json_verdict() {
        let parsed = parse_verdict(r#"{"verdict":"same","rationale":"identical"}"#);
        assert_eq!(parsed.map(|(verdict, _)| verdict), Some(Verdict::Same));
    }

    #[test]
    fn parses_a_fenced_json_verdict() {
        let parsed =
            parse_verdict("```json\n{\"verdict\":\"different\",\"rationale\":\"conflict\"}\n```");
        assert_eq!(parsed.map(|(verdict, _)| verdict), Some(Verdict::Different));
    }

    #[test]
    fn rejects_an_unknown_verdict() {
        assert!(parse_verdict(r#"{"verdict":"maybe"}"#).is_none());
        assert!(parse_verdict("not json").is_none());
    }
}
