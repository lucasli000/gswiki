use super::*;

/// True when the failure is SQLite refusing a write on a read-only connection.
pub(super) fn is_readonly_error(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::Sqlite(rusqlite::Error::SqliteFailure(code, _))
            if code.code == rusqlite::ErrorCode::ReadOnly
    )
}

/// 全量文档的共享引用（进程内多查询复用，避免重复加载）。
pub(super) type SharedDocuments = std::sync::Arc<BTreeMap<KnowledgeId, SearchDocument>>;
pub(super) type DocumentsCache =
    std::sync::Mutex<std::collections::HashMap<String, SharedDocuments>>;

/// 进程级文档缓存：库路径+index_commit → 全量文档（Arc 共享，避免重复加载）。
pub(super) fn documents_cache() -> &'static DocumentsCache {
    static CACHE: std::sync::OnceLock<DocumentsCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(super) fn ablated(name: &str) -> bool {
    std::env::var(ABLATION_ENV)
        .map(|value| {
            value
                .split(',')
                .map(|item| item.trim().to_ascii_lowercase())
                .any(|item| item == name)
        })
        .unwrap_or(false)
}

/// Canonical description of the active ablation, for cache keys and run manifests.
pub fn ablation_description() -> String {
    let mut names = Vec::new();
    for name in [
        "base",
        "trust",
        "interference",
        "context",
        "spread",
        "readability",
        "title",
        "authority",
    ] {
        if ablated(name) {
            names.push(name.to_owned());
        }
    }
    names.join(",")
}

/// Batch the shared multipliers into two IN queries per chunk of candidates.
///
/// These were three single-row queries per candidate: a fresh query on a dense corpus
/// issued thousands of SQL round trips inside one search request.
pub(super) fn prefetch_adjustments(
    store: &Store,
    fused: &[FusedCandidate],
    query: &str,
) -> Result<std::collections::HashMap<String, f64>> {
    let mut adjustments: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let ids: Vec<&str> = fused
        .iter()
        .map(|candidate| candidate.knowledge_id.as_str())
        .collect();
    for chunk in ids.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let bound: Vec<&dyn rusqlite::ToSql> =
            chunk.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        if let Ok(mut statement) = store.connection().prepare(&format!(
            "SELECT knowledge_id, kind, summary, title FROM canonical_search_document WHERE knowledge_id IN ({placeholders})"
        )) {
            if let Ok(rows) = statement.query_map(rusqlite::params_from_iter(bound.clone()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    readability_value(
                        &row.get::<_, String>(1)?,
                        &row.get::<_, String>(2)?,
                    ),
                    title_match_value(&row.get::<_, String>(3)?, query),
                ))
            }) {
                for row in rows.flatten() {
                    let mut factor = row.1 * row.2;
                    if ablated("readability") || ablated("title") {
                        // Recompute with the ablated pieces neutral.
                        factor = 1.0;
                        if !ablated("readability") {
                            factor *= row.1;
                        }
                        if !ablated("title") {
                            factor *= row.2;
                        }
                    }
                    *adjustments.entry(row.0).or_insert(1.0) *= factor;
                }
            }
        }
        if let Ok(mut statement) = store.connection().prepare(&format!(
            "SELECT knowledge_id, authority FROM canonical_signal WHERE knowledge_id IN ({placeholders})"
        )) {
            if let Ok(rows) = statement.query_map(rusqlite::params_from_iter(bound), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            }) {
                for row in rows.flatten() {
                    if let Some(value) = row.1 {
                        if !ablated("authority") {
                            let weight = crate::signal::Authority::parse(&value).weight();
                            *adjustments.entry(row.0).or_insert(1.0) *= weight;
                        }
                    }
                }
            }
        }
    }
    Ok(adjustments)
}

/// Drop candidates that were not valid at the requested instant.
///
/// This is a correctness filter shared by both rankers, not a scoring dimension: a claim
/// that was not true at `valid_at` must not be returned just because its wording matches.
/// An unknown validity window is kept rather than silently dropped.
pub(super) fn filter_valid_window(
    store: &Store,
    fused: Vec<FusedCandidate>,
    query: &QuerySpec,
) -> Result<Vec<FusedCandidate>> {
    let Some(at) = query.valid_at else {
        return Ok(fused);
    };
    let mut kept = Vec::with_capacity(fused.len());
    for candidate in fused {
        // Only a known-invalid claim is dropped; missing time data is not evidence of
        // expiry, but it is also no longer claimed as "valid".
        match crate::signal::validity_at(store, candidate.knowledge_id.as_str(), at) {
            Ok(crate::signal::Validity::Invalid) => {}
            _ => kept.push(candidate),
        }
    }
    Ok(kept)
}

