//! Retrieval evaluation.
//!
//! Every ranking change before this was unverifiable. A measurement attempt on
//! document titles scored 18/18 for both the baseline and a reranked variant —
//! the queries were degenerate, not the method. Without labelled queries there is
//! no way to tell an improvement from noise, so this module exists before any
//! rerank or ranking tuning happens.
//!
//! Seed queries are generated from the projection: a document's title should
//! retrieve that document's topic. That is a weak label but an honest one — it
//! tests the actual pipeline rather than a hand-tuned subset — and it is
//! recorded with its origin so a curated set can replace it later.

use crate::{EngineError, Result, SearchService, Store};
use gswiki_domain::QuerySpec;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::Digest;

/// How a labelled query was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryOrigin {
    /// Derived from a document title and its topic.
    DocumentTitle,
    /// Written by a person.
    Curated,
}

impl QueryOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DocumentTitle => "document_title",
            Self::Curated => "curated",
        }
    }
}

/// Metrics for one evaluation run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalMetrics {
    pub run_id: String,
    pub variant: String,
    pub queries: u32,
    pub recall_at_5: f64,
    pub recall_at_10: f64,
    /// 修正口径 recall@5/10（同题 concept 也算命中，R90）。
    #[serde(default)]
    pub recall_relaxed_at_5: f64,
    #[serde(default)]
    pub recall_relaxed_at_10: f64,
    pub mrr: f64,
    pub ndcg_at_10: f64,
    /// Queries where the expected object never appeared at all.
    pub misses: u32,
    /// Share of the top-5 results that carry readable body text.
    ///
    /// Relevance alone can be gamed by returning empty concept rows; this says whether
    /// the reader could actually read what ranked.
    #[serde(default)]
    pub top5_body_rate: f64,
    /// Grounding of the top-5 results, counted per result: `unrated` when integrity has
    /// not computed a state. A ranker that surfaces unsupported claims is weaker even if
    /// its recall is equal.
    #[serde(default)]
    pub grounding_distribution: std::collections::BTreeMap<String, u64>,
    /// Queries whose search call failed. They stay in the denominator as misses: a run
    /// where retrieval starts failing must not look better.
    #[serde(default)]
    pub failures: u32,
    /// Share of evaluated queries whose expected document contains the query verbatim.
    ///
    /// A high rate means the metric is mostly measuring literal matching. It is reported
    /// instead of hidden so a comparison can be read for what it is.
    #[serde(default)]
    pub query_leak_rate: f64,
    /// Definition version for the numbers above: 2 counts proper recall over all
    /// expected documents, uses an IDCG over multiple relevant documents, keeps failed
    /// queries in the denominator and reports the leak rate.
    #[serde(default)]
    pub metric_version: u32,
    /// Run manifest: what corpus, index, ranker and query set produced these numbers.
    #[serde(default)]
    pub split: String,
    #[serde(default)]
    pub ranker: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub corpus_commit: u64,
    #[serde(default)]
    pub index_commit: u64,
    #[serde(default)]
    pub index_version: String,
    #[serde(default)]
    pub eval_set_hash: String,
    #[serde(default)]
    pub config_hash: String,
    /// Ablated signals for this run, empty for a normal run.
    #[serde(default)]
    pub ablation: String,
}

/// The comparison set is frozen once, then never regenerated: an A/B run is only
/// meaningful against the same queries, and every reseed makes earlier numbers
/// incomparable to later ones.
pub const FROZEN_SPLIT: &str = "frozen";
/// Title-echo regression floor. Kept in its own split: it is degenerate by construction,
/// so it must not be mixed into the leak-free hard set's metrics.
pub const FLOOR_SPLIT: &str = "floor";

