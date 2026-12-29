//! M5b knowledge-gap inquiry queue and evidence-verified curiosity runner.
//! Public signatures FIXED by lead for parallel implementation. Never publish an answer without verifiable source evidence.
use crate::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InquiryRow {
    pub query_hash: String,
    pub query_text: String,
    pub hit_count: i64,
    pub priority: f64,
    pub status: String,
    pub result_knowledge_id: Option<String>,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub updated_at: String,
}

#[allow(unused_variables)]
pub fn record_gap_query(conn: &rusqlite::Connection, query: &str, source: &str) -> Result<bool> {
    let trimmed = query.trim();
    let char_count = trimmed.chars().count();
    if !(2..=500).contains(&char_count) {
        return Ok(false);
    }
    // Priority starts at 1.0 for all sources and grows with corroborating hit_count.
    let _ = source;
    let hash = query_hash_for(trimmed);
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO inquiry_queue(
            query_hash, query_text, hit_count, priority, status,
            result_knowledge_id, attempts, last_error, created_at, updated_at
         ) VALUES (?1, ?2, 1, 1.0, 'open', NULL, 0, NULL, ?3, ?3)
         ON CONFLICT(query_hash) DO UPDATE SET
            query_text = excluded.query_text,
            hit_count = inquiry_queue.hit_count + 1,
            priority = 1.0 + (inquiry_queue.hit_count + 1) * 0.5,
            status = CASE
                WHEN inquiry_queue.status IN ('unresolved_no_source', 'resolved') THEN 'open'
                ELSE inquiry_queue.status
            END,
            last_error = CASE
                WHEN inquiry_queue.status IN ('unresolved_no_source', 'resolved') THEN NULL
                ELSE inquiry_queue.last_error
            END,
            updated_at = excluded.updated_at",
        rusqlite::params![hash, trimmed, now],
    )?;
    Ok(true)
}