/// Relevance multiplier for objects that actually carry readable text.
///
/// Concept objects are minted from document headings and never receive a body: no
/// summary, no relations, no section link. They are useful as facets but they cannot
/// answer a question, so a result the reader can read ranks above one it cannot.
pub(super) fn readability_value(kind: &str, summary: &str) -> f64 {
    let summary_len = summary.trim().chars().count();
    // A body-less concept is the case this exists for; every other kind keeps full
    // weight so title-only topics and tagged assertions are not punished.
    if kind == "concept" && summary_len < 20 {
        return 0.2;
    }
    match summary_len {
        0 => 0.75,
        1..=19 => 0.85,
        _ => 1.0,
    }
}

/// Map the trust signals already attached to a result onto a caller action.
///
/// Deterministic on purpose: guidance must not depend on a model call, or the same
/// result would come back with different instructions on different days.
pub(super) fn guidance_for(grounding: Option<&str>, usability: Option<f64>) -> String {
    let usability = usability.unwrap_or(0.5);
    match grounding {
        Some("well_corroborated") => "assert: multi-source, cite the object id",
        Some("corroborated") => "assert: corroborated, cite the object id",
        Some("single_source") if usability >= 0.7 => "assert with attribution: single source",
        Some("single_source") => "verify before asserting: single source, low usability",
        Some("unsupported") => "do not assert: no evidence attached, fetch or verify first",
        None => "unrated: integrity not computed, cite the object id",
        Some(_) => "verify before asserting",
    }
    .to_owned()
}

pub(super) fn guidance_with_recall_status(base: String, recall_status: Option<&str>) -> String {
    if recall_status == Some("retired") {
        format!("{base}；历史项，不可作为当前记忆")
    } else {
        base
    }
}

/// Relevance multiplier from how completely the query covers the document title.
///
/// Returns 1.0 when the title is unknown, so objects without a title are not
/// penalised — only objects whose title actually matches are promoted.
pub(super) fn title_match_value(title: &str, query: &str) -> f64 {
    let title = title.to_lowercase();
    if title.trim().is_empty() {
        return 1.0;
    }
    let terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| token.chars().count() >= 2)
        .map(|token| token.to_lowercase())
        .collect();
    if terms.is_empty() {
        return 1.0;
    }
    // Word-boundary match for alphabetic terms: "art" must not match "cart" or "part".
    // CJK has no word spaces, so it keeps substring matching (a character sequence is the
    // word). Prefix matching is kept for stems ("retriev" -> "retrieval").
    let title_tokens: Vec<&str> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let covered = terms
        .iter()
        .filter(|term| {
            if term.chars().any(|c| {
                ('\u{3400}'..='\u{4dbf}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c)
            }) {
                title.contains(term.as_str())
            } else {
                title_tokens
                    .iter()
                    .any(|token| token == term || token.starts_with(term.as_str()))
            }
        })
        .count();
    if covered == terms.len() {
        // Full coverage: exact or near-exact title.
        1.8
    } else if covered * 2 >= terms.len() {
        1.3
    } else {
        1.0
    }
}

