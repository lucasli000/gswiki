//! M5a sleep-time multi-source corroboration and reconciliation proposals.
//! Public signatures FIXED by lead for parallel implementation. LLM calls MUST run outside SQLite transactions.
use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileOptions {
    pub max_pairs: usize,
    pub max_llm_calls: u32,
}
impl Default for ReconcileOptions {
    fn default() -> Self {
        Self {
            max_pairs: 10,
            max_llm_calls: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub candidates_examined: usize,
    pub evidence_links_added: usize,
    pub corroborated_claims: usize,
    pub workshop_proposals_created: usize,
    pub skipped_untrusted: usize,
    pub llm_calls: u32,
}

#[allow(unused_variables)]
pub fn run_reconcile_cycle(
    root: &Path,
    chat: Option<Arc<dyn crate::model::Chat>>,
    opts: &ReconcileOptions,
) -> Result<ReconcileReport> {
    use rusqlite::params;
    use std::collections::HashMap;

    const CANDIDATE_SCAN_LIMIT: i64 = 1500;
    const MAX_INDEX_TOKENS_PER_CARD: usize = 64;
    const MAX_POSTING_LIST: usize = 300;
    const MAX_INDEXED_PAIRS: usize = 300_000;

    let store = crate::Store::open(root)?;
    let mut report = ReconcileReport {
        candidates_examined: 0,
        evidence_links_added: 0,
        corroborated_claims: 0,
        workshop_proposals_created: 0,
        skipped_untrusted: 0,
        llm_calls: 0,
    };

    // Bounded scan of recent active assertion cards on their current head revisions.
    // Read statements are dropped in this scope so no SQLite read transaction spans LLM calls.
    let raw_cards: Vec<(String, String, String, String)> = {
        let mut stmt = store.connection().prepare(
            "SELECT ko.knowledge_id, ko.head_revision, kr.payload_json, kr.origin_trust
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.kind = 'assertion' AND ko.state = 'active' AND ko.head_revision IS NOT NULL
             ORDER BY kr.recorded_from DESC, ko.knowledge_id ASC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![CANDIDATE_SCAN_LIMIT], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };

    // Single-pass batched lookup of current-head supports evidence restricted to the
    // bounded candidate set (avoids both full-link pulls and per-card scans of
    // canonical_evidence_link, whose primary key leads with evidence_id).
    let mut supports_map: HashMap<String, Vec<(String, String)>> = HashMap::new();
    {
        let mut stmt = store.connection().prepare(
            "SELECT el.subject_id, el.evidence_id, COALESCE(sr.source_id, ''), e.excerpt
             FROM canonical_evidence_link el
             JOIN (
                 SELECT ko.knowledge_id, ko.head_revision
                 FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.kind = 'assertion' AND ko.state = 'active' AND ko.head_revision IS NOT NULL
                 ORDER BY kr.recorded_from DESC, ko.knowledge_id ASC
                 LIMIT ?1
             ) cand
               ON cand.knowledge_id = el.subject_id
              AND cand.head_revision = el.subject_revision
             JOIN canonical_evidence e ON e.evidence_id = el.evidence_id
             LEFT JOIN canonical_source_revision sr
               ON sr.source_revision_id = e.source_revision_id
             WHERE el.effect = 'supports'",
        )?;
        let rows = stmt.query_map(params![CANDIDATE_SCAN_LIMIT], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (kid, eid, sid, _excerpt) = row?;
            supports_map.entry(kid).or_default().push((eid, sid));
        }
    }

    let mut cards: Vec<CandidateCard> = Vec::new();
    for (knowledge_id, head_revision, payload_json, origin_trust) in raw_cards {
        // Hard trust gate: external_untrusted cards are never sources or targets.
        if origin_trust == "external_untrusted" {
            report.skipped_untrusted += 1;
            continue;
        }
        let statement = extract_claim_text(&payload_json).unwrap_or_default();
        if statement.trim().is_empty() {
            continue;
        }
        let supports = supports_map.remove(&knowledge_id).unwrap_or_default();
        if supports.is_empty() {
            continue;
        }
        let covered_sources: HashSet<String> = supports
            .iter()
            .map(|(_, sid)| sid.clone())
            .filter(|sid| !sid.is_empty())
            .collect();
        let norm_text = normalize_text(&statement);
        let numbers = extract_normalized_numbers(&statement);
        let tokens = text_tokens(&statement);
        cards.push(CandidateCard {
            knowledge_id,
            head_revision,
            statement,
            norm_text,
            numbers,
            tokens,
            supports,
            covered_sources,
        });
    }

    // Generate plausible pairs via exact-text buckets and a bounded token inverted index,
    // instead of all O(N^2) pairs over 1500 cards.
    let mut pair_scores: HashMap<(usize, usize), (bool, f64)> = HashMap::new();

    let mut norm_buckets: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, card) in cards.iter().enumerate() {
        if !card.norm_text.is_empty() {
            norm_buckets
                .entry(card.norm_text.as_str())
                .or_default()
                .push(idx);
        }
    }
    for bucket in norm_buckets.values() {
        for a in 0..bucket.len() {
            for b in (a + 1)..bucket.len() {
                let (i, j) = (bucket[a], bucket[b]);
                if i != j {
                    pair_scores.insert((i.min(j), i.max(j)), (true, 1.0));
                }
            }
        }
    }

    let mut postings: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, card) in cards.iter().enumerate() {
        let mut toks: Vec<&String> = card.tokens.iter().collect();
        toks.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        for tok in toks.into_iter().take(MAX_INDEX_TOKENS_PER_CARD) {
            postings.entry(tok.as_str()).or_default().push(idx);
        }
    }
    let mut posting_lists: Vec<&Vec<usize>> = postings.values().collect();
    posting_lists.sort_by_key(|list| list.len());
    let mut shared_counts: HashMap<(usize, usize), u32> = HashMap::new();
    'outer: for list in posting_lists {
        if list.len() < 2 || list.len() > MAX_POSTING_LIST {
            continue;
        }
        for a in 0..list.len() {
            for b in (a + 1)..list.len() {
                let (i, j) = (list[a].min(list[b]), list[a].max(list[b]));
                *shared_counts.entry((i, j)).or_insert(0) += 1;
                if shared_counts.len() >= MAX_INDEXED_PAIRS {
                    break 'outer;
                }
            }
        }
    }
    for ((i, j), shared) in shared_counts {
        if pair_scores.get(&(i, j)).is_some_and(|(exact, _)| *exact) {
            continue;
        }
        let union = cards[i]
            .tokens
            .len()
            .saturating_add(cards[j].tokens.len())
            .saturating_sub(shared as usize);
        if union == 0 {
            continue;
        }
        let jaccard = shared as f64 / union as f64;
        if jaccard >= 0.6 {
            pair_scores.insert((i, j), (false, jaccard));
        }
    }