#[allow(unused_variables)]
pub fn list_inquiries(
    conn: &rusqlite::Connection,
    limit: usize,
    status_filter: Option<&str>,
) -> Result<Vec<InquiryRow>> {
    const COLS: &str =
        "query_hash, query_text, hit_count, priority, status, result_knowledge_id, attempts, last_error, updated_at";
    let limit_i64 = limit.clamp(1, 500) as i64;
    let filter = status_filter.map(str::trim).filter(|s| !s.is_empty());

    let mut out = Vec::new();
    match filter {
        Some(status) => {
            let sql = format!(
                "SELECT {COLS} FROM inquiry_queue WHERE status = ?1
                 ORDER BY priority DESC, hit_count DESC, updated_at DESC LIMIT ?2"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params![status, limit_i64], map_inquiry_row)?;
            for row in rows {
                out.push(row?);
            }
        }
        None => {
            let sql = format!(
                "SELECT {COLS} FROM inquiry_queue
                 ORDER BY priority DESC, hit_count DESC, updated_at DESC LIMIT ?1"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params![limit_i64], map_inquiry_row)?;
            for row in rows {
                out.push(row?);
            }
        }
    }
    Ok(out)
}

#[allow(unused_variables)]
pub fn enqueue_manual_inquiry(store: &crate::Store, query: &str) -> Result<InquiryRow> {
    if !record_gap_query(store.connection(), query, "manual")? {
        return Err(crate::EngineError::InvalidData(
            "inquiry query must be between 2 and 500 characters after trim".into(),
        ));
    }
    let hash = query_hash_for(query.trim());
    let row = query_inquiry_by_hash(store.connection(), &hash)?;
    row.ok_or_else(|| {
        crate::EngineError::NotFound(format!("inquiry row for hash {hash} missing after upsert"))
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuriosityOptions {
    pub max_items: usize,
    pub max_llm_calls: u32,
}
impl Default for CuriosityOptions {
    fn default() -> Self {
        Self {
            max_items: 3,
            max_llm_calls: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuriosityReport {
    pub examined: usize,
    pub resolved: usize,
    pub unresolved: usize,
    pub evidence_rejected: usize,
}

#[allow(unused_variables)]
pub fn run_curiosity_cycle(
    root: &Path,
    chat: Arc<dyn crate::model::Chat>,
    opts: &CuriosityOptions,
) -> Result<CuriosityReport> {
    use rusqlite::params;

    let mut store = crate::Store::open(root)?;
    let item_limit = opts.max_items.min(20) as i64;

    // Fetch a bounded batch of open, retryable inquiries ordered by priority.
    let items: Vec<(String, String)> = {
        let mut stmt = store.connection().prepare(
            "SELECT query_hash, query_text FROM inquiry_queue
             WHERE status = 'open' AND attempts < 3
             ORDER BY priority DESC, hit_count DESC, updated_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![item_limit], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };

    let mut report = CuriosityReport {
        examined: items.len(),
        resolved: 0,
        unresolved: 0,
        evidence_rejected: 0,
    };
    let mut llm_calls: u32 = 0;

    for (query_hash, query_text) in items {
        // Short write 1: claim the item for research and increment attempts.
        store.connection().execute(
            "UPDATE inquiry_queue
             SET attempts = attempts + 1, status = 'researching', updated_at = ?2
             WHERE query_hash = ?1",
            params![query_hash, chrono::Utc::now().to_rfc3339()],
        )?;

        // Only real, non-superseded corpus evidence can ground an answer.
        let candidates = find_candidate_evidence(store.connection(), &query_text)?;
        if candidates.is_empty() {
            mark_inquiry_unresolved(
                &store,
                &query_hash,
                "unresolved_no_source",
                "no corpus evidence found",
            )?;
            report.unresolved += 1;
            continue;
        }

        // Enforce LLM call budget without counting no-corpus items above.
        if llm_calls >= opts.max_llm_calls {
            store.connection().execute(
                "UPDATE inquiry_queue
                 SET status = 'open', last_error = ?2, updated_at = ?3
                 WHERE query_hash = ?1",
                params![
                    query_hash,
                    "llm call budget exhausted for this cycle",
                    chrono::Utc::now().to_rfc3339()
                ],
            )?;
            break;
        }

        // Build prompt (<= 6000 bytes) and call model strictly outside any transaction.
        let prompt = build_inquiry_prompt(&query_text, &candidates);
        llm_calls += 1;
        let completion = chat.complete(&[crate::model::ChatMessage::user(prompt)], 800);

        let raw = match completion {
            Ok(text) => text,
            Err(err) => {
                // Transient/model failure: keep item retryable ('open') and continue cycle.
                let msg = truncate_chars(&format!("llm call failed: {err}"), 300);
                store.connection().execute(
                    "UPDATE inquiry_queue
                     SET status = 'open', last_error = ?2, updated_at = ?3
                     WHERE query_hash = ?1",
                    params![query_hash, msg, chrono::Utc::now().to_rfc3339()],
                )?;
                continue;
            }
        };

        // Strict anti-hallucination gate before any canonical write.
        let verified = match validate_inquiry_answer(&raw, &candidates) {
            Ok(answer) => answer,
            Err(reason) => {
                mark_inquiry_unresolved(&store, &query_hash, "unresolved_no_source", &reason)?;
                report.unresolved += 1;
                report.evidence_rejected += 1;
                continue;
            }
        };

        // Publish verified claim as a new ModelDerivedReviewed assertion (no transaction held by caller).
        match publish_verified_inquiry(&mut store, &verified, &query_hash) {
            Ok(new_knowledge_id) => {
                store.connection().execute(
                    "UPDATE inquiry_queue
                     SET status = 'resolved', result_knowledge_id = ?2, last_error = NULL, updated_at = ?3
                     WHERE query_hash = ?1",
                    params![
                        query_hash,
                        new_knowledge_id,
                        chrono::Utc::now().to_rfc3339()
                    ],
                )?;
                report.resolved += 1;
            }
            Err(err) => {
                // Unexpected publish/DB failure: restore to 'open' rather than leaving 'researching' stuck.
                let msg = truncate_chars(&format!("publish failed: {err}"), 300);
                store.connection().execute(
                    "UPDATE inquiry_queue
                     SET status = 'open', last_error = ?2, updated_at = ?3
                     WHERE query_hash = ?1",
                    params![query_hash, msg, chrono::Utc::now().to_rfc3339()],
                )?;
            }
        }
    }

    Ok(report)
}

use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

struct VerifiedAnswer {
    summary: String,
    evidence_ids: Vec<String>,
}

fn normalize_query_text(trimmed: &str) -> String {
    trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn query_hash_for(trimmed: &str) -> String {
    use sha2::{Digest, Sha256};
    let normalized = normalize_query_text(trimmed);
    hex::encode(Sha256::digest(normalized.as_bytes()))
}

fn map_inquiry_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InquiryRow> {
    Ok(InquiryRow {
        query_hash: row.get(0)?,
        query_text: row.get(1)?,
        hit_count: row.get(2)?,
        priority: row.get(3)?,
        status: row.get(4)?,
        result_knowledge_id: row.get(5)?,
        attempts: row.get(6)?,
        last_error: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn query_inquiry_by_hash(conn: &Connection, hash: &str) -> Result<Option<InquiryRow>> {
    let mut stmt = conn.prepare(
        "SELECT query_hash, query_text, hit_count, priority, status, result_knowledge_id, attempts, last_error, updated_at
         FROM inquiry_queue WHERE query_hash = ?1",
    )?;
    let mut rows = stmt.query_map(rusqlite::params![hash], map_inquiry_row)?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

fn mark_inquiry_unresolved(
    store: &crate::Store,
    query_hash: &str,
    status: &str,
    reason: &str,
) -> Result<()> {
    let msg = truncate_chars(reason, 300);
    store.connection().execute(
        "UPDATE inquiry_queue
         SET status = ?2, last_error = ?3, result_knowledge_id = NULL, updated_at = ?4
         WHERE query_hash = ?1",
        rusqlite::params![query_hash, status, msg, chrono::Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

fn extract_query_keywords(query: &str) -> Vec<String> {
    enum RunKind {
        Word,
        Cjk,
    }
    let mut runs: Vec<(RunKind, String)> = Vec::new();
    for ch in query.chars() {
        let kind = if ch.is_ascii_alphanumeric() {
            Some(RunKind::Word)
        } else if ch.is_alphanumeric() {
            Some(RunKind::Cjk)
        } else {
            None
        };
        match kind {
            Some(RunKind::Word) => match runs.last_mut() {
                Some((RunKind::Word, buf)) => buf.push(ch),
                _ => runs.push((RunKind::Word, ch.to_string())),
            },
            Some(RunKind::Cjk) => match runs.last_mut() {
                Some((RunKind::Cjk, buf)) => buf.push(ch),
                _ => runs.push((RunKind::Cjk, ch.to_string())),
            },
            None => {}
        }
    }

    let mut keywords: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_kw = |kw: String| {
        if kw.chars().count() >= 2 && seen.insert(kw.clone()) {
            keywords.push(kw);
        }
    };

    for (kind, run) in runs {
        match kind {
            RunKind::Word => {
                let lowered = run.to_lowercase();
                if lowered.chars().count() >= 2 {
                    push_kw(lowered);
                }
            }
            RunKind::Cjk => {
                let chars: Vec<char> = run.chars().collect();
                if (2..=4).contains(&chars.len()) {
                    push_kw(chars.iter().collect());
                }
                if chars.len() >= 2 {
                    for pair in chars.windows(2) {
                        push_kw(pair.iter().collect());
                    }
                }
            }
        }
    }
    keywords
}

fn find_candidate_evidence(conn: &Connection, query: &str) -> Result<Vec<(String, String)>> {
    let keywords = extract_query_keywords(query);
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for kw in keywords.iter().take(4) {
        let mut stmt = conn.prepare(
            "SELECT evidence_id, excerpt FROM canonical_evidence
             WHERE superseded_by IS NULL AND excerpt LIKE ?1
             ORDER BY rowid DESC LIMIT 4",
        )?;
        let pattern = format!("%{kw}%");
        let rows = stmt.query_map(rusqlite::params![pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (evidence_id, excerpt) = row?;
            if seen.insert(evidence_id.clone()) {
                out.push((evidence_id, excerpt.chars().take(800).collect()));
            }
            if out.len() >= 4 {
                break;
            }
        }
        if out.len() >= 4 {
            break;
        }
    }
    Ok(out)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn truncate_for_prompt(text: &str, max_chars: usize, max_bytes: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if out.chars().count() >= max_chars || out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}

fn build_inquiry_prompt(query_text: &str, candidates: &[(String, String)]) -> String {
    const MAX_PROMPT_BYTES: usize = 6000;
    let q_display = truncate_for_prompt(query_text, 200, 600);
    let header = "你是严谨的知识库求知助手。只能依据下面给出的编号证据回答，禁止使用外部知识。\n证据候选：\n";
    let footer = format!(
        "\n问题：{q_display}\n\
         要求：\n\
         1. 只依据上述给定证据回答，证据不足时 answer_supported 设为 false。\n\
         2. 只输出严格 JSON，不要 markdown 代码块或额外文字：\
         {{\"answer_supported\": true, \"summary\": \"...\", \"supporting_evidence_ids\": [\"evi_...\"]}}\n\
         3. summary 中不要写 evidence_id，不要引入证据之外的任何数字。\n"
    );
    let lines_budget = MAX_PROMPT_BYTES
        .saturating_sub(header.len() + footer.len())
        .max(400);
    let per_line_bytes = (lines_budget / candidates.len().max(1)).clamp(64, 1400);

    let mut lines = String::new();
    for (idx, (eid, excerpt)) in candidates.iter().enumerate() {
        let avail_for_excerpt = per_line_bytes.saturating_sub(eid.len() + 16).max(32);
        let ex = truncate_for_prompt(excerpt, 800, avail_for_excerpt);
        lines.push_str(&format!("{}. [{}] {}\n", idx + 1, eid, ex));
    }

    let mut prompt = format!("{header}{lines}{footer}");
    if prompt.len() > MAX_PROMPT_BYTES {
        // Defensive guard; budgets above already keep prompt within MAX_PROMPT_BYTES.
        let mut end = MAX_PROMPT_BYTES;
        while end > 0 && !prompt.is_char_boundary(end) {
            end -= 1;
        }
        prompt.truncate(end);
    }
    prompt
}

fn extract_json_object(raw: &str) -> Option<serde_json::Value> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if start > end {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&raw[start..=end]).ok()?;
    if value.is_object() {
        Some(value)
    } else {
        None
    }
}

fn validate_inquiry_answer(
    raw: &str,
    candidates: &[(String, String)],
) -> std::result::Result<VerifiedAnswer, String> {
    let value =
        extract_json_object(raw).ok_or_else(|| "model output is not valid JSON".to_owned())?;
    if value
        .get("answer_supported")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return Err("answer_supported is not true".to_owned());
    }
    let summary_raw = value
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "summary is missing or not a string".to_owned())?;
    let summary = summary_raw.trim();
    if summary.is_empty() {
        return Err("summary is empty".to_owned());
    }
    if summary.chars().count() > 2000 {
        return Err("summary exceeds 2000 characters".to_owned());
    }

    let ids_array = value
        .get("supporting_evidence_ids")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "supporting_evidence_ids is missing or not an array".to_owned())?;
    if ids_array.is_empty() {
        return Err("supporting_evidence_ids is empty".to_owned());
    }

    let candidate_map: HashMap<&str, &str> = candidates
        .iter()
        .map(|(id, ex)| (id.as_str(), ex.as_str()))
        .collect();
    let mut cited_ids: Vec<String> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    for item in ids_array {
        let id = item
            .as_str()
            .ok_or_else(|| "supporting_evidence_ids contains non-string item".to_owned())?;
        if !candidate_map.contains_key(id) {
            return Err(format!("supporting_evidence_ids has unknown id: {id}"));
        }
        if seen_ids.insert(id.to_owned()) {
            cited_ids.push(id.to_owned());
        }
    }

    let cited_text = cited_ids
        .iter()
        .filter_map(|id| candidate_map.get(id.as_str()).copied())
        .collect::<Vec<_>>()
        .join("\n");
    let cited_numbers: HashSet<String> = crate::learning::extract_normalized_numbers(&cited_text)
        .into_iter()
        .collect();
    for num in crate::learning::extract_normalized_numbers(summary) {
        if !cited_numbers.contains(&num) {
            return Err(format!("summary number {num} not found in cited evidence"));
        }
    }

    Ok(VerifiedAnswer {
        summary: summary.to_owned(),
        evidence_ids: cited_ids,
    })
}

fn publish_verified_inquiry(
    store: &mut crate::Store,
    answer: &VerifiedAnswer,
    query_hash: &str,
) -> Result<String> {
    use crate::canonical::{CanonicalEngine, CommandControl};
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, OriginTrust, ValidInterval,
    };
    use rusqlite::params;

    let payload = CanonicalPayload::Assertion(AssertionPayload {
        form: AssertionForm::Claim,
        claim_text: Some(answer.summary.clone()),
        relation: None,
        valid: ValidInterval::unknown(),
    });
    payload
        .validate()
        .map_err(crate::EngineError::InvalidData)?;

    let knowledge_id = KnowledgeId::new();
    let idempotency_key = format!("curiosity-{}-{}", query_hash, knowledge_id.as_str());
    let receipt = {
        let mut engine = CanonicalEngine::new(store);
        engine.publish_with_trust(
            knowledge_id.clone(),
            payload,
            None,
            CommandControl::new(
                "curiosity-engine",
                "answer knowledge gap from verified corpus evidence",
                &idempotency_key,
            ),
            OriginTrust::ModelDerivedReviewed,
        )?
    };
    let head_revision = receipt
        .head_revisions
        .first()
        .map(|r| r.revision_id.as_str().to_owned())
        .ok_or_else(|| {
            crate::EngineError::InvalidState("publish receipt missing head revision".into())
        })?;

    {
        let tx = store.connection().unchecked_transaction()?;
        for evidence_id in &answer.evidence_ids {
            tx.execute(
                "INSERT OR IGNORE INTO canonical_evidence_link(evidence_id, subject_id, subject_revision, effect)
                 VALUES (?1, ?2, ?3, 'supports')",
                params![evidence_id, knowledge_id.as_str(), head_revision],
            )?;
        }
        crate::retrieval::advance_retrieval_generation(&tx)?;
        tx.commit()?;
    }
    crate::store::note_write();
    crate::integrity::rebuild(store)?;

    Ok(knowledge_id.as_str().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct MockChat {
        replies: Mutex<std::collections::VecDeque<std::result::Result<String, String>>>,
        calls: AtomicUsize,
    }

    impl MockChat {
        fn single(text: &str) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(std::collections::VecDeque::from([Ok(text.to_owned())])),
                calls: AtomicUsize::new(0),
            })
        }

        fn failing(message: &str) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(std::collections::VecDeque::from([Err(message.to_owned())])),
                calls: AtomicUsize::new(0),
            })
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl crate::model::Chat for MockChat {
        fn complete(
            &self,
            _messages: &[crate::model::ChatMessage],
            _max_tokens: u32,
        ) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut queue = self
                .replies
                .lock()
                .map_err(|_| crate::EngineError::InvalidState("mock chat mutex poisoned".into()))?;
            let next = if queue.len() > 1 {
                queue.pop_front()
            } else {
                queue.front().map(|item| match item {
                    Ok(s) => Ok(s.clone()),
                    Err(e) => Err(e.clone()),
                })
            };
            match next.unwrap_or_else(|| Ok("{}".into())) {
                Ok(text) => Ok(text),
                Err(err) => Err(crate::EngineError::InvalidState(err)),
            }
        }

        fn model(&self) -> &str {
            "mock-curiosity"
        }
    }

    fn seed_corpus_evidence(store: &Store, source_key: &str, excerpt: &str) -> String {
        use sha2::{Digest, Sha256};
        let now = chrono::Utc::now().to_rfc3339();
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let source_id = format!("src_{source_key}_{suffix}");
        let source_revision_id = format!("srev_{suffix}");
        let evidence_id = format!("evi_{suffix}");
        let content_hash = hex::encode(Sha256::digest(excerpt.as_bytes()));
        store
            .connection()
            .execute(
                "INSERT INTO canonical_source(source_id, connector, external_id, created_at)
                 VALUES (?1, 'test_connector', ?2, ?3)",
                rusqlite::params![source_id, format!("{source_key}-{suffix}"), now],
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_source_revision(source_revision_id, source_id, external_version, content_hash, observed_at)
                 VALUES (?1, ?2, NULL, ?3, ?4)",
                rusqlite::params![source_revision_id, source_id, content_hash, now],
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_evidence(evidence_id, source_revision_id, locator, excerpt, content_hash, superseded_by)
                 VALUES (?1, ?2, 'doc#1', ?3, ?4, NULL)",
                rusqlite::params![evidence_id, source_revision_id, excerpt, content_hash],
            )
            .unwrap();
        evidence_id
    }

    fn queue_row(store: &Store, query: &str) -> InquiryRow {
        query_inquiry_by_hash(store.connection(), &query_hash_for(query.trim()))
            .unwrap()
            .expect("inquiry row exists")
    }

    fn assertion_count_with_text(store: &Store, needle: &str) -> i64 {
        store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.kind = 'assertion'
                   AND COALESCE(json_extract(kr.payload_json, '$.value.claim_text'), '') LIKE ?1",
                rusqlite::params![format!("%{needle}%")],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn inquiry_upsert_idempotent_limits_and_status_filter() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let conn = store.connection();

        assert!(record_gap_query(conn, "系统阈值", "manual").unwrap());
        let first = enqueue_manual_inquiry(&store, "  系统阈值  ").unwrap();
        assert_eq!(first.status, "open");
        assert_eq!(first.hit_count, 2);
        assert_eq!(first.attempts, 0);
        assert!(first.priority > 1.0);

        let second = record_gap_query(conn, "系统阈值", "api").unwrap();
        assert!(second);
        let after_third = query_inquiry_by_hash(conn, &first.query_hash)
            .unwrap()
            .unwrap();
        assert_eq!(after_third.hit_count, 3);
        let total_rows_for_query: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM inquiry_queue WHERE query_hash = ?1",
                rusqlite::params![first.query_hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(total_rows_for_query, 1, "same query must stay one row");

        // Bounds: trim char count <2 or >500 rejected.
        assert!(!record_gap_query(conn, "", "manual").unwrap());
        assert!(!record_gap_query(conn, "   ", "manual").unwrap());
        assert!(!record_gap_query(conn, "x", "manual").unwrap());
        assert!(!record_gap_query(conn, &"长".repeat(501), "manual").unwrap());
        assert!(record_gap_query(conn, &"长".repeat(500), "manual").unwrap());
        assert!(enqueue_manual_inquiry(&store, "x").is_err());

        // Status filter + reopen from unresolved/resolved.
        conn.execute(
            "UPDATE inquiry_queue SET status = 'unresolved_no_source', last_error = 'old error' WHERE query_hash = ?1",
            rusqlite::params![first.query_hash],
        )
        .unwrap();
        let unresolved_only = list_inquiries(conn, 50, Some("unresolved_no_source")).unwrap();
        assert_eq!(unresolved_only.len(), 1);
        assert_eq!(unresolved_only[0].query_hash, first.query_hash);
        assert!(list_inquiries(conn, 50, Some("resolved"))
            .unwrap()
            .is_empty());

        record_gap_query(conn, "系统阈值", "manual").unwrap();
        let reopened = queue_row(&store, "系统阈值");
        assert_eq!(reopened.status, "open");
        assert_eq!(reopened.last_error, None);

        // resolved status reopens to open on repeat query; list ordering respects priority DESC.
        conn.execute(
            "UPDATE inquiry_queue SET status = 'resolved' WHERE query_hash = ?1",
            rusqlite::params![first.query_hash],
        )
        .unwrap();
        assert_eq!(list_inquiries(conn, 50, Some("resolved")).unwrap().len(), 1);
        record_gap_query(conn, "系统阈值", "manual").unwrap();
        assert_eq!(queue_row(&store, "系统阈值").status, "open");

        // Empty filter behaves as no filter; limit clamps to [1, 500].
        let all_empty_filter = list_inquiries(conn, 10, Some("")).unwrap();
        assert_eq!(all_empty_filter, list_inquiries(conn, 10, None).unwrap());
        let clamped = list_inquiries(conn, 0, None).unwrap();
        assert_eq!(clamped.len(), 1);
        for pair in list_inquiries(conn, 100, None).unwrap().windows(2) {
            assert!(pair[0].priority >= pair[1].priority);
        }
    }

    #[test]
    fn curiosity_rejects_summary_with_unseen_number_999() {
        let dir = tempfile::tempdir().unwrap();
        let evidence_id = {
            let store = Store::open(dir.path()).unwrap();
            let eid = seed_corpus_evidence(&store, "cfg", "系统阈值为 42，窗口为 10 秒");
            assert!(record_gap_query(store.connection(), "系统阈值是多少", "manual").unwrap());
            eid
        };

        let model_reply = serde_json::json!({
            "answer_supported": true,
            "summary": "系统阈值为 999",
            "supporting_evidence_ids": [evidence_id],
        })
        .to_string();
        let chat = MockChat::single(&model_reply);
        let report = run_curiosity_cycle(
            dir.path(),
            chat.clone(),
            &CuriosityOptions {
                max_items: 5,
                max_llm_calls: 5,
            },
        )
        .unwrap();

        assert_eq!(report.examined, 1);
        assert_eq!(report.resolved, 0);
        assert_eq!(report.unresolved, 1);
        assert_eq!(report.evidence_rejected, 1);
        assert_eq!(chat.call_count(), 1);

        let store = Store::open(dir.path()).unwrap();
        let row = queue_row(&store, "系统阈值是多少");
        assert_eq!(row.status, "unresolved_no_source");
        assert_eq!(row.result_knowledge_id, None);
        assert!(row.last_error.is_some());
        assert_eq!(assertion_count_with_text(&store, "999"), 0);
        let total_assertions: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object WHERE kind = 'assertion'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            total_assertions, 0,
            "no card may be published on failed check"
        );
    }

    #[test]
    fn curiosity_publishes_verified_answer_and_links_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let evidence_id = {
            let store = Store::open(dir.path()).unwrap();
            let eid = seed_corpus_evidence(&store, "cfg_ok", "系统阈值为 42，窗口为 10 秒");
            enqueue_manual_inquiry(&store, "系统阈值").unwrap();
            eid
        };

        let model_reply = format!(
            "Answer:\n{{\"answer_supported\":true,\"summary\":\"系统阈值为 42\",\"supporting_evidence_ids\":[\"{evidence_id}\"]}}"
        );
        let chat = MockChat::single(&model_reply);
        let report = run_curiosity_cycle(dir.path(), chat, &CuriosityOptions::default()).unwrap();

        assert_eq!(report.examined, 1);
        assert_eq!(report.resolved, 1);
        assert_eq!(report.unresolved, 0);
        assert_eq!(report.evidence_rejected, 0);

        let store = Store::open(dir.path()).unwrap();
        let row = queue_row(&store, "系统阈值");
        assert_eq!(row.status, "resolved");
        assert!(row.last_error.is_none());
        let kid = row
            .result_knowledge_id
            .clone()
            .expect("resolved has result_knowledge_id");

        let (trust, claim_text): (String, String) = store
            .connection()
            .query_row(
                "SELECT kr.origin_trust, json_extract(kr.payload_json, '$.value.claim_text')
                 FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.knowledge_id = ?1 AND ko.head_revision IS NOT NULL",
                rusqlite::params![kid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(trust, "model_derived_reviewed");
        assert_eq!(claim_text, "系统阈值为 42");

        let link_count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_evidence_link
                 WHERE evidence_id = ?1 AND subject_id = ?2 AND effect = 'supports'",
                rusqlite::params![evidence_id, kid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(link_count, 1);

        let evidence_count: i64 = store
            .connection()
            .query_row(
                "SELECT evidence_count FROM canonical_claim_state WHERE knowledge_id = ?1",
                rusqlite::params![kid],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            evidence_count >= 1,
            "integrity evidence_count = {evidence_count}"
        );

        let summary = crate::learning::summary_for_workbench(store.connection()).unwrap();
        assert_eq!(summary["single_source"], serde_json::json!(1));
        assert_eq!(summary["evidence_links_total"], serde_json::json!(1));
    }

    #[test]
    fn curiosity_rejects_forged_evidence_id_and_survives_llm_error() {
        // Part A: forged evidence_id rejected, zero cards published.
        let dir_a = tempfile::tempdir().unwrap();
        {
            let store = Store::open(dir_a.path()).unwrap();
            seed_corpus_evidence(&store, "cfg_fake", "系统阈值为 42，窗口为 10 秒");
            enqueue_manual_inquiry(&store, "系统阈值").unwrap();
        }
        let fake_reply = serde_json::json!({
            "answer_supported": true,
            "summary": "系统阈值为 42",
            "supporting_evidence_ids": ["evi_forged_not_in_candidates"],
        })
        .to_string();
        let chat_a = MockChat::single(&fake_reply);
        let report_a =
            run_curiosity_cycle(dir_a.path(), chat_a, &CuriosityOptions::default()).unwrap();
        assert_eq!(report_a.resolved, 0);
        assert_eq!(report_a.unresolved, 1);
        assert_eq!(report_a.evidence_rejected, 1);

        let store_a = Store::open(dir_a.path()).unwrap();
        assert_eq!(
            queue_row(&store_a, "系统阈值").status,
            "unresolved_no_source"
        );
        let cards_a: i64 = store_a
            .connection()
            .query_row("SELECT COUNT(*) FROM knowledge_object", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cards_a, 0, "forged evidence_id must never publish cards");

        // Part B: LLM Err -> no panic, item stays retryable ('open'), cycle returns Ok.
        let dir_b = tempfile::tempdir().unwrap();
        {
            let store = Store::open(dir_b.path()).unwrap();
            seed_corpus_evidence(&store, "cfg_err", "系统阈值为 42，窗口为 10 秒");
            enqueue_manual_inquiry(&store, "系统阈值").unwrap();
        }
        let chat_b = MockChat::failing("simulated network timeout");
        let report_b =
            run_curiosity_cycle(dir_b.path(), chat_b, &CuriosityOptions::default()).unwrap();
        assert_eq!(report_b.examined, 1);
        assert_eq!(report_b.resolved, 0);
        assert_eq!(report_b.unresolved, 0);

        let store_b = Store::open(dir_b.path()).unwrap();
        let row_b = queue_row(&store_b, "系统阈值");
        assert_eq!(
            row_b.status, "open",
            "failed LLM call must remain retryable"
        );
        assert_eq!(row_b.attempts, 1);
        assert!(row_b.attempts < 3);
        assert!(row_b.last_error.is_some());
        assert!(row_b.last_error.unwrap().chars().count() <= 300);
        let cards_b: i64 = store_b
            .connection()
            .query_row("SELECT COUNT(*) FROM knowledge_object", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cards_b, 0);
    }

    #[test]
    fn curiosity_no_corpus_skips_llm_and_budget_exhaustion_restores_open() {
        // 0-corpus item: unresolved without calling LLM.
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::open(dir.path()).unwrap();
            enqueue_manual_inquiry(&store, "量子引力波相干长度").unwrap();
        }
        let chat = MockChat::single(
            "{\"answer_supported\":false,\"summary\":\"\",\"supporting_evidence_ids\":[]}",
        );
        let report =
            run_curiosity_cycle(dir.path(), chat.clone(), &CuriosityOptions::default()).unwrap();
        assert_eq!(report.unresolved, 1);
        assert_eq!(report.resolved, 0);
        assert_eq!(
            chat.call_count(),
            0,
            "no LLM call when corpus has no candidates"
        );
        let store = Store::open(dir.path()).unwrap();
        let row = queue_row(&store, "量子引力波相干长度");
        assert_eq!(row.status, "unresolved_no_source");
        assert_eq!(row.last_error.as_deref(), Some("no corpus evidence found"));
        drop(store);

        // LLM budget exhaustion: remaining item restored to 'open' with last_error.
        let dir2 = tempfile::tempdir().unwrap();
        {
            let store = Store::open(dir2.path()).unwrap();
            seed_corpus_evidence(&store, "budget_src", "系统阈值为 42，窗口为 10 秒");
            record_gap_query(store.connection(), "系统阈值", "manual").unwrap();
            record_gap_query(store.connection(), "窗口", "manual").unwrap();
        }
        // Make first item clearly higher priority.
        {
            let store = Store::open(dir2.path()).unwrap();
            store
                .connection()
                .execute(
                    "UPDATE inquiry_queue SET priority = 100.0 WHERE query_text = '系统阈值'",
                    [],
                )
                .unwrap();
        }
        // Build a reply citing the real seeded evidence_id.
        let store_tmp = Store::open(dir2.path()).unwrap();
        let real_eid: String = store_tmp
            .connection()
            .query_row(
                "SELECT evidence_id FROM canonical_evidence LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        drop(store_tmp);
        let valid_reply = format!(
            "{{\"answer_supported\":true,\"summary\":\"系统阈值为 42\",\"supporting_evidence_ids\":[\"{real_eid}\"]}}"
        );
        let chat2 = MockChat::single(&valid_reply);
        let report2 = run_curiosity_cycle(
            dir2.path(),
            chat2.clone(),
            &CuriosityOptions {
                max_items: 10,
                max_llm_calls: 1,
            },
        )
        .unwrap();
        assert_eq!(chat2.call_count(), 1, "must not exceed max_llm_calls");
        assert_eq!(report2.examined, 2, "examined counts fetched items");
        assert_eq!(report2.resolved, 1);

        let store2 = Store::open(dir2.path()).unwrap();
        let remaining = queue_row(&store2, "窗口");
        assert_eq!(remaining.status, "open");
        assert!(remaining.last_error.is_some());
    }
}