/// Truthful retrieval channel: "hybrid" only when an embedder is configured **and**
/// vector units exist. The old label was inferred from configuration alone, so a run
/// with an unusable semantic channel still advertised itself as hybrid (audit RAG-5).
pub fn channel_name(store: &Store, has_embedder: bool) -> &'static str {
    if !has_embedder {
        return "lexical";
    }
    let units: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM canonical_vector_unit", [], |row| {
            row.get(0)
        })
        .unwrap_or(0);
    if units > 0 {
        "hybrid"
    } else {
        "lexical"
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SeedReport {
    pub frozen: u64,
    pub floor: u64,
    /// Hard queries dropped because their expected document contains the query verbatim.
    pub dropped_leaky: u64,
    /// True when the derived index was rebuilt/fresh before the leak check.
    pub indexed: bool,
}

/// Seed the labelled set from the reading projection.
///
/// Two origins with different difficulty:
///
/// - **section heading → its claim**: the heading rarely repeats the document
///   title, so this tests retrieval rather than title echo.
/// - **document title → its topic**: easy by construction and kept only as a
///   regression floor. When this drops, the pipeline is broken, not merely worse.
///
/// The first attempt at this used titles alone and scored recall@5 = 1.0 for both
/// baseline and treatment. Perfect scores from a degenerate set are worse than no
/// measurement, so the set now contains mostly the harder origin.
///
/// The set is written to the `frozen` split. Replacing a frozen set requires `force`:
/// silently reseeding would invalidate every recorded comparison while looking like a
/// routine maintenance command.
pub fn seed(store: &mut Store, limit: u32, force: bool) -> Result<SeedReport> {
    let frozen: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_eval_query WHERE split=?1",
        [FROZEN_SPLIT],
        |row| row.get(0),
    )?;
    if frozen > 0 && !force {
        return Err(EngineError::InvalidState(format!(
            "the eval set is frozen ({frozen} queries); reseeding would invalidate every \
             recorded run. Pass force to replace it deliberately"
        )));
    }
    // The leak check needs the derived index to be current; a stale index would let a
    // leaked query pass or drop a clean one.
    let indexed = SearchService::new(store).ensure_index().is_ok();
    // `train` rows came from this same generator before the split was frozen.
    store.connection().execute(
        "DELETE FROM canonical_eval_query WHERE split IN ('train', ?1, ?2)",
        rusqlite::params![FROZEN_SPLIT, FLOOR_SPLIT],
    )?;
    let now = chrono::Utc::now().to_rfc3339();
    let mut frozen_inserted = 0_u64;
    let mut floor_inserted = 0_u64;
    let mut dropped_leaky = 0_u64;
    let transaction = store.connection().unchecked_transaction()?;
    {
        let mut insert = transaction.prepare(
            "INSERT OR REPLACE INTO canonical_eval_query(
                query_id, query, expected_ids, split, note, created_at
             ) VALUES (?1,?2,?3,?4,?5,?6)",
        )?;
        // Floor queries are title echo by construction. If a document title happens to
        // equal a hard query's text, the query id collides and REPLACE would move the
        // frozen row into the floor split. Never overwrite an existing query with a floor.
        let mut insert_floor = transaction.prepare(
            "INSERT OR IGNORE INTO canonical_eval_query(
                query_id, query, expected_ids, split, note, created_at
             ) VALUES (?1,?2,?3,?4,?5,?6)",
        )?;

        // Hard origin A: a legacy projection section heading should retrieve the claim
        // it belongs to.
        //
        // The heading must identify one target. A heading that appears in several
        // documents ("一、概述", "Architecture") cannot be answered by construction:
        // whichever document is returned, the expected object was one specific one.
        // Those queries measured the evaluation set, not the retrieval engine.
        let legacy_rows: Vec<(String, String, String)> = {
            let mut statement = transaction.prepare(
                "SELECT s.heading, s.knowledge_id, d.title
                 FROM canonical_document_section s
                 JOIN canonical_document d ON d.document_id = s.document_id
                 JOIN knowledge_object ko ON ko.knowledge_id = s.knowledge_id
                 WHERE s.knowledge_id IS NOT NULL AND ko.state='active'
                   AND LENGTH(TRIM(s.heading)) >= 4
                   AND TRIM(s.heading) <> d.title
                   AND LENGTH(TRIM(s.content)) >= 60
                   AND (SELECT COUNT(*) FROM canonical_document_section s2
                        WHERE TRIM(s2.heading) = TRIM(s.heading)
                          AND s2.knowledge_id IS NOT NULL) = 1
                 ORDER BY d.quality DESC, s.section_index
                 LIMIT ?1",
            )?;
            let rows = statement.query_map([limit.min(500) as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (heading, knowledge_id, title) in legacy_rows {
            record_hard_query(
                &transaction,
                &mut insert,
                heading.trim(),
                &knowledge_id,
                format!("section heading of `{title}`"),
                &mut frozen_inserted,
                &mut dropped_leaky,
            )?;
        }

        // Hard origin B: imported sections. Modern corpora are imported, not projected
        // from a legacy memory database, so the evaluation set must not depend on the
        // legacy tables existing.
        let imported_rows: Vec<(String, String, String)> = {
            let mut statement = transaction.prepare(
                "SELECT s.heading, s.knowledge_id, s.source_path
                 FROM canonical_imported_section s
                 WHERE s.knowledge_id IS NOT NULL
                   AND LENGTH(TRIM(s.heading)) >= 4
                   AND LENGTH(TRIM(s.content)) >= 60
                   AND (SELECT COUNT(*) FROM canonical_imported_section s2
                        WHERE TRIM(s2.heading) = TRIM(s.heading)
                          AND s2.knowledge_id IS NOT NULL) = 1
                 ORDER BY LENGTH(s.content) DESC
                 LIMIT ?1",
            )?;
            let rows = statement.query_map([limit.min(500) as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (heading, knowledge_id, source) in imported_rows {
            record_hard_query(
                &transaction,
                &mut insert,
                heading.trim(),
                &knowledge_id,
                format!("imported section heading of `{source}`"),
                &mut frozen_inserted,
                &mut dropped_leaky,
            )?;
        }

        // Easy origin: a document title should retrieve its topic. Kept as a floor.
        let mut statement = transaction.prepare(
            "SELECT d.title, ko.knowledge_id
             FROM canonical_document d
             JOIN knowledge_object ko
               ON ko.state='active' AND ko.kind='topic'
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE json_extract(kr.payload_json,'$.value.name') = d.title
               AND LENGTH(TRIM(d.title)) >= 4
             GROUP BY d.title
             LIMIT ?1",
        )?;
        let rows = statement.query_map([(limit / 5).max(10) as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (title, knowledge_id) = row?;
            let query_id = format!(
                "q_{}",
                &hex::encode(sha2::Sha256::digest(title.as_bytes()))[..20]
            );
            insert_floor.execute(params![
                query_id,
                title,
                serde_json::to_string(&vec![knowledge_id]).unwrap_or_else(|_| "[]".into()),
                FLOOR_SPLIT,
                "document title (regression floor; title echo by construction)",
                now
            ])?;
            floor_inserted += 1;
        }
    }
    // Report the committed row counts, not insertion attempts: duplicate query ids are
    // replaced rather than appended, so the attempt counters can exceed the set size.
    let frozen = transaction.query_row(
        "SELECT COUNT(*) FROM canonical_eval_query WHERE split=?1",
        [FROZEN_SPLIT],
        |row| row.get::<_, i64>(0),
    )? as u64;
    let floor = transaction.query_row(
        "SELECT COUNT(*) FROM canonical_eval_query WHERE split=?1",
        [FLOOR_SPLIT],
        |row| row.get::<_, i64>(0),
    )? as u64;
    transaction.commit()?;
    let _ = (frozen_inserted, floor_inserted);
    Ok(SeedReport {
        frozen,
        floor,
        dropped_leaky,
        indexed,
    })
}

/// Record one hard query unless it leaks into its own answer.
#[allow(clippy::too_many_arguments)]
fn record_hard_query(
    transaction: &rusqlite::Transaction<'_>,
    insert: &mut rusqlite::Statement<'_>,
    query: &str,
    knowledge_id: &str,
    note: String,
    frozen_inserted: &mut u64,
    dropped_leaky: &mut u64,
) -> Result<()> {
    if query.chars().count() < 4 {
        return Ok(());
    }
    // Front-matter and metadata lines are not queries a user would type.
    if looks_like_metadata(query) || is_structural_heading(query) {
        return Ok(());
    }
    let query_id = format!(
        "q_{}",
        &hex::encode(sha2::Sha256::digest(query.as_bytes()))[..20]
    );
    // Every object derived from this section is a correct answer. The same heading
    // yields a concept and a claim; counting only the claim marked a correct concept hit
    // as a miss. A concept without a summary is hollow, so only body-bearing ones count.
    let mut expected = vec![knowledge_id.to_owned()];
    let mut related = transaction.prepare(
        "SELECT ko.knowledge_id FROM knowledge_object ko
         JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
         WHERE ko.state='active'
           AND json_extract(kr.payload_json,'$.value.name') = ?1
           AND LENGTH(TRIM(COALESCE(json_extract(kr.payload_json,'$.value.summary'),''))) >= 20
         LIMIT 4",
    )?;
    let rows = related.query_map([query], |row| row.get::<_, String>(0))?;
    for related_id in rows.flatten() {
        if !expected.contains(&related_id) {
            expected.push(related_id);
        }
    }
    drop(related);
    // A query that appears verbatim in its expected answer measures string matching, not
    // retrieval. Drop it instead of polluting the set.
    if expected_contains_query(transaction, &expected, query)? {
        *dropped_leaky += 1;
        return Ok(());
    }
    insert.execute(params![
        query_id,
        query,
        serde_json::to_string(&expected).unwrap_or_else(|_| "[]".into()),
        FROZEN_SPLIT,
        note,
        chrono::Utc::now().to_rfc3339()
    ])?;
    *frozen_inserted += 1;
    Ok(())
}

/// Whether any expected document's indexed text contains the query verbatim.
fn expected_contains_query(
    transaction: &rusqlite::Transaction<'_>,
    expected: &[String],
    query: &str,
) -> Result<bool> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() || expected.is_empty() {
        return Ok(false);
    }
    let placeholders = vec!["?"; expected.len()].join(",");
    let sql = format!(
        "SELECT search_text FROM canonical_search_document WHERE knowledge_id IN ({placeholders})"
    );
    let mut statement = transaction.prepare(&sql)?;
    let bound: Vec<&dyn rusqlite::ToSql> = expected
        .iter()
        .map(|id| id as &dyn rusqlite::ToSql)
        .collect();
    let rows = statement.query_map(rusqlite::params_from_iter(bound), |row| {
        row.get::<_, String>(0)
    })?;
    for row in rows {
        if row?.to_lowercase().contains(&needle) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Add a curated query by hand.
pub fn add_query(
    store: &Store,
    query: &str,
    expected_ids: &[String],
    note: Option<&str>,
) -> Result<String> {
    if query.trim().chars().count() < 2 {
        return Err(EngineError::InvalidData("query is too short".into()));
    }
    if expected_ids.is_empty() {
        return Err(EngineError::InvalidData(
            "expected_ids must contain at least one id".into(),
        ));
    }
    let query_id = format!(
        "q_{}",
        &hex::encode(sha2::Sha256::digest(query.as_bytes()))[..20]
    );
    store.connection().execute(
        "INSERT OR REPLACE INTO canonical_eval_query(
            query_id, query, expected_ids, split, note, created_at
         ) VALUES (?1,?2,?3,'curated',?4,?5)",
        params![
            query_id,
            query.trim(),
            serde_json::to_string(expected_ids).unwrap_or_else(|_| "[]".into()),
            note,
            chrono::Utc::now().to_rfc3339()
        ],
    )?;
    Ok(query_id)
}

#[derive(Debug, Clone)]
struct EvalQuery {
    query: String,
    expected: Vec<String>,
}

pub fn queries(store: &Store, split: Option<&str>) -> Result<Vec<serde_json::Value>> {
    let mut statement = store.connection().prepare(
        "SELECT query_id, query, expected_ids, split, note FROM canonical_eval_query
         WHERE (?1='' OR split=?1) ORDER BY split, query LIMIT 500",
    )?;
    let rows = statement.query_map([split.unwrap_or("")], |row| {
        Ok(serde_json::json!({
            "query_id": row.get::<_, String>(0)?,
            "query": row.get::<_, String>(1)?,
            "expected_ids": row.get::<_, String>(2)?,
            "split": row.get::<_, String>(3)?,
            "note": row.get::<_, Option<String>>(4)?
        }))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn load_queries(store: &Store, split: &str) -> Result<Vec<EvalQuery>> {
    let mut statement = store.connection().prepare(
        "SELECT query, expected_ids FROM canonical_eval_query
             WHERE split=?1 ORDER BY query_id LIMIT 500",
    )?;
    let rows = statement.query_map([split], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut queries = Vec::new();
    for row in rows {
        let (query, expected_json) = row?;
        let expected: Vec<String> = serde_json::from_str(&expected_json).unwrap_or_default();
        if expected.is_empty() {
            continue;
        }
        queries.push(EvalQuery { query, expected });
    }
    Ok(queries)
}

/// Share of expected documents retrieved inside the top `k`.
fn recall_at(ranked: &[String], expected: &[String], k: usize) -> f64 {
    if expected.is_empty() {
        return 0.0;
    }
    let hits = expected
        .iter()
        .filter(|id| ranked.iter().take(k).any(|ranked_id| ranked_id == *id))
        .count();
    hits as f64 / expected.len() as f64
}

/// 修正口径 recall@k：expected id 精确命中，或「同题 concept」命中。
/// 同题 concept 与期望 assertion 同义（章节标题≈概念名），也是对题答案——
/// 严格口径把这类命中判为未命中，低估真实精度约一半（R89 实测）。
fn recall_relaxed_at(
    items: &[gswiki_domain::KnowledgeItem],
    query: &str,
    expected: &[String],
    k: usize,
) -> f64 {
    if expected.is_empty() {
        return 0.0;
    }
    let strict = expected.iter().any(|id| {
        items
            .iter()
            .take(k)
            .any(|it| it.knowledge_id.as_str() == id)
    });
    if strict {
        return 1.0;
    }
    // 同题 concept：name 与查询高度重合（相同、查询包含 name、name 包含查询核心）。
    let qnorm = query.trim().to_lowercase();
    if qnorm.is_empty() {
        return 0.0;
    }
    let relaxed = items.iter().take(k).any(|it| {
        if it.kind != gswiki_domain::KnowledgeKind::Concept {
            return false;
        }
        let name = it.title.trim().to_lowercase();
        !name.is_empty() && (name == qnorm || qnorm.contains(&name) || name.contains(&qnorm))
    });
    if relaxed {
        1.0
    } else {
        0.0
    }
}

/// nDCG@k with binary relevance over the full expected set (not just the first hit).
fn ndcg_at(ranked: &[String], expected: &[String], k: usize) -> f64 {
    let dcg: f64 = ranked
        .iter()
        .take(k)
        .enumerate()
        .filter(|(_, id)| expected.contains(id))
        .map(|(index, _)| 1.0 / ((index as f64) + 2.0).log2())
        .sum();
    let ideal = expected.len().min(k);
    let idcg: f64 = (0..ideal)
        .map(|index| 1.0 / ((index as f64) + 2.0).log2())
        .sum();
    if idcg <= 0.0 {
        0.0
    } else {
        dcg / idcg
    }
}

fn first_relevant_rank(ranked: &[String], expected: &[String]) -> Option<usize> {
    expected
        .iter()
        .filter_map(|id| ranked.iter().position(|ranked_id| ranked_id == id))
        .min()
        .map(|position| position + 1)
}

/// Whether an expected document's indexed text contains the query verbatim.
///
/// The seed derives queries from section headings; when the imported claim embeds that
/// heading, the expected text contains the query and the metric rewards literal matching.
fn query_leaks(store: &Store, expected: &[String], query: &str) -> Result<bool> {
    if expected.is_empty() {
        return Ok(false);
    }
    let placeholders = vec!["?"; expected.len()].join(",");
    let bound: Vec<&dyn rusqlite::ToSql> = expected
        .iter()
        .map(|id| id as &dyn rusqlite::ToSql)
        .collect();
    let sql = format!(
        "SELECT search_text FROM canonical_search_document WHERE knowledge_id IN ({placeholders})"
    );
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(false);
    }
    let mut statement = store.connection().prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(bound), |row| {
        row.get::<_, String>(0)
    })?;
    for row in rows {
        if row?.to_lowercase().contains(&needle) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Run the evaluation for one variant.
///
/// Variants are distinguished by whether the semantic channel participates, which
/// is the only ranking switch the engine currently exposes. The variant string is
/// recorded so runs stay comparable.
pub fn run_evaluation(
    store: &mut Store,
    embedder: Option<&dyn crate::model::Embedder>,
    variant: &str,
    split: &str,
    limit: u32,
) -> Result<EvalMetrics> {
    let labelled = load_queries(store, split)?;
    if labelled.is_empty() {
        return Err(EngineError::InvalidData(
            "no labelled queries in this split; run `gswiki eval seed` first".into(),
        ));
    }
    // A run is reproducible only when its inputs are recorded: the query set, the corpus
    // commit, the derived-index commit/version, the ranker and the channel.
    let ranker = crate::search::Ranker::from_env().as_str().to_owned();
    let channel = if embedder.is_some() {
        "hybrid"
    } else {
        "lexical"
    }
    .to_owned();
    let index_version: String = store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key='index_version'",
            [],
            |row| row.get(0),
        )
        .unwrap_or_default();
    let outbox = crate::outbox::OutboxWorker::new(&*store).health()?;
    let eval_set_hash = {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        for query in &labelled {
            hasher.update(query.query.as_bytes());
            hasher.update(b"|");
            hasher.update(query.expected.join(",").as_bytes());
            hasher.update(b"\n");
        }
        hex::encode(hasher.finalize())[..16].to_owned()
    };
    let config_hash = {
        use sha2::Digest;
        let encoded = serde_json::to_vec(&serde_json::json!({
            "ranking_version": crate::search::ranking_version(),
            "index_version": index_version,
            "ranker": ranker,
            "channel": channel,
            "split": split,
            "limit": limit,
            "ablation": crate::search::ablation_description(),
        }))?;
        hex::encode(sha2::Sha256::digest(&encoded))[..16].to_owned()
    };
    let mut evaluated = 0_u32;
    let mut failures = 0_u32;
    let mut leaky = 0_u32;
    let mut recall5 = 0.0_f64;
    let mut recall10 = 0.0_f64;
    let mut relaxed5 = 0.0_f64;
    let mut relaxed10 = 0.0_f64;
    let mut reciprocal = 0.0_f64;
    let mut ndcg = 0.0_f64;
    let mut misses = 0_u32;
    let mut body_hits = 0.0_f64;
    let mut body_slots = 0.0_f64;
    let mut grounding: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    let mut detail = Vec::new();

    for item in labelled.iter().take(limit.max(1) as usize) {
        evaluated += 1;
        if query_leaks(store, &item.expected, &item.query)? {
            leaky += 1;
        }
        let spec = QuerySpec::for_text(&item.query, 10);
        let mut service = SearchService::new(store);
        service = match embedder {
            Some(provider) => service.with_embedder(provider),
            None => service,
        };
        let outcome = match service.search(spec) {
            Ok(outcome) => outcome,
            Err(_) => {
                // A failed search is a miss, not a query that never existed.
                failures += 1;
                misses += 1;
                detail.push(serde_json::json!({
                    "query": item.query,
                    "failed": true
                }));
                continue;
            }
        };
        let ranked: Vec<String> = outcome
            .slice
            .items
            .iter()
            .map(|item| item.knowledge_id.as_str().to_owned())
            .collect();

        // What the reader actually gets: a relevant row with no body is not a usable
        // answer, and an unsupported claim should not be counted as a good result.
        let mut top5_body = 0_u32;
        for entry in outcome.slice.items.iter().take(5) {
            body_slots += 1.0;
            if !entry.summary.trim().is_empty() {
                body_hits += 1.0;
                top5_body += 1;
            }
            let state = entry.grounding.clone().unwrap_or_else(|| "unrated".into());
            *grounding.entry(state).or_insert(0) += 1;
        }

        let first_hit = first_relevant_rank(&ranked, &item.expected);
        if first_hit.is_none() {
            misses += 1;
        }
        recall5 += recall_at(&ranked, &item.expected, 5);
        recall10 += recall_at(&ranked, &item.expected, 10);
        relaxed5 += recall_relaxed_at(&outcome.slice.items, &item.query, &item.expected, 5);
        relaxed10 += recall_relaxed_at(&outcome.slice.items, &item.query, &item.expected, 10);
        reciprocal += first_hit
            .map(|position| 1.0 / position as f64)
            .unwrap_or(0.0);
        ndcg += ndcg_at(&ranked, &item.expected, 10);
        detail.push(serde_json::json!({
            "query": item.query,
            "first_hit_rank": first_hit,
            "returned": ranked.len(),
            "top5_body": top5_body
        }));
    }

    if evaluated == 0 {
        return Err(EngineError::InvalidData(
            "no queries could be evaluated".into(),
        ));
    }
    let divisor = f64::from(evaluated);
    let metrics = EvalMetrics {
        run_id: format!(
            "eval_{}",
            &hex::encode(sha2::Sha256::digest(
                format!(
                    "{variant}-{}",
                    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
                )
                .as_bytes()
            ))[..20]
        ),
        variant: variant.to_owned(),
        queries: evaluated,
        recall_at_5: recall5 / divisor,
        recall_at_10: recall10 / divisor,
        recall_relaxed_at_5: relaxed5 / divisor,
        recall_relaxed_at_10: relaxed10 / divisor,
        mrr: reciprocal / divisor,
        ndcg_at_10: ndcg / divisor,
        misses,
        top5_body_rate: if body_slots > 0.0 {
            body_hits / body_slots
        } else {
            0.0
        },
        grounding_distribution: grounding,
        failures,
        query_leak_rate: f64::from(leaky) / divisor,
        metric_version: 2,
        split: split.to_owned(),
        ranker,
        channel,
        corpus_commit: outbox.canonical_commit,
        index_commit: outbox.watermark,
        index_version,
        eval_set_hash,
        config_hash,
        ablation: crate::search::ablation_description(),
    };
    store.connection().execute(
        "INSERT INTO canonical_eval_run(
            run_id, variant, queries, recall_at_5, recall_at_10, mrr, ndcg_at_10,
            detail_json, created_at, split, ranker, channel, corpus_commit, index_commit,
            index_version, eval_set_hash, config_hash, failures, leak_rate, metric_version,
            ablation, recall_relaxed_at_5, recall_relaxed_at_10
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)",
        params![
            metrics.run_id,
            metrics.variant,
            metrics.queries as i64,
            metrics.recall_at_5,
            metrics.recall_at_10,
            metrics.mrr,
            metrics.ndcg_at_10,
            serde_json::to_string(&detail).unwrap_or_else(|_| "[]".into()),
            chrono::Utc::now().to_rfc3339(),
            metrics.split,
            metrics.ranker,
            metrics.channel,
            metrics.corpus_commit as i64,
            metrics.index_commit as i64,
            metrics.index_version,
            metrics.eval_set_hash,
            metrics.config_hash,
            metrics.failures as i64,
            metrics.query_leak_rate,
            metrics.metric_version as i64,
            metrics.ablation,
            metrics.recall_relaxed_at_5,
            metrics.recall_relaxed_at_10
        ],
    )?;
    Ok(metrics)
}

/// History of evaluation runs, newest first.
pub fn eval_runs(store: &Store, limit: u32) -> Result<Vec<serde_json::Value>> {
    let mut statement = store.connection().prepare(
        "SELECT run_id, variant, queries, recall_at_5, recall_at_10, mrr, ndcg_at_10,
                created_at, split, ranker, channel, corpus_commit, index_commit,
                index_version, eval_set_hash, config_hash, leak_rate, ablation,
                recall_relaxed_at_5, recall_relaxed_at_10
         FROM canonical_eval_run ORDER BY created_at DESC LIMIT ?1",
    )?;
    let rows = statement.query_map([limit.min(100) as i64], |row| {
        Ok(serde_json::json!({
            "run_id": row.get::<_, String>(0)?,
            "variant": row.get::<_, String>(1)?,
            "queries": row.get::<_, i64>(2)?,
            "recall_at_5": row.get::<_, f64>(3)?,
            "recall_at_10": row.get::<_, f64>(4)?,
            "mrr": row.get::<_, f64>(5)?,
            "ndcg_at_10": row.get::<_, f64>(6)?,
            "created_at": row.get::<_, String>(7)?,
            "split": row.get::<_, Option<String>>(8)?,
            "ranker": row.get::<_, Option<String>>(9)?,
            "channel": row.get::<_, Option<String>>(10)?,
            "corpus_commit": row.get::<_, Option<i64>>(11)?,
            "index_commit": row.get::<_, Option<i64>>(12)?,
            "index_version": row.get::<_, Option<String>>(13)?,
            "eval_set_hash": row.get::<_, Option<String>>(14)?,
            "config_hash": row.get::<_, Option<String>>(15)?,
            "leak_rate": row.get::<_, Option<f64>>(16)?,
            "ablation": row.get::<_, Option<String>>(17)?,
            "recall_relaxed_at_5": row.get::<_, Option<f64>>(18)?,
            "recall_relaxed_at_10": row.get::<_, Option<f64>>(19)?
        }))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Front-matter-ish lines that the section extractor sometimes keeps as headings.
fn looks_like_metadata(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    // `key: value` with a short machine-ish key.
    if let Some((key, value)) = lowered.split_once(':') {
        let key = key.trim();
        let value = value.trim();
        if !key.is_empty()
            && key.chars().count() <= 24
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' '))
            && !value.is_empty()
            && value.chars().count() <= 40
        {
            return true;
        }
    }
    // A bare ISO date.
    if lowered.len() == 10 && lowered.chars().filter(|c| *c == '-').count() == 2 {
        return true;
    }
    false
}

/// Headings whose content carries no distinguishing information.
fn is_structural_heading(text: &str) -> bool {
    const GENERIC: &[&str] = &[
        "概述",
        "概要",
        "简介",
        "目录",
        "范围",
        "说明",
        "背景",
        "前言",
        "引言",
        "附录",
        "参考",
        "参考资料",
        "参考链接",
        "总结",
        "小结",
        "其它",
        "其他",
        "结论",
        "overview",
        "introduction",
        "summary",
        "contents",
        "appendix",
        "references",
        "background",
        "architecture",
        "notes",
        "misc",
    ];
    // Strip numbering repeatedly: `1.2 范围` has two numeric segments.
    let mut rest = text.trim().trim_start_matches('#').trim().to_owned();
    loop {
        let mut advanced = false;
        for separator in ['、', '.', ' ', ':', '：'] {
            let Some((head, tail)) = rest.split_once(separator) else {
                continue;
            };
            let head_is_number = !head.is_empty()
                && head
                    .chars()
                    .all(|c| c.is_ascii_digit() || "一二三四五六七八九十".contains(c));
            if head_is_number && !tail.trim().is_empty() {
                rest = tail.trim().to_owned();
                advanced = true;
                break;
            }
        }
        if !advanced {
            break;
        }
    }
    let rest = rest.as_str();
    let lowered = rest.trim().to_lowercase();
    GENERIC.iter().any(|word| lowered == *word)
}

/// Per-query latency over the frozen split.
///
/// This is the measurement a performance budget can gate on: median and p95 of the full
/// search path (candidate generation, ranking, chain persistence), not a microbenchmark
/// of one function.
#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub queries: u32,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub total_ms: f64,
}

pub fn bench(store: &mut Store, variant: &str, split: &str, limit: u32) -> Result<BenchReport> {
    let labelled = load_queries(store, split)?;
    if labelled.is_empty() {
        return Err(EngineError::InvalidData(format!(
            "no labelled queries in split {split}; run eval seed first"
        )));
    }
    let _ = SearchService::new(&mut *store).ensure_index();
    let mut latencies = Vec::new();
    let mut evaluated = 0_u32;
    for label in &labelled {
        let mut service = SearchService::new(&mut *store);
        let spec = QuerySpec::for_text(&label.query, limit);
        let started = std::time::Instant::now();
        let outcome = service.search(spec);
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        if outcome.is_err() {
            continue;
        }
        latencies.push(elapsed);
        evaluated += 1;
    }
    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let pick = |fraction: f64| -> f64 {
        if latencies.is_empty() {
            return 0.0;
        }
        let index = ((latencies.len() as f64 - 1.0) * fraction).round() as usize;
        latencies[index]
    };
    let _ = variant;
    Ok(BenchReport {
        queries: evaluated,
        p50_ms: pick(0.5),
        p95_ms: pick(0.95),
        max_ms: latencies.last().copied().unwrap_or(0.0),
        total_ms: latencies.iter().sum(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_labels_are_stable() {
        assert_eq!(QueryOrigin::Curated.as_str(), "curated");
        assert_eq!(QueryOrigin::DocumentTitle.as_str(), "document_title");
    }

    #[test]
    fn recall_counts_every_expected_document() {
        let ranked: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        let expected: Vec<String> = ["a", "c"].iter().map(|id| (*id).to_owned()).collect();
        // Both expected documents landed, so recall is full even though hit-rate@5 was
        // already 1.0 with only "a" — the old definition could not tell the two apart.
        assert_eq!(recall_at(&ranked, &expected, 5), 1.0);
        assert_eq!(recall_at(&ranked, &expected, 1), 0.5);
        assert_eq!(
            recall_at(&ranked, &["c".to_owned(), "z".to_owned()], 3),
            0.5
        );
    }

    #[test]
    fn ndcg_uses_an_ideal_ranking_over_all_expected() {
        let ranked: Vec<String> = ["a", "b", "c"].iter().map(|id| (*id).to_owned()).collect();
        let expected: Vec<String> = ["a", "c"].iter().map(|id| (*id).to_owned()).collect();
        // One relevant at rank 1 and one at rank 3: perfect ranking would be 1.0, so this
        // must land strictly between 0 and 1 instead of being scored as IDCG=1.
        let value = ndcg_at(&ranked, &expected, 10);
        assert!(value > 0.5 && value < 1.0, "{value}");
        assert_eq!(ndcg_at(&ranked, &expected, 0), 0.0);
    }

    #[test]
    fn first_rank_takes_the_best_position() {
        let ranked: Vec<String> = ["x", "a", "c"].iter().map(|id| (*id).to_owned()).collect();
        assert_eq!(
            first_relevant_rank(&ranked, &["c".to_owned(), "a".to_owned()]),
            Some(2)
        );
        assert_eq!(first_relevant_rank(&ranked, &["zz".to_owned()]), None);
    }

    #[test]
    fn seeded_frozen_queries_do_not_leak_into_their_answers() {
        use crate::{import_docs, CanonicalEngine, CommandControl};
        use gswiki_domain::{CanonicalPayload, KnowledgeId};
        let directory = tempfile::tempdir().unwrap();
        let docs = tempfile::tempdir().unwrap();
        std::fs::write(
            docs.path().join("long.md"),
            "# Long Document\n\nPreamble body that is deliberately long enough for the importer to keep this section in the corpus.\n\n## Alpha Section Heading\n\nThe alpha section explains a mechanism in enough detail to stay in the corpus and be retrieved by its own body terms.\n\n## Beta Section Heading\n\nThe beta section describes another mechanism with a long body so the importer keeps it and the seed can use its heading.\n\n## Gamma Section Heading\n\nThe gamma section carries yet another long body about retrieval quality and evaluation methodology for the corpus.\n",
        )
        .unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        import_docs(&mut store, docs.path(), false).unwrap();
        // A concept with a body can be an additional expected answer for a heading.
        let extra = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                extra,
                CanonicalPayload::Concept {
                    name: "Alpha Section Heading".into(),
                    aliases: vec![],
                    summary: "a body-bearing concept that answers the alpha heading query".into(),
                },
                None,
                CommandControl::new("eval-test", "fixture", "eval-fixture"),
            )
            .unwrap();
        let report = seed(&mut store, 50, true).unwrap();
        assert!(
            report.frozen > 0,
            "fixture must produce hard queries: {report:?}"
        );
        let frozen_queries = queries(&store, Some(FROZEN_SPLIT)).unwrap();
        let transaction = store.connection_mut().unchecked_transaction().unwrap();
        for query in frozen_queries {
            let text = query["query"].as_str().unwrap();
            let ids: Vec<String> =
                serde_json::from_str(query["expected_ids"].as_str().unwrap_or("[]")).unwrap();
            // The invariant the seed enforces: a frozen query is not a substring of its
            // expected answer's searchable text.
            let placeholders = vec!["?"; ids.len()].join(",");
            let sql = format!(
                "SELECT COUNT(*) FROM canonical_search_document
                 WHERE knowledge_id IN ({placeholders})
                   AND instr(lower(search_text), lower(?{})) > 0",
                ids.len() + 1
            );
            let mut bound: Vec<&dyn rusqlite::ToSql> = Vec::new();
            for id in &ids {
                bound.push(id);
            }
            bound.push(&text);
            let leaked: i64 = transaction
                .query_row(&sql, rusqlite::params_from_iter(bound), |row| row.get(0))
                .unwrap_or(0);
            assert_eq!(leaked, 0, "frozen query leaked into its answer: {text}");
        }
    }

    #[test]
    fn a_frozen_eval_set_cannot_be_reseeded_without_force() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_eval_query(query_id,query,expected_ids,split,note,created_at)
                 VALUES ('q_frozen','a frozen query','[]','frozen',NULL,'2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        // Reseeding would silently invalidate every recorded comparison.
        let error = seed(&mut store, 10, false).unwrap_err();
        assert!(matches!(error, EngineError::InvalidState(_)));
        // Force replaces the set deliberately; the empty projection seeds nothing but the
        // old frozen row must be gone, not merged into a half-old, half-new set.
        assert_eq!(seed(&mut store, 10, true).unwrap().frozen, 0);
        let left: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_eval_query WHERE split='frozen' AND query_id='q_frozen'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }
}