    // Strongest and free (exact-text) pairs first so comparison budget is well spent.
    let mut ranked_pairs: Vec<(usize, usize, bool, f64)> = pair_scores
        .into_iter()
        .map(|((i, j), (exact, score))| (i, j, exact, score))
        .collect();
    ranked_pairs.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| b.3.total_cmp(&a.3))
            .then_with(|| cards[a.0].knowledge_id.cmp(&cards[b.0].knowledge_id))
            .then_with(|| cards[a.1].knowledge_id.cmp(&cards[b.1].knowledge_id))
    });

    // Simulated source coverage prevents planning redundant links for sources already gained.
    let mut simulated_sources: Vec<HashSet<String>> =
        cards.iter().map(|c| c.covered_sources.clone()).collect();
    let initial_sources: HashMap<String, HashSet<String>> = cards
        .iter()
        .map(|c| (c.knowledge_id.clone(), c.covered_sources.clone()))
        .collect();

    let mut planned: Vec<PlannedLink> = Vec::new();
    for (i, j, exact, _score) in ranked_pairs {
        if report.candidates_examined >= opts.max_pairs {
            break;
        }
        if cards[i].knowledge_id == cards[j].knowledge_id {
            continue;
        }
        let a_to_b = offers_new_source(&cards[j].supports, &simulated_sources[i]);
        let b_to_a = offers_new_source(&cards[i].supports, &simulated_sources[j]);
        if !a_to_b && !b_to_a {
            continue;
        }
        let needs_llm = !exact && cards[i].norm_text != cards[j].norm_text;
        if needs_llm && (chat.is_none() || report.llm_calls >= opts.max_llm_calls) {
            continue;
        }

        // Pair enters comparison determination; capped by opts.max_pairs.
        report.candidates_examined += 1;

        // Number multiset hard gate outranks LLM judgement; runs before any LLM call.
        if cards[i].numbers != cards[j].numbers {
            continue;
        }

        let same_fact = if needs_llm {
            match chat.as_ref() {
                Some(ch) => {
                    let prompt = build_pair_prompt(&cards[i].statement, &cards[j].statement);
                    report.llm_calls += 1;
                    let raw = ch.complete(&[crate::model::ChatMessage::user(prompt)], 256);
                    raw.ok()
                        .and_then(|text| parse_same_fact(&text))
                        .unwrap_or(false)
                }
                None => false,
            }
        } else {
            true
        };
        if !same_fact {
            continue;
        }

        for (eid, sid) in &cards[j].supports {
            if !sid.is_empty() && !simulated_sources[i].contains(sid) {
                simulated_sources[i].insert(sid.clone());
                planned.push(PlannedLink {
                    evidence_id: eid.clone(),
                    target_id: cards[i].knowledge_id.clone(),
                    target_rev: cards[i].head_revision.clone(),
                    source_id: sid.clone(),
                });
            }
        }
        for (eid, sid) in &cards[i].supports {
            if !sid.is_empty() && !simulated_sources[j].contains(sid) {
                simulated_sources[j].insert(sid.clone());
                planned.push(PlannedLink {
                    evidence_id: eid.clone(),
                    target_id: cards[j].knowledge_id.clone(),
                    target_rev: cards[j].head_revision.clone(),
                    source_id: sid.clone(),
                });
            }
        }
    }

    let mut touched_cards: Vec<String> = Vec::new();
    if !planned.is_empty() {
        let mut current_sources = initial_sources.clone();
        {
            let tx = store.connection().unchecked_transaction()?;
            for link in &planned {
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO canonical_evidence_link(evidence_id, subject_id, subject_revision, effect)
                     VALUES (?1, ?2, ?3, 'supports')",
                    params![link.evidence_id, link.target_id, link.target_rev],
                )?;
                if inserted > 0 {
                    let is_new_source = current_sources
                        .get_mut(&link.target_id)
                        .is_some_and(|set| set.insert(link.source_id.clone()));
                    if is_new_source {
                        report.evidence_links_added += 1;
                        if !touched_cards.contains(&link.target_id) {
                            touched_cards.push(link.target_id.clone());
                        }
                    }
                }
            }
            if report.evidence_links_added > 0 {
                crate::retrieval::advance_retrieval_generation(&tx)?;
            }
            tx.commit()?;
        }
        if report.evidence_links_added > 0 {
            crate::store::note_write();
            // Rebuild integrity outside any caller transaction; grounding derives from
            // distinct supporting source_ids on current-head supports links.
            crate::integrity::rebuild(&store)?;
        }
    }

    if !touched_cards.is_empty() {
        let mut stmt = store.connection().prepare(
            "SELECT independent_sources, grounding FROM canonical_claim_state WHERE knowledge_id = ?1",
        )?;
        for kid in &touched_cards {
            let row: Option<(i64, String)> = stmt
                .query_row(params![kid], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            if let Some((sources, grounding)) = row {
                if sources >= 2 && (grounding == "corroborated" || grounding == "well_corroborated")
                {
                    report.corroborated_claims += 1;
                }
            }
        }
    }

    // workshop_proposals_created stays the real number created (0): corroboration only
    // attaches supports links and never rewrites claim text; conflicts or non-matching
    // claims are intentionally left untouched rather than fabricating workshop rows.
    Ok(report)
}