/// Build an OR expression from the trigrams of a CJK query.
///
/// FTS5's trigram tokenizer needs three-character tokens, so a long CJK phrase
/// only matches where the entire phrase occurs. Expanding to trigrams sets the
/// recall floor: any three-character overlap is better than an empty page.
pub(super) fn cjk_trigram_expression(query: &str) -> Option<String> {
    let chars: Vec<char> = query
        .chars()
        .filter(|character| {
            ('\u{3400}'..='\u{4dbf}').contains(character)
                || ('\u{4e00}'..='\u{9fff}').contains(character)
        })
        .collect();
    if chars.len() < 3 {
        return None;
    }
    let mut terms: Vec<String> = Vec::new();
    for window in chars.windows(3) {
        let term: String = window.iter().collect();
        if !terms.contains(&term) {
            terms.push(term);
        }
        if terms.len() >= 8 {
            break;
        }
    }
    if terms.is_empty() {
        return None;
    }
    Some(
        terms
            .into_iter()
            .map(|term| format!("\"{term}\""))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

pub(super) fn fuse(records: Vec<CandidateRecord>) -> Vec<FusedCandidate> {
    let mut builders: BTreeMap<KnowledgeId, FusionBuilder> = BTreeMap::new();
    for record in records {
        let Some(revision) = record.revision_id else {
            continue;
        };
        let builder = builders
            .entry(record.knowledge_id.clone())
            .or_insert_with(|| FusionBuilder {
                revision_id: revision.clone(),
                score: 0.0,
                direct_relevance: 0.0,
                match_routes: BTreeSet::new(),
                occurrence_ids: vec![],
            });
        builder.revision_id = revision;
        // Route weight: an FTS token match is stronger evidence than a LIKE
        // substring, and graph neighbours are weaker still. Unweighted RRF let a
        // long document that matched both FTS and LIKE outrank an exact title.
        let route_weight = match record.route.as_str() {
            // 精确匹配优先：name/alias 完全匹配的强信号（R84），
            // route_weight 远高于其他通道，确保精确匹配排最前（RRF 口径）。
            "exact" => 3.0,
            "fts5" => 1.0,
            "like" => 0.4,
            "vector" => 0.9,
            "graph" => 0.5,
            _ => 0.6,
        };
        let contribution = route_weight * (1.0 / (60.0 + f64::from(record.rank) + 1.0));
        builder.score += contribution;
        if matches!(record.route.as_str(), "exact" | "fts5" | "vector") {
            builder.direct_relevance += contribution;
        }
        builder.match_routes.insert(record.route);
        builder.occurrence_ids.push(record.occurrence_id);
    }
    let mut fused: Vec<_> = builders
        .into_iter()
        .map(|(knowledge_id, builder)| {
            let relevance = builder.score;
            FusedCandidate {
                knowledge_id,
                revision_id: builder.revision_id,
                score: relevance,
                relevance,
                direct_relevance: builder.direct_relevance,
                match_routes: builder.match_routes.into_iter().collect(),
                occurrence_ids: builder.occurrence_ids,
            }
        })
        .collect();
    fused.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.knowledge_id.cmp(&b.knowledge_id))
    });
    fused
}

pub(super) fn plan_query(query: &str) -> QueryPlan {
    let mut plan = QueryPlan::default();
    let mut seen = HashSet::new();
    let mut segment = String::new();
    let mut segment_kind = None;
    for character in query.chars() {
        if !character.is_alphanumeric() && !is_cjk(character) {
            flush_segment(&mut segment, &mut segment_kind, &mut plan, &mut seen);
            continue;
        }
        let cjk = is_cjk(character);
        if segment_kind.is_some() && segment_kind != Some(cjk) {
            flush_segment(&mut segment, &mut segment_kind, &mut plan, &mut seen);
        }
        segment_kind = Some(cjk);
        segment.push(character);
    }
    flush_segment(&mut segment, &mut segment_kind, &mut plan, &mut seen);
    plan
}

pub(super) fn flush_segment(
    segment: &mut String,
    kind: &mut Option<bool>,
    plan: &mut QueryPlan,
    seen: &mut HashSet<String>,
) {
    let value = std::mem::take(segment);
    if let (false, Some(cjk)) = (value.is_empty(), *kind) {
        push_segment(&value, cjk, plan, seen);
    }
    *kind = None;
}