// Non-cryptographic byte hasher for in-process string interning over trusted DB identifiers.
// Avoids SipHash overhead in debug/test builds without adding a Cargo dependency.
struct WorkbenchHasher(u64);

impl Default for WorkbenchHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl std::hash::Hasher for WorkbenchHasher {
    fn finish(&self) -> u64 {
        let mixed = (self.0 ^ (self.0 >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93);
        mixed ^ (mixed >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut hash = self.0;
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }
}

fn text_ref<'r>(row: &'r rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<&'r str>> {
    match row.get_ref(idx)? {
        rusqlite::types::ValueRef::Text(bytes) => {
            std::str::from_utf8(bytes).map(Some).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })
        }
        _ => Ok(None),
    }
}

type SummaryMap<K, V> =
    std::collections::HashMap<K, V, std::hash::BuildHasherDefault<WorkbenchHasher>>;
type SummarySet<K> = std::collections::HashSet<K, std::hash::BuildHasherDefault<WorkbenchHasher>>;

fn summary_map<K, V>(capacity: usize) -> SummaryMap<K, V> {
    SummaryMap::with_capacity_and_hasher(capacity, std::hash::BuildHasherDefault::default())
}

/// [修改内容→影响范围→验证方式] 保持「当前 head revision 上 effect='supports' 链接聚合 distinct source_id」
/// 精确口径不变，改为 5 次纯顺序表扫描（`NOT INDEXED` 避免 2MB 页缓存下 97%+ 命中率的索引回表随机探测），
/// 在 Rust 侧用紧凑整数对 `(subject_slot, src_id)` 排序去重统计互证源数；不依赖 integrity 表、不改连接 PRAGMA。
/// 影响范围：仅 `summary_for_workbench` 计算方式与耗时；签名与全部返回 JSON 键及数值口径不变。
/// 验证方式：`learning::tests` 中 `summary_for_workbench_matches_legacy_sql_on_edge_cases` 逐键对比旧 SQL 结果。
pub fn summary_for_workbench(conn: &rusqlite::Connection) -> Result<Value> {
    // 1. revision_ids with external_untrusted origin trust (small set; sequential scan avoids
    // 132k random PK probes into the 100MB knowledge_revision table).
    let untrusted_revs: SummarySet<String> = {
        let mut stmt = conn.prepare(
            "SELECT revision_id FROM knowledge_revision NOT INDEXED
             WHERE origin_trust = 'external_untrusted'",
        )?;
        let collected = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<SummarySet<String>>>()?;
        collected
    };

    // 2. Active objects: counts plus knowledge_id -> (dense slot, head_revision).
    // knowledge_id is the PRIMARY KEY so slots are 1:1 with active objects; NULL head_revision
    // can never satisfy `ko.head_revision = el.subject_revision` and is omitted from `heads`.
    let mut heads: SummaryMap<String, (u32, String)> = summary_map(65_536);
    let mut active_total: i64 = 0;
    let mut active_assertions: i64 = 0;
    let mut external_untrusted: i64 = 0;
    {
        let mut stmt = conn.prepare(
            "SELECT knowledge_id, head_revision, kind FROM knowledge_object NOT INDEXED
             WHERE state = 'active'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            active_total += 1;
            if text_ref(row, 2)? == Some("assertion") {
                active_assertions += 1;
            }
            if let Some(head_rev) = text_ref(row, 1)? {
                if !untrusted_revs.is_empty() && untrusted_revs.contains(head_rev) {
                    external_untrusted += 1;
                }
                if let Some(kid) = text_ref(row, 0)? {
                    let slot = heads.len() as u32;
                    heads.insert(kid.to_owned(), (slot, head_rev.to_owned()));
                }
            }
        }
    }

    // 3. source_revision_id -> interned source_id u32. Pre-intern "unknown" at 0 so a NULL/missing
    // source_revision row and a literal source_id='unknown' share the exact COALESCE bucket.
    let unknown_src: u32 = 0;
    let mut src_intern: SummaryMap<String, u32> = summary_map(1_024);
    src_intern.insert("unknown".to_owned(), unknown_src);
    let mut srev_to_src: SummaryMap<String, u32> = summary_map(65_536);
    {
        let mut stmt = conn.prepare(
            "SELECT source_revision_id, COALESCE(source_id, 'unknown')
             FROM canonical_source_revision NOT INDEXED",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let Some(srev) = text_ref(row, 0)? else {
                continue;
            };
            let sid = text_ref(row, 1)?.unwrap_or("unknown");
            let src_u32 = if let Some(&id) = src_intern.get(sid) {
                id
            } else {
                let id = src_intern.len() as u32;
                src_intern.insert(sid.to_owned(), id);
                id
            };
            srev_to_src.insert(srev.to_owned(), src_u32);
        }
    }

    // 4. evidence_id -> interned src_u32 (reproduces INNER JOIN canonical_evidence on evidence_id PK).
    let mut ev_to_src: SummaryMap<String, u32> = summary_map(65_536);
    {
        let mut stmt = conn.prepare(
            "SELECT evidence_id, source_revision_id FROM canonical_evidence NOT INDEXED",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let Some(eid) = text_ref(row, 0)? else {
                continue;
            };
            let src_u32 = match text_ref(row, 1)? {
                Some(srev) => srev_to_src.get(srev).copied().unwrap_or(unknown_src),
                None => unknown_src,
            };
            ev_to_src.insert(eid.to_owned(), src_u32);
        }
    }
    drop(srev_to_src);

    // 5. Single sequential scan of evidence links; count link totals and collect matching supports
    // (active head) pairs as primitive integers.
    let mut evidence_links_total: i64 = 0;
    let mut supports_links_total: i64 = 0;
    let mut pairs: Vec<(u32, u32)> = Vec::with_capacity(65_536);
    {
        let mut stmt = conn.prepare(
            "SELECT subject_id, subject_revision, evidence_id, effect
             FROM canonical_evidence_link NOT INDEXED",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            evidence_links_total += 1;
            if text_ref(row, 3)? != Some("supports") {
                continue;
            }
            supports_links_total += 1;
            let (Some(sid), Some(srev), Some(eid)) =
                (text_ref(row, 0)?, text_ref(row, 1)?, text_ref(row, 2)?)
            else {
                continue;
            };
            let Some((subj_slot, head_rev)) = heads.get(sid) else {
                continue;
            };
            if head_rev.as_str() != srev {
                continue;
            }
            let Some(&src_u32) = ev_to_src.get(eid) else {
                continue;
            };
            pairs.push((*subj_slot, src_u32));
        }
    }

    pairs.sort_unstable();
    pairs.dedup();
    let mut single_source = 0_i64;
    let mut corroborated = 0_i64;
    let mut well_corroborated = 0_i64;
    let mut supported_claims = 0_i64;
    for group in pairs.chunk_by(|a, b| a.0 == b.0) {
        let srcs = group.len() as i64;
        if srcs <= 1 {
            single_source += 1;
        } else if srcs == 2 {
            corroborated += 1;
        } else {
            well_corroborated += 1;
        }
        supported_claims += 1;
    }
    let unsupported = (active_total - supported_claims).max(0);

    Ok(serde_json::json!({
        "single_source": single_source,
        "corroborated": corroborated,
        "well_corroborated": well_corroborated,
        "unsupported": unsupported,
        "grounding": {
            "single_source": single_source,
            "corroborated": corroborated,
            "well_corroborated": well_corroborated,
            "unsupported": unsupported,
        },
        "active_total": active_total,
        "active_assertions": active_assertions,
        "external_untrusted": external_untrusted,
        "external_untrusted_active": external_untrusted,
        "evidence_links_total": evidence_links_total,
        "evidence_links": evidence_links_total,
        "supports_links_total": supports_links_total,
    }))
}

use rusqlite::OptionalExtension;
use std::collections::HashSet;

struct CandidateCard {
    knowledge_id: String,
    head_revision: String,
    statement: String,
    norm_text: String,
    numbers: Vec<String>,
    tokens: HashSet<String>,
    supports: Vec<(String, String)>,
    covered_sources: HashSet<String>,
}

struct PlannedLink {
    evidence_id: String,
    target_id: String,
    target_rev: String,
    source_id: String,
}

fn extract_claim_text(payload_json: &str) -> Option<String> {
    let value: Value = serde_json::from_str(payload_json).ok()?;
    value
        .get("value")
        .and_then(|v| v.get("claim_text"))
        .and_then(Value::as_str)
        .or_else(|| value.get("claim_text").and_then(Value::as_str))
        .map(str::to_owned)
}

fn normalize_text(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn text_tokens(text: &str) -> HashSet<String> {
    let mut tokens = HashSet::new();
    let mut current = String::new();
    for ch in text.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            current.push(ch);
        } else {
            if !current.is_empty() {
                tokens.insert(std::mem::take(&mut current));
            }
            if ch.is_alphanumeric() {
                tokens.insert(ch.to_string());
            }
        }
    }
    if !current.is_empty() {
        tokens.insert(current);
    }
    tokens
}

fn offers_new_source(supports: &[(String, String)], covered: &HashSet<String>) -> bool {
    supports
        .iter()
        .any(|(_, sid)| !sid.is_empty() && !covered.contains(sid))
}

fn is_word_boundary_char(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '.')
}

fn normalize_number(int_part: &str, frac_part: Option<&str>) -> String {
    let trimmed_int = int_part.trim_start_matches('0');
    let int_norm = if trimmed_int.is_empty() {
        "0"
    } else {
        trimmed_int
    };
    match frac_part {
        Some(frac) => {
            let trimmed_frac = frac.trim_end_matches('0');
            if trimmed_frac.is_empty() {
                int_norm.to_owned()
            } else {
                format!("{int_norm}.{trimmed_frac}")
            }
        }
        None => int_norm.to_owned(),
    }
}

/// Extract numeric tokens bounded by non-word characters (not part of identifiers or hex IDs),
/// normalized (leading zeros and trailing `.0` removed), returned sorted for multiset comparison.
/// Shared with `inquiry` so reconciliation and answer verification use identical number semantics.
pub(crate) fn extract_normalized_numbers(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        if i > 0 && !is_word_boundary_char(chars[i - 1]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        let int_part: String = chars[start..i].iter().collect();
        let mut frac_part: Option<String> = None;
        if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
            i += 1;
            let fstart = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            frac_part = Some(chars[fstart..i].iter().collect());
        }
        // Right boundary: reject trailing identifier chars or multi-dot version tails (1.2.3).
        let right_ok = if i >= chars.len() {
            true
        } else {
            let next = chars[i];
            if !(next.is_ascii_alphanumeric() || next == '_') {
                !(next == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit())
            } else {
                false
            }
        };
        if right_ok {
            out.push(normalize_number(&int_part, frac_part.as_deref()));
        }
    }
    out.sort();
    out
}

fn build_pair_prompt(a: &str, b: &str) -> String {
    let sa: String = a.chars().take(600).collect();
    let sb: String = b.chars().take(600).collect();
    format!(
        "判断下面两条陈述是否在表达同一个事实（忽略措辞差异，但数字或含义不同则不是同一事实）。\n\
         只输出严格 JSON：{{\"same_fact\":true}} 或 {{\"same_fact\":false}}，不要输出其他内容。\n\
         陈述A：{sa}\n陈述B：{sb}\n"
    )
}