pub(super) fn push_segment(
    segment: &str,
    cjk: bool,
    plan: &mut QueryPlan,
    seen: &mut HashSet<String>,
) {
    if !cjk {
        let lowered = segment.to_lowercase();
        let route = if lowered.chars().count() >= 3 {
            "fts"
        } else {
            "like"
        };
        if seen.insert(format!("{route}:{lowered}")) {
            if route == "fts" {
                plan.fts_terms.push(lowered);
            } else {
                plan.like_terms.push(lowered);
            }
        }
        return;
    }
    let chars: Vec<char> = segment.chars().collect();
    if chars.len() < 3 {
        if seen.insert(format!("like:{segment}")) {
            plan.like_terms.push(segment.into());
        }
    } else if chars.len() <= 8 {
        if seen.insert(format!("fts:{segment}")) {
            plan.fts_terms.push(segment.into());
        }
    } else {
        for index in 0..=chars.len() - 3 {
            let term: String = chars[index..index + 3].iter().collect();
            if seen.insert(format!("fts:{term}")) {
                plan.fts_terms.push(term);
            }
            if plan.fts_terms.len() >= 12 {
                break;
            }
        }
        let tail: String = chars[chars.len() - 3..].iter().collect();
        if seen.insert(format!("fts:{tail}")) {
            plan.fts_terms.push(tail);
        }
    }
}

pub(super) fn is_cjk(c: char) -> bool {
    ('\u{3400}'..='\u{4dbf}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c)
}

/// [修改内容→影响范围→验证方式]
/// 双引号包裹并转义内部双引号 → 生成纯字面量 FTS5 短语，用户输入里的 AND/OR/NEAR/*/-/( ) 不再当语法解析
/// → 由特殊字符查询单测与 reference SQL 对比测试验证。
pub(super) fn fts_phrase_literal(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// [修改内容→影响范围→验证方式]
/// 为 name/alias 精确匹配构造 trigram 可见的 FTS 预筛短语；trim 后 <3 码点返回 None 走原全扫回退
/// → 仅用于 exact_name_alias_candidates 候选预筛 → 由 alias-only、短别名、特殊字符一致性单测验证。
pub(super) fn exact_match_prefilter(query_text: &str) -> Option<String> {
    let query = query_text.trim();
    if query.chars().count() < 3 {
        return None;
    }
    Some(fts_phrase_literal(query))
}

pub(super) fn normalize_bm25(value: f64) -> f64 {
    let raw = -value;
    if raw <= 0.0 {
        0.3
    } else {
        0.3 + 0.7 * raw / (raw + 1.0)
    }
}

/// Derive a human title and a short summary from claim text.
///
/// Strips a leading `[A > B > C]` breadcrumb and uses its leaf as the title,
/// keeping the surrounding provenance out of the title slot. Documents then rank
/// by their own heading instead of by which file they came from.
/// Remove a leading `[Doc > Section > Leaf]` breadcrumb from searchable claim text.
///
/// Canonical keeps the original claim (history is not rewritten); the projection drops
/// the structural prefix so it cannot masquerade as content.
pub(super) fn strip_breadcrumb(claim: &str) -> String {
    let trimmed = claim.trim_start();
    let Some(rest) = trimmed.strip_prefix('[') else {
        return claim.to_owned();
    };
    let Some(end) = rest.find(']') else {
        return claim.to_owned();
    };
    if end > 300 {
        return claim.to_owned();
    }
    let body = rest[end + 1..].trim_start_matches(['\n', '\r']);
    if body.trim().is_empty() {
        return claim.to_owned();
    }
    body.to_owned()
}

pub(super) fn readable_title(claim: &str) -> (String, String) {
    // A title is one line. Claim text that opens with a heading followed by
    // metadata would otherwise put the whole preamble in the title slot.
    let first_line = claim
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let trimmed = first_line;
    let (title, body) = if let Some(rest) = trimmed.strip_prefix('[') {
        match rest.find(']') {
            Some(end) if end <= 300 => {
                let path = &rest[..end];
                let leaf = path
                    .split('>')
                    .map(str::trim)
                    .rfind(|segment| !segment.is_empty())
                    .unwrap_or("");
                let body = rest[end + 1..].trim_start();
                if leaf.is_empty() {
                    (clip(trimmed, 80), trimmed)
                } else {
                    (clip(leaf, 80), body)
                }
            }
            _ => (clip(trimmed, 80), trimmed),
        }
    } else {
        (clip(trimmed, 80), trimmed)
    };
    let title = title.trim_start_matches('#').trim().to_owned();
    let title = if title.is_empty() {
        clip(trimmed, 80)
    } else {
        title
    };
    (title, clip(body, 512))
}

/// Condense claim text into a readable result excerpt.
///
/// Exported claim text carries markdown emphasis, link-only bullet lists, code
/// fence fragments and a metadata preamble. None of that reads as a summary, so
/// it is skipped line by line and the first real prose is kept.
/// Clean reading context for one knowledge object.
pub(super) struct SectionContext {
    pub(super) content: String,
    /// Heading this body belongs to, when the source recorded one. Used as the readable
    /// title of an imported claim instead of the breadcrumb that used to be embedded in
    /// the claim text itself.
    pub(super) heading: Option<String>,
}

/// Section bodies keyed by heading, used to summarise heading-derived concepts.
///
/// When a heading appears more than once the longest body wins: it carries the most
/// usable prose, and any of them describes the same named thing.
pub(super) fn load_heading_context(
    transaction: &rusqlite::Transaction<'_>,
) -> Result<std::collections::HashMap<String, SectionContext>> {
    let mut statement = transaction.prepare(
        "SELECT heading, content FROM (
             SELECT TRIM(heading) AS heading, content FROM canonical_document_section
             WHERE TRIM(COALESCE(heading,'')) <> '' AND LENGTH(TRIM(content)) >= 40
             UNION ALL
             SELECT TRIM(heading), content FROM canonical_imported_section
             WHERE TRIM(heading) <> '' AND LENGTH(TRIM(content)) >= 40
         )",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut map: std::collections::HashMap<String, SectionContext> =
        std::collections::HashMap::new();
    for row in rows {
        let (heading, content) = row?;
        match map.get(&heading) {
            Some(existing) if existing.content.len() >= content.len() => {}
            _ => {
                map.insert(
                    heading.clone(),
                    SectionContext {
                        content,
                        heading: Some(heading),
                    },
                );
            }
        }
    }
    Ok(map)
}

pub(super) fn load_section_context(
    transaction: &rusqlite::Transaction<'_>,
) -> Result<std::collections::HashMap<String, SectionContext>> {
    // Imported source documents plus legacy document sections: both are bodies a
    // reader can actually read, and either can be the text behind a claim.
    let mut statement = transaction.prepare(
        "SELECT knowledge_id, heading, content FROM (
             SELECT knowledge_id, heading, content FROM canonical_document_section
             WHERE knowledge_id IS NOT NULL
             UNION ALL
             SELECT knowledge_id, heading, content FROM canonical_imported_section
         )",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut map = std::collections::HashMap::new();
    for row in rows {
        let (knowledge_id, heading, content) = row?;
        map.entry(knowledge_id).or_insert(SectionContext {
            content,
            heading: heading.filter(|heading| !heading.trim().is_empty()),
        });
    }
    Ok(map)
}

pub(super) fn clean_excerpt(claim: &str) -> String {
    // Drop a leading `[Doc > Section]` breadcrumb so it never reaches the card.
    let claim = {
        let trimmed = claim.trim_start();
        match trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.find(']').map(|end| (rest, end)))
        {
            Some((rest, end)) if end <= 300 => rest[end + 1..].trim_start(),
            _ => trimmed,
        }
    };
    let mut prose: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut code_seen = false;
    for raw in claim.lines() {
        let line = raw.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            code_seen = true;
            continue;
        }
        if in_fence {
            continue;
        }
        if line.is_empty() {
            if !prose.is_empty() {
                break;
            }
            continue;
        }
        // Headings, horizontal rules and table rows are structure, not prose.
        if line.starts_with('#') || line.starts_with("---") || line.starts_with('|') {
            continue;
        }
        // `key: value` metadata and `[label]` markers.
        if let Some((key, _)) = line.split_once(':') {
            let key = key.trim();
            if !key.is_empty()
                && key.chars().count() <= 24
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ')
            {
                continue;
            }
        }
        if line.starts_with('[') && line.ends_with(']') {
            continue;
        }
        // Bullet lists that are only links add no meaning once links are stripped.
        let stripped = line.trim_start_matches(['-', '*', '>', ' ']);
        if stripped.starts_with('[') || stripped.contains("](http") {
            let without_links = strip_links(stripped);
            if without_links.trim().is_empty() {
                continue;
            }
        }
        prose.push(strip_links(line));
        if prose.len() >= 3 {
            break;
        }
    }
    let joined = prose.join(" ");
    let condensed = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if condensed.is_empty() {
        if code_seen {
            return "[代码片段]".to_owned();
        }
        return String::new();
    }
    clip(&condensed, 240)
}