fn parse_same_fact(raw: &str) -> Option<bool> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if start > end {
        return None;
    }
    let value: Value = serde_json::from_str(&raw[start..=end]).ok()?;
    value.get("same_fact").and_then(Value::as_bool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::{CanonicalEngine, CommandControl};
    use crate::Store;
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, OriginTrust, ValidInterval,
    };
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct MockChat {
        replies: Mutex<VecDeque<std::result::Result<String, String>>>,
        calls: AtomicUsize,
    }

    impl MockChat {
        fn repeating(text: &str) -> Self {
            Self {
                replies: Mutex::new(VecDeque::from([Ok(text.to_owned())])),
                calls: AtomicUsize::new(0),
            }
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
            match next.unwrap_or_else(|| Ok("{\"same_fact\":false}".into())) {
                Ok(text) => Ok(text),
                Err(err) => Err(crate::EngineError::InvalidState(err)),
            }
        }

        fn model(&self) -> &str {
            "mock-chat"
        }
    }

    struct SeededCard {
        knowledge_id: String,
        head_revision: String,
        evidence_id: String,
        source_id: String,
    }

    fn seed_source_evidence(store: &Store, source_key: &str, excerpt: &str) -> (String, String) {
        use sha2::{Digest, Sha256};
        let now = chrono::Utc::now().to_rfc3339();
        let source_id = format!("src_{source_key}");
        let source_revision_id = format!("srev_{}", uuid::Uuid::new_v4().simple());
        let evidence_id = format!("evi_{}", uuid::Uuid::new_v4().simple());
        let content_hash = hex::encode(Sha256::digest(excerpt.as_bytes()));
        store
            .connection()
            .execute(
                "INSERT OR IGNORE INTO canonical_source(source_id, connector, external_id, created_at)
                 VALUES (?1, 'test_connector', ?2, ?3)",
                rusqlite::params![source_id, source_key, now],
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
                 VALUES (?1, ?2, 'test#loc', ?3, ?4, NULL)",
                rusqlite::params![evidence_id, source_revision_id, excerpt, content_hash],
            )
            .unwrap();
        (evidence_id, source_id)
    }

    fn seed_assertion_card(
        store: &mut Store,
        source_key: &str,
        statement: &str,
        excerpt: &str,
        trust: OriginTrust,
    ) -> SeededCard {
        let (evidence_id, source_id) = seed_source_evidence(store, source_key, excerpt);
        let knowledge_id = KnowledgeId::new();
        let receipt = {
            let mut engine = CanonicalEngine::new(store);
            engine
                .publish_with_trust(
                    knowledge_id.clone(),
                    CanonicalPayload::Assertion(AssertionPayload {
                        form: AssertionForm::Claim,
                        claim_text: Some(statement.to_owned()),
                        relation: None,
                        valid: ValidInterval::unknown(),
                    }),
                    None,
                    CommandControl::new(
                        "m5a-test",
                        "seed assertion",
                        &format!("seed-{}", uuid::Uuid::new_v4().simple()),
                    ),
                    trust,
                )
                .unwrap()
        };
        let head_revision = receipt.head_revisions[0].revision_id.as_str().to_owned();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_evidence_link(evidence_id, subject_id, subject_revision, effect)
                 VALUES (?1, ?2, ?3, 'supports')",
                rusqlite::params![evidence_id, knowledge_id.as_str(), head_revision],
            )
            .unwrap();
        SeededCard {
            knowledge_id: knowledge_id.as_str().to_owned(),
            head_revision,
            evidence_id,
            source_id,
        }
    }

    fn assert_claim_integrity(
        store: &Store,
        kid: &str,
        expected_sources: i64,
        expected_grounding: &str,
    ) {
        let (sources, grounding): (i64, String) = store
            .connection()
            .query_row(
                "SELECT independent_sources, grounding FROM canonical_claim_state WHERE knowledge_id = ?1",
                rusqlite::params![kid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(sources, expected_sources, "independent_sources for {kid}");
        assert_eq!(grounding, expected_grounding, "grounding for {kid}");
    }

    #[test]
    fn number_extraction_boundaries_and_normalization() {
        assert_eq!(
            extract_normalized_numbers("系统阈值为42，窗口为 10 秒"),
            vec!["10", "42"]
        );
        assert_eq!(
            extract_normalized_numbers("value 042.50 and 42.0"),
            vec!["42", "42.5"]
        );
        assert_eq!(
            extract_normalized_numbers("evi_12345 and abc678 and 1.2.3"),
            Vec::<String>::new()
        );
        assert_eq!(extract_normalized_numbers("ends with 42."), vec!["42"]);
    }

    #[test]
    fn reconcile_paraphrase_with_same_numbers_corroborates_both_cards() {
        let dir = tempfile::tempdir().unwrap();
        let (card_a, card_b) = {
            let mut store = Store::open(dir.path()).unwrap();
            let a = seed_assertion_card(
                &mut store,
                "alpha_source",
                "系统阈值为 42 秒",
                "来源A记录：系统阈值为 42 秒",
                OriginTrust::HumanAsserted,
            );
            let b = seed_assertion_card(
                &mut store,
                "beta_source",
                "系统阈值是 42 秒",
                "来源B记录：系统阈值是 42 秒",
                OriginTrust::SystemVerified,
            );
            assert_ne!(a.source_id, b.source_id);
            crate::integrity::rebuild(&store).unwrap();
            assert_claim_integrity(&store, &a.knowledge_id, 1, "single_source");
            assert_claim_integrity(&store, &b.knowledge_id, 1, "single_source");
            (a, b)
        };

        let chat = Arc::new(MockChat::repeating("```json\n{\"same_fact\":true}\n```"));
        let opts = ReconcileOptions {
            max_pairs: 10,
            max_llm_calls: 5,
        };
        let report = run_reconcile_cycle(dir.path(), Some(chat.clone()), &opts).unwrap();

        assert!(report.evidence_links_added > 0, "links: {report:?}");
        assert!(report.corroborated_claims >= 1, "claims: {report:?}");
        assert!(report.llm_calls >= 1 && report.llm_calls <= opts.max_llm_calls);
        assert_eq!(report.llm_calls as usize, chat.call_count());
        assert_eq!(report.workshop_proposals_created, 0);
        assert!(report.candidates_examined <= opts.max_pairs);

        let store = Store::open(dir.path()).unwrap();
        assert_claim_integrity(&store, &card_a.knowledge_id, 2, "corroborated");
        assert_claim_integrity(&store, &card_b.knowledge_id, 2, "corroborated");
        // Every inserted link points at a real head revision and real evidence.
        let bad_fk: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_evidence_link el
                 LEFT JOIN knowledge_revision kr ON kr.revision_id = el.subject_revision
                 LEFT JOIN canonical_evidence e ON e.evidence_id = el.evidence_id
                 WHERE kr.revision_id IS NULL OR e.evidence_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bad_fk, 0);
        for card in [&card_a, &card_b] {
            let links_on_head: i64 = store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM canonical_evidence_link
                     WHERE subject_id = ?1 AND subject_revision = ?2 AND effect = 'supports'",
                    rusqlite::params![card.knowledge_id, card.head_revision],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(links_on_head >= 2);
            let own_evidence_still_linked: i64 = store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM canonical_evidence_link
                     WHERE subject_id = ?1 AND subject_revision = ?2 AND evidence_id = ?3",
                    rusqlite::params![card.knowledge_id, card.head_revision, card.evidence_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(own_evidence_still_linked, 1);
        }
    }

    #[test]
    fn reconcile_exact_normalized_text_works_without_chat() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = {
            let mut store = Store::open(dir.path()).unwrap();
            let a = seed_assertion_card(
                &mut store,
                "src_one",
                "系统阈值：42。",
                "文档一：系统阈值为 42",
                OriginTrust::ModelDerivedReviewed,
            );
            let b = seed_assertion_card(
                &mut store,
                "src_two",
                "系统阈值 42",
                "文档二：系统阈值为 42",
                OriginTrust::ModelDerivedReviewed,
            );
            crate::integrity::rebuild(&store).unwrap();
            assert_claim_integrity(&store, &a.knowledge_id, 1, "single_source");
            assert_claim_integrity(&store, &b.knowledge_id, 1, "single_source");
            (a, b)
        };

        let report = run_reconcile_cycle(dir.path(), None, &ReconcileOptions::default()).unwrap();
        assert_eq!(report.llm_calls, 0);
        assert!(report.evidence_links_added >= 2, "report: {report:?}");
        assert!(report.corroborated_claims >= 1);

        let store = Store::open(dir.path()).unwrap();
        assert_claim_integrity(&store, &a.knowledge_id, 2, "corroborated");
        assert_claim_integrity(&store, &b.knowledge_id, 2, "corroborated");
    }

    #[test]
    fn reconcile_number_mismatch_blocks_even_when_llm_says_same_fact() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = {
            let mut store = Store::open(dir.path()).unwrap();
            let a = seed_assertion_card(
                &mut store,
                "num_src_a",
                "系统阈值为 100 秒",
                "来源A：阈值为 100",
                OriginTrust::HumanAsserted,
            );
            let b = seed_assertion_card(
                &mut store,
                "num_src_b",
                "系统阈值是 200 秒",
                "来源B：阈值为 200",
                OriginTrust::HumanAsserted,
            );
            crate::integrity::rebuild(&store).unwrap();
            (a, b)
        };
        let chat = Arc::new(MockChat::repeating("{\"same_fact\":true}"));
        let opts = ReconcileOptions {
            max_pairs: 10,
            max_llm_calls: 5,
        };
        let report = run_reconcile_cycle(dir.path(), Some(chat.clone()), &opts).unwrap();
        assert_eq!(report.evidence_links_added, 0);
        assert_eq!(report.corroborated_claims, 0);
        assert_eq!(report.llm_calls, 0, "number gate must precede LLM");
        assert_eq!(chat.call_count(), 0);

        let store = Store::open(dir.path()).unwrap();
        assert_claim_integrity(&store, &a.knowledge_id, 1, "single_source");
        assert_claim_integrity(&store, &b.knowledge_id, 1, "single_source");
    }

    #[test]
    fn reconcile_never_uses_external_untrusted_cards() {
        let dir = tempfile::tempdir().unwrap();
        let (untrusted, trusted) = {
            let mut store = Store::open(dir.path()).unwrap();
            let u = seed_assertion_card(
                &mut store,
                "evil_src",
                "系统阈值为 42",
                "不可信来源声称阈值为 42",
                OriginTrust::ExternalUntrusted,
            );
            let t = seed_assertion_card(
                &mut store,
                "good_src",
                "系统阈值为 42",
                "可信来源确认阈值为 42",
                OriginTrust::HumanAsserted,
            );
            crate::integrity::rebuild(&store).unwrap();
            (u, t)
        };

        let report = run_reconcile_cycle(dir.path(), None, &ReconcileOptions::default()).unwrap();
        assert_eq!(report.skipped_untrusted, 1);
        assert_eq!(report.evidence_links_added, 0);
        assert_eq!(report.corroborated_claims, 0);

        let store = Store::open(dir.path()).unwrap();
        assert_claim_integrity(&store, &untrusted.knowledge_id, 1, "single_source");
        assert_claim_integrity(&store, &trusted.knowledge_id, 1, "single_source");
        let links_on_trusted: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_evidence_link WHERE subject_id = ?1",
                rusqlite::params![trusted.knowledge_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            links_on_trusted, 1,
            "untrusted evidence must not attach to trusted card"
        );
    }

    #[test]
    fn summary_for_workbench_empty_and_seeded() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let empty = summary_for_workbench(store.connection()).unwrap();
        assert_eq!(empty["single_source"], serde_json::json!(0));
        assert_eq!(empty["corroborated"], serde_json::json!(0));
        assert_eq!(empty["well_corroborated"], serde_json::json!(0));
        assert_eq!(empty["unsupported"], serde_json::json!(0));
        assert_eq!(empty["external_untrusted"], serde_json::json!(0));
        assert_eq!(empty["evidence_links_total"], serde_json::json!(0));

        let _c1 = seed_assertion_card(
            &mut store,
            "sum_s1",
            "单一来源结论 A",
            "证据 A",
            OriginTrust::ModelDerivedReviewed,
        );
        let _cu = seed_assertion_card(
            &mut store,
            "sum_su",
            "外部不可信结论",
            "证据 U",
            OriginTrust::ExternalUntrusted,
        );
        let c3 = seed_assertion_card(
            &mut store,
            "sum_s3",
            "多源互证结论 B",
            "证据 B1",
            OriginTrust::HumanAsserted,
        );
        let (extra_eid, _) = seed_source_evidence(&store, "sum_s4", "证据 B2");
        store
            .connection()
            .execute(
                "INSERT INTO canonical_evidence_link(evidence_id, subject_id, subject_revision, effect)
                 VALUES (?1, ?2, ?3, 'supports')",
                rusqlite::params![extra_eid, c3.knowledge_id, c3.head_revision],
            )
            .unwrap();
        // One assertion with no supports links -> unsupported.
        {
            let mut engine = CanonicalEngine::new(&mut store);
            engine
                .publish_with_trust(
                    KnowledgeId::new(),
                    CanonicalPayload::Assertion(AssertionPayload {
                        form: AssertionForm::Claim,
                        claim_text: Some("无证据的陈述".into()),
                        relation: None,
                        valid: ValidInterval::unknown(),
                    }),
                    None,
                    CommandControl::new("m5a-test", "unsupported seed", "unsupported-seed-1"),
                    OriginTrust::ModelDerivedReviewed,
                )
                .unwrap();
        }
        crate::integrity::rebuild(&store).unwrap();

        let summary = summary_for_workbench(store.connection()).unwrap();
        assert_eq!(summary["single_source"], serde_json::json!(2));
        assert_eq!(summary["corroborated"], serde_json::json!(1));
        assert_eq!(summary["well_corroborated"], serde_json::json!(0));
        assert_eq!(summary["unsupported"], serde_json::json!(1));
        assert_eq!(summary["external_untrusted"], serde_json::json!(1));
        assert_eq!(summary["external_untrusted_active"], serde_json::json!(1));
        assert_eq!(summary["evidence_links_total"], serde_json::json!(4));
        assert_eq!(summary["grounding"]["corroborated"], serde_json::json!(1));
    }

    fn legacy_summary_for_workbench(conn: &rusqlite::Connection) -> Value {
        let (single_source, corroborated, well_corroborated, supported_claims): (
            i64,
            i64,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT
                    COALESCE(SUM(CASE WHEN srcs <= 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN srcs = 2 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN srcs >= 3 THEN 1 ELSE 0 END), 0),
                    COUNT(*)
                 FROM (
                    SELECT el.subject_id,
                           COUNT(e.evidence_id) AS evidence_count,
                           COUNT(DISTINCT COALESCE(sr.source_id, 'unknown')) AS srcs
                    FROM canonical_evidence_link el
                    JOIN knowledge_object ko
                      ON ko.knowledge_id = el.subject_id
                     AND ko.head_revision = el.subject_revision
                     AND ko.state = 'active'
                    JOIN canonical_evidence e ON e.evidence_id = el.evidence_id
                    LEFT JOIN canonical_source_revision sr
                      ON sr.source_revision_id = e.source_revision_id
                    WHERE el.effect = 'supports'
                    GROUP BY el.subject_id
                 )",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        let active_total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object WHERE state = 'active'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let unsupported = (active_total - supported_claims).max(0);
        let external_untrusted: i64 = conn
            .query_row(
                "SELECT COUNT(*)
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state = 'active' AND kr.origin_trust = 'external_untrusted'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let evidence_links_total: i64 = conn
            .query_row("SELECT COUNT(*) FROM canonical_evidence_link", [], |r| {
                r.get(0)
            })
            .unwrap();
        let supports_links_total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM canonical_evidence_link WHERE effect = 'supports'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let active_assertions: i64 = conn.query_row(
            "SELECT COUNT(*) FROM knowledge_object WHERE state = 'active' AND kind = 'assertion'",
            [],
            |r| r.get(0),
        ).unwrap();
        serde_json::json!({
            "single_source": single_source,
            "corroborated": corroborated,
            "well_corroborated": well_corroborated,
            "unsupported": unsupported,
            "grounding": {
                "single_source": single_source,
                "corroborated": corroborated,
                "well_corroborated": well_corroborated,
                "unsupported": unsupported,
            },
            "active_total": active_total,
            "active_assertions": active_assertions,
            "external_untrusted": external_untrusted,
            "external_untrusted_active": external_untrusted,
            "evidence_links_total": evidence_links_total,
            "evidence_links": evidence_links_total,
            "supports_links_total": supports_links_total,
        })
    }

    #[test]
    fn summary_for_workbench_matches_legacy_sql_on_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let conn = store.connection();
        assert_eq!(
            summary_for_workbench(conn).unwrap(),
            legacy_summary_for_workbench(conn)
        );

        let add_ko = |id: &str, kind: &str, state: &str, head: Option<&str>| {
            conn.execute(
                "INSERT INTO knowledge_object(knowledge_id, kind, state, head_revision, revision_no, created_at, updated_at)
                 VALUES (?1,?2,?3,?4,1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                rusqlite::params![id, kind, state, head],
            ).unwrap();
        };
        let add_kr = |rev: &str, kid: &str, rev_no: i64, closed: bool, trust: &str| {
            conn.execute(
                "INSERT INTO knowledge_revision(revision_id, knowledge_id, revision_no, payload_json, content_hash, recorded_from, recorded_to, origin_trust)
                 VALUES (?1,?2,?3,'{}',?1,'2026-01-01T00:00:00Z',?4,?5)",
                rusqlite::params![
                    rev,
                    kid,
                    rev_no,
                    if closed { Some("2026-01-02T00:00:00Z") } else { None },
                    trust
                ],
            ).unwrap();
        };
        let add_src = |sid: &str| {
            conn.execute(
                "INSERT INTO canonical_source(source_id, connector, external_id, created_at) VALUES (?1,'test',?1,'2026-01-01')",
                rusqlite::params![sid],
            ).unwrap();
        };
        let add_srev = |srev: &str, sid: &str| {
            conn.execute(
                "INSERT INTO canonical_source_revision(source_revision_id, source_id, content_hash, observed_at) VALUES (?1,?2,'h','2026-01-01')",
                rusqlite::params![srev, sid],
            ).unwrap();
        };
        let add_ev = |eid: &str, srev: &str| {
            conn.execute(
                "INSERT INTO canonical_evidence(evidence_id, source_revision_id, locator, excerpt, content_hash) VALUES (?1,?2,'l','x','h')",
                rusqlite::params![eid, srev],
            ).unwrap();
        };
        let add_link = |eid: &str, subj: &str, srev: &str, effect: &str| {
            conn.execute(
                "INSERT INTO canonical_evidence_link(evidence_id, subject_id, subject_revision, effect) VALUES (?1,?2,?3,?4)",
                rusqlite::params![eid, subj, srev, effect],
            ).unwrap();
        };

        for sid in ["s1", "s2", "s3", "unknown"] {
            add_src(sid);
        }
        add_srev("srev_s1_a", "s1");
        add_srev("srev_s1_b", "s1");
        add_srev("srev_s2", "s2");
        add_srev("srev_s3", "s3");
        add_srev("srev_unk_real", "unknown");
        for (eid, srev) in [
            ("ev_a1", "srev_s1_a"),
            ("ev_a2", "srev_s1_b"),
            ("ev_c1", "srev_s2"),
            ("ev_c2", "srev_s2"),
            ("ev_b1", "srev_s2"),
            ("ev_b2", "srev_s3"),
            ("ev_w1", "srev_s1_a"),
            ("ev_w2", "srev_s2"),
            ("ev_w3", "srev_s3"),
            ("ev_w6", "srev_unk_real"),
            ("ev_n1", "srev_s2"),
            ("ev_r1", "srev_s3"),
            ("ev_d1", "srev_s1_a"),
        ] {
            add_ev(eid, srev);
        }

        add_ko("k_single", "assertion", "active", Some("rev_k_single_h"));
        add_kr(
            "rev_k_single_old",
            "k_single",
            1,
            true,
            "model_derived_reviewed",
        );
        add_kr("rev_k_single_h", "k_single", 2, false, "human_asserted");
        add_ko("k_corr", "assertion", "active", Some("rev_k_corr_h"));
        add_kr("rev_k_corr_h", "k_corr", 1, false, "external_untrusted");
        add_ko("k_well", "concept", "active", Some("rev_k_well_h"));
        add_kr("rev_k_well_h", "k_well", 1, false, "model_derived_reviewed");
        add_ko("k_null_head", "assertion", "active", None);
        add_ko("k_retracted", "assertion", "retracted", Some("rev_k_ret_h"));
        add_kr("rev_k_ret_h", "k_retracted", 1, false, "external_untrusted");
        add_ko(
            "k_dangling",
            "assertion",
            "active",
            Some("rev_missing_head"),
        );

        add_link("ev_a1", "k_single", "rev_k_single_h", "supports");
        add_link("ev_a2", "k_single", "rev_k_single_h", "supports");
        add_link("ev_c1", "k_single", "rev_k_single_old", "supports");
        add_link("ev_c2", "k_single", "rev_k_single_h", "contradicts");
        add_link("ev_b1", "k_corr", "rev_k_corr_h", "supports");
        add_link("ev_b2", "k_corr", "rev_k_corr_h", "supports");
        add_link("ev_w1", "k_well", "rev_k_well_h", "supports");
        add_link("ev_w2", "k_well", "rev_k_well_h", "supports");
        add_link("ev_w3", "k_well", "rev_k_well_h", "supports");
        add_link("ev_w6", "k_well", "rev_k_well_h", "supports");
        add_link("ev_n1", "k_null_head", "rev_k_corr_h", "supports");
        add_link("ev_r1", "k_retracted", "rev_k_ret_h", "supports");

        // Deliberate FK-violating rows on this temp DB only: missing source_revision rows
        // (LEFT JOIN NULL -> 'unknown'), orphan evidence link, and dangling head_revision link.
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        add_ev("ev_w4", "srev_missing_1");
        add_ev("ev_w5", "srev_missing_2");
        add_link("ev_w4", "k_well", "rev_k_well_h", "supports");
        add_link("ev_w5", "k_well", "rev_k_well_h", "supports");
        add_link("ev_missing_ev", "k_corr", "rev_k_corr_h", "supports");
        add_link("ev_d1", "k_dangling", "rev_missing_head", "supports");
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

        let summary = summary_for_workbench(conn).unwrap();
        let legacy = legacy_summary_for_workbench(conn);
        assert_eq!(summary, legacy, "all summary fields must match legacy SQL");
        assert_eq!(summary.as_object().unwrap().len(), 12);
        assert_eq!(summary["grounding"]["single_source"], serde_json::json!(2));
        assert_eq!(summary["grounding"]["corroborated"], serde_json::json!(1));
        assert_eq!(
            summary["grounding"]["well_corroborated"],
            serde_json::json!(1)
        );
        assert_eq!(summary["single_source"], serde_json::json!(2));
        assert_eq!(summary["corroborated"], serde_json::json!(1));
        assert_eq!(summary["well_corroborated"], serde_json::json!(1));
        assert_eq!(summary["unsupported"], serde_json::json!(1));
        assert_eq!(summary["active_total"], serde_json::json!(5));
        assert_eq!(summary["active_assertions"], serde_json::json!(4));
        assert_eq!(summary["external_untrusted"], serde_json::json!(1));
        assert_eq!(summary["external_untrusted_active"], serde_json::json!(1));
        assert_eq!(summary["evidence_links_total"], serde_json::json!(16));
        assert_eq!(summary["evidence_links"], serde_json::json!(16));
        assert_eq!(summary["supports_links_total"], serde_json::json!(15));
    }
}