/// Replace `[text](url)` with `text` and bare URLs with a marker.
pub(super) fn strip_links(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('[') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(close) = after.find(']') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let label = &after[..close];
        let tail = &after[close + 1..];
        if let Some(inner) = tail.strip_prefix('(') {
            if let Some(end) = inner.find(')') {
                out.push_str(label);
                rest = &inner[end + 1..];
                continue;
            }
        }
        out.push_str(&rest[start..start + 1 + close + 1]);
        rest = tail;
    }
    out.push_str(rest);
    // Bare URLs are noise in a card.
    out.split_whitespace()
        .filter(|token| !token.starts_with("http"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Write one object into the incremental search index.
///
/// Shared with the outbox worker. The original inline version read untyped JSON keys
/// (`payload["name"]`) that a serde-tagged `CanonicalPayload` does not expose, so every
/// incrementally indexed object was stored with an empty title and summary while the full
/// rebuild produced readable rows. Going through the typed payload keeps both paths equal.
pub(crate) fn index_object(
    connection: &Connection,
    knowledge_id: &str,
    commit_seq: i64,
) -> Result<()> {
    let (revision_id, kind, payload_json): (String, String, String) = connection.query_row(
        "SELECT kr.revision_id, ko.kind, kr.payload_json
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.knowledge_id = ?1 AND ko.state = 'active'",
        [knowledge_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let document = document_from_payload(
        KnowledgeId::from_value(knowledge_id).map_err(EngineError::InvalidData)?,
        RevisionId::from_value(revision_id).map_err(EngineError::InvalidData)?,
        kind,
        serde_json::from_str(&payload_json)?,
        None,
        &std::collections::HashMap::new(),
    )?;
    connection.execute(
        "INSERT INTO canonical_search_document(
            knowledge_id, revision_id, kind, title, summary, search_text, commit_seq
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(knowledge_id) DO UPDATE SET
            revision_id = excluded.revision_id,
            kind = excluded.kind,
            title = excluded.title,
            summary = excluded.summary,
            search_text = excluded.search_text,
            commit_seq = excluded.commit_seq",
        params![
            document.knowledge_id.as_str(),
            document.revision_id.as_str(),
            document.kind,
            document.title,
            document.summary,
            document.search_text,
            commit_seq
        ],
    )?;
    connection.execute(
        "DELETE FROM canonical_search_fts WHERE knowledge_id = ?1",
        [knowledge_id],
    )?;
    connection.execute(
        "INSERT INTO canonical_search_fts(content, knowledge_id, revision_id) VALUES (?1, ?2, ?3)",
        params![
            document.search_text,
            document.knowledge_id.as_str(),
            document.revision_id.as_str()
        ],
    )?;
    Ok(())
}

pub(super) fn document_from_payload(
    knowledge_id: KnowledgeId,
    revision_id: RevisionId,
    kind: String,
    payload: CanonicalPayload,
    context: Option<&SectionContext>,
    heading_context: &std::collections::HashMap<String, SectionContext>,
) -> Result<SearchDocument> {
    let (title, summary, search_text) = match payload {
        CanonicalPayload::Concept {
            name,
            aliases,
            summary,
        } => {
            // The payload usually has no summary: a concept is minted from a heading.
            // Fall back to the body under that heading so the reader shows prose
            // instead of "this revision has no summary".
            let summary = if summary.trim().is_empty() {
                heading_context
                    .get(name.trim())
                    .map(|section| clean_excerpt(&section.content))
                    .unwrap_or_default()
            } else {
                summary
            };
            let text = format!("{name} {} {summary}", aliases.join(" "));
            (name, summary, text)
        }
        CanonicalPayload::Topic { name, description } => {
            let description = if description.trim().is_empty() {
                heading_context
                    .get(name.trim())
                    .map(|section| clean_excerpt(&section.content))
                    .unwrap_or_default()
            } else {
                description
            };
            let text = format!("{name} {description}");
            (name, description, text)
        }
        CanonicalPayload::Assertion(assertion) => {
            if let Some(claim) = assertion.claim_text {
                // Claim text often opens with a flattened breadcrumb such as
                // `[Doc > Section > Leaf]`. Two problems: used raw as the title it makes
                // every passage from a document share the same prefix, and left in the
                // searchable text it duplicates the section heading — so a query that is
                // that heading matches verbatim, and evaluation cannot tell retrieval
                // from title echo. Keep the breadcrumb in Canonical (history) but not in
                // the derived index.
                let searchable = strip_breadcrumb(&claim);
                let (fallback_title, _body) = readable_title(&searchable);
                let title = context
                    .and_then(|section| section.heading.clone())
                    .filter(|heading| !heading.trim().is_empty())
                    .unwrap_or(fallback_title);
                // Prefer reconstructed document prose; fall back to the claim.
                let summary = match context {
                    Some(section) => clean_excerpt(&section.content),
                    None => clean_excerpt(&searchable),
                };
                let text = searchable;
                (title, summary, text)
            } else if let Some(relation) = assertion.relation {
                let literals = relation
                    .participants
                    .iter()
                    .map(|participant| match &participant.target {
                        gswiki_domain::ParticipantTarget::Knowledge { id, .. } => id.to_string(),
                        gswiki_domain::ParticipantTarget::Literal { value, .. } => value.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let title = relation.predicate_id.clone();
                let summary = format!("{} {literals}", relation.predicate_id);
                (title, summary.clone(), summary)
            } else {
                return Err(EngineError::InvalidData(
                    "assertion has no searchable payload".into(),
                ));
            }
        }
        CanonicalPayload::Procedure(payload) => {
            let mut lines = Vec::new();
            if !payload.preconditions.is_empty() {
                lines.push(format!("前置条件：{}", payload.preconditions.join("；")));
            }
            for (index, step) in payload.steps.iter().enumerate() {
                let expected = step
                    .expected_state
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| format!("（预期：{value}）"))
                    .unwrap_or_default();
                lines.push(format!(
                    "{}. {}：{}{}",
                    index + 1,
                    step.name,
                    step.instruction,
                    expected
                ));
            }
            if lines.is_empty() {
                lines.push(payload.title.clone());
            }
            let summary = lines.join("\n");
            let steps_text = payload
                .steps
                .iter()
                .map(|step| {
                    format!(
                        "{} {} {}",
                        step.name,
                        step.instruction,
                        step.expected_state.as_deref().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            let search_text = format!(
                "{} {} {} {} {} {}",
                payload.title,
                payload.trigger_signals.join(" "),
                payload.preconditions.join(" "),
                steps_text,
                payload.divergence_rules.join(" "),
                payload.verifier_ref.as_deref().unwrap_or("")
            );
            (payload.title, summary, search_text)
        }
        CanonicalPayload::Policy(payload) => {
            let search_text = format!(
                "{} {} {}",
                payload.title, payload.condition, payload.statement
            );
            (payload.title, payload.statement, search_text)
        }
        CanonicalPayload::Episode(payload) => {
            let outcome = match payload.outcome {
                gswiki_domain::EpisodeOutcome::Success => "success",
                gswiki_domain::EpisodeOutcome::Failure => "failure",
                gswiki_domain::EpisodeOutcome::Corrected => "corrected",
            };
            let summary = if payload.key_actions_summary.is_empty() {
                payload.task_signature.clone()
            } else {
                payload.key_actions_summary.join("\n")
            };
            let search_text = format!(
                "{} {} {} {}",
                payload.task_signature,
                outcome,
                payload.key_actions_summary.join(" "),
                payload.root_cause_class.as_deref().unwrap_or("")
            );
            (payload.task_signature, summary, search_text)
        }
        CanonicalPayload::FailurePattern(payload) => {
            let summary = format!("{}\n纠正：{}", payload.bad_outcome, payload.correction);
            let search_text = format!(
                "{} {} {} {} {} {}",
                payload.title,
                payload.match_signature,
                payload.precondition,
                payload.bad_outcome,
                payload.correction,
                payload.root_cause_class.as_deref().unwrap_or("")
            );
            (payload.title, summary, search_text)
        }
        CanonicalPayload::Inquiry(payload) => {
            let search_text = format!("{} {}", payload.question, payload.trigger_signals.join(" "));
            (payload.question.clone(), payload.question, search_text)
        }
    };
    Ok(SearchDocument {
        knowledge_id,
        revision_id,
        kind,
        title,
        summary,
        search_text,
    })
}
