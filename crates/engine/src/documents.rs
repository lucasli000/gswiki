//! Derived reading projection: rebuild documents from the immutable raw import.
//!
//! The legacy memory palace stored knowledge as per-file markdown chunks. The
//! Canonical graph keeps those chunks as assertions so relations can point at
//! them, but a chunk is a storage unit, not a reading unit. This module folds
//! chunks back into documents with ordered sections so a reader sees the
//! original structure instead of a wall of fragments.
//!
//! Everything here is derived and rebuildable; Canonical remains the authority.

use crate::{EngineError, Result, Store};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentSection {
    pub section_index: i64,
    pub heading: String,
    /// Markdown heading depth (1-6). The outline needs it to show hierarchy;
    /// without it every section looks like a top-level chapter.
    #[serde(default = "default_level")]
    pub level: i64,
    pub content: String,
    pub knowledge_id: Option<String>,
}

fn default_level() -> i64 {
    2
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentSummary {
    pub document_id: String,
    pub source_path: String,
    pub title: String,
    pub summary: String,
    pub tags: Vec<String>,
    pub section_count: i64,
    pub char_count: i64,
    pub quality: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentDetail {
    #[serde(flatten)]
    pub document: DocumentSummary,
    pub sections: Vec<DocumentSection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectionSummary {
    pub documents: u64,
    pub sections: u64,
    pub skipped_documents: u64,
}

/// Rebuild the document projection from `legacy_records` chunk rows.
/// Idempotent: replaces the derived tables inside one transaction.
pub fn rebuild_document_projection(store: &mut Store) -> Result<ProjectionSummary> {
    let transaction = store.connection_mut().transaction()?;
    transaction.execute("DELETE FROM canonical_document_section", [])?;
    transaction.execute("DELETE FROM canonical_document", [])?;

    // Collect chunks grouped by source file, preserving chunk order.
    let mut documents: BTreeMap<String, Vec<(i64, String, Option<String>)>> = BTreeMap::new();
    {
        let mut statement = transaction.prepare(
            "SELECT r.raw_json, l.knowledge_id
             FROM legacy_records r
             LEFT JOIN canonical_legacy_link l
               ON l.importer = r.importer AND l.external_id = r.external_id
             WHERE r.importer = 'memory_db_v1'
               AND r.legacy_kind = 'claim'
               AND r.external_id LIKE 'chunks:%'",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (raw_json, knowledge_id) = row?;
            let raw: serde_json::Value = serde_json::from_str(&raw_json)
                .map_err(|e| EngineError::InvalidData(format!("chunk raw json: {e}")))?;
            let Some(file) = raw.get("file").and_then(|v| v.as_str()) else {
                continue;
            };
            let index = raw.get("chunk_idx").and_then(|v| v.as_i64()).unwrap_or(0);
            let content = raw
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            documents
                .entry(file.to_owned())
                .or_default()
                .push((index, content, knowledge_id));
        }
    }

    let mut document_total = 0_u64;
    let mut section_total = 0_u64;
    let mut skipped = 0_u64;
    for (path, mut chunks) in documents {
        chunks.sort_by_key(|(index, _, _)| *index);
        // Chunks are ordered slices of one markdown file. Concatenating them
        // restores the original text; splitting that text on headings restores
        // the real section structure (chunk boundaries are arbitrary).
        let mut full_text = String::new();
        let mut chunk_offsets: Vec<(usize, Option<String>)> = Vec::new();
        let mut chunk_entries: Vec<(usize, String, Option<String>)> = Vec::new();
        for (index, content, knowledge_id) in &chunks {
            if content.trim().is_empty() {
                continue;
            }
            chunk_entries.push((*index as usize, content.clone(), knowledge_id.clone()));
            chunk_offsets.push((full_text.len(), knowledge_id.clone()));
            full_text.push_str(content);
            if !full_text.ends_with('\n') {
                full_text.push('\n');
            }
        }
        if full_text.trim().is_empty() {
            skipped += 1;
            continue;
        }
        let breadcrumbs = breadcrumb_headings(&chunk_entries);
        let labelled = chunk_entries
            .iter()
            .filter(|(_, content, _)| parse_breadcrumb(content).is_some())
            .count();
        let use_breadcrumbs = labelled * 2 > chunk_entries.len();
        let sections = if use_breadcrumbs {
            sections_from_breadcrumbs(&chunk_entries)
        } else {
            split_sections(&full_text, &chunk_offsets)
        };
        let (title, summary, tags) = describe_document(&path, &full_text, &breadcrumbs, &sections);
        if sections.is_empty() {
            skipped += 1;
            continue;
        }
        let char_count: i64 = full_text.chars().count() as i64;
        let quality = classify_quality(&title, &summary, char_count);
        let document_id = stable_document_id(&path);
        let updated_at = chrono::Utc::now().to_rfc3339();

        transaction.execute(
            "INSERT INTO canonical_document(
                document_id, source_path, title, summary, tags,
                section_count, char_count, quality, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                document_id,
                path,
                dedupe_display(&title),
                summary,
                tags.join(" "),
                sections.len() as i64,
                char_count,
                quality,
                updated_at
            ],
        )?;
        for (order, section) in sections.into_iter().enumerate() {
            transaction.execute(
                "INSERT INTO canonical_document_section(
                    document_id, section_index, heading, heading_level, content, knowledge_id
                 ) VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    document_id,
                    order as i64,
                    section.heading,
                    section.level,
                    section.body,
                    section.knowledge_id
                ],
            )?;
            section_total += 1;
        }
        document_total += 1;
    }
    transaction.execute(
        "INSERT INTO canonical_search_meta(key,value) VALUES ('document_projection_version', '1')
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [],
    )?;
    // Reprojection can change retrieval excerpts even when canonical_commit is unchanged.
    // Publish the new projection and its generation in the same commit.
    crate::retrieval::advance_retrieval_generation(&transaction)?;
    transaction.commit()?;
    Ok(ProjectionSummary {
        documents: document_total,
        sections: section_total,
        skipped_documents: skipped,
    })
}

/// Document title: frontmatter `name:` → first markdown heading → file stem.
fn describe_document(
    path: &str,
    full_text: &str,
    breadcrumbs: &[String],
    sections: &[StructuralSection],
) -> (String, String, Vec<String>) {
    let frontmatter = parse_frontmatter(full_text);
    // A numbered subsection such as "3.1.1 筛选错误码" reads as a fragment, not a
    // document title, so fall back to the file name in that case.
    let stem_title = file_stem_title(path);
    let heading_title = first_heading(full_text).filter(|heading| {
        let trimmed = heading.trim();
        let numbered = trimmed
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .count()
            > 0
            && trimmed
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .any(|c| c == '.');
        !numbered
    });
    let mut title = frontmatter
        .get("name")
        .cloned()
        .or(heading_title)
        .or_else(|| breadcrumbs.first().cloned())
        .unwrap_or(stem_title);
    let summary = match frontmatter.get("description") {
        Some(description) if !description.trim().is_empty() => description.clone(),
        _ => outline_summary(&title, sections),
    };
    // Summaries surface in list views; an absolute local path there leaks the
    // operator's directory layout without adding meaning.
    let summary = sanitize_local_paths(&summary);
    let tags = frontmatter
        .get("tags")
        .map(|value| {
            value
                .split([',', ';'])
                .map(|tag| tag.trim().to_owned())
                .filter(|tag| !tag.is_empty())
                .collect()
        })
        .unwrap_or_default();
    // A heading that is just the file name adds nothing over the stem title.
    if title.trim().is_empty() {
        title = file_stem_title(path);
    }
    (title, summary, tags)
}

fn parse_frontmatter(content: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return fields;
    }
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if !key.is_empty() && !value.is_empty() {
                fields.insert(key, value.to_owned());
            }
        }
    }
    fields
}

fn markdown_heading(line: &str) -> Option<(usize, String)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    if line.as_bytes().get(hashes) != Some(&b' ') {
        return None;
    }
    let rest = line[hashes..].trim_start();
    if rest.trim().is_empty() {
        return None;
    }
    Some((hashes, rest.trim().to_owned()))
}

fn first_heading(content: &str) -> Option<String> {
    for line in content.lines() {
        if let Some((_, heading)) = markdown_heading(line.trim_start()) {
            return Some(heading);
        }
    }
    None
}

/// Pick the first line that reads as prose. Metadata, labels, and code lines
/// dominate the head of these exports, so a shape test beats position alone.
fn outline_summary(title: &str, sections: &[StructuralSection]) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for section in sections {
        let heading = section.heading.as_str();
        if heading.is_empty() || heading == "开篇" || heading == title || seen.contains(&heading)
        {
            continue;
        }
        seen.push(heading);
        if seen.len() == 4 {
            break;
        }
    }
    let headings = seen;
    if headings.is_empty() {
        return String::new();
    }
    format!("共 {} 节，包含：{}", sections.len(), headings.join("、"))
}

/// Legacy chunks often begin with a flattened breadcrumb such as
/// `[Go Mastery > 1. 惯用法 > 1.2 接口设计惯用法]`. That prefix is the only
/// surviving document structure for a large part of the corpus.
fn parse_breadcrumb(content: &str) -> Option<(Vec<String>, String)> {
    let trimmed = content.trim_start();
    let rest = trimmed.strip_prefix('[')?;
    let end = rest.find(']')?;
    let path = &rest[..end];
    if path.is_empty() || path.chars().count() > 300 || !path.contains('>') {
        return None;
    }
    if path.split_whitespace().count() > 40 {
        return None;
    }
    let segments: Vec<String> = path
        .split('>')
        .map(|segment| segment.trim().to_owned())
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.is_empty() {
        return None;
    }
    Some((
        segments,
        rest[end + 1..].trim_start_matches('\n').to_owned(),
    ))
}

fn breadcrumb_headings(chunks: &[(usize, String, Option<String>)]) -> Vec<String> {
    let mut titles = Vec::new();
    for (_, content, _) in chunks {
        if let Some((segments, _)) = parse_breadcrumb(content) {
            if let Some(title) = segments.first() {
                if !titles.contains(title) {
                    titles.push(title.clone());
                }
            }
        }
    }
    titles
}

/// Build sections from chunks, combining the flattened breadcrumb prefix with
/// any markdown headings inside the body.
struct StructuralSection {
    heading: String,
    level: i64,
    body: String,
    knowledge_id: Option<String>,
}

fn sections_from_breadcrumbs(chunks: &[(usize, String, Option<String>)]) -> Vec<StructuralSection> {
    let mut sections: Vec<StructuralSection> = Vec::new();
    let push = |heading: String,
                level: i64,
                body: String,
                knowledge_id: Option<String>,
                sections: &mut Vec<StructuralSection>| {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return;
        }
        match sections.last_mut() {
            Some(last) if last.heading == heading => {
                if !last.body.is_empty() {
                    last.body.push_str("\n\n");
                }
                last.body.push_str(trimmed);
            }
            _ => sections.push(StructuralSection {
                heading,
                level,
                body: trimmed.to_owned(),
                knowledge_id,
            }),
        }
    };

    let mut carry_heading: Option<String> = None;
    let mut carry_level = 2_i64;
    for (_, content, knowledge_id) in chunks {
        let (base_heading, base_level, body) = match parse_breadcrumb(content) {
            Some((segments, body)) => {
                let heading = segments
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "开篇".to_owned());
                carry_heading = Some(clip(&heading, 120));
                let level = segments.len().clamp(1, 6) as i64;
                carry_level = level;
                (heading, level, body)
            }
            None => {
                let heading = carry_heading.clone().unwrap_or_else(|| "开篇".to_owned());
                // A chunk without its own breadcrumb continues the previous
                // section, so it inherits that section's depth.
                (heading, carry_level, content.clone())
            }
        };
        let base_heading = clip(&base_heading, 120);

        let mut current_heading = base_heading;
        let mut current_level = base_level;
        let mut current_body = String::new();
        for line in body.lines() {
            if let Some((level, heading)) = markdown_heading(line.trim_start()) {
                push(
                    current_heading.clone(),
                    current_level,
                    std::mem::take(&mut current_body),
                    knowledge_id.clone(),
                    &mut sections,
                );
                current_heading = clip(&heading, 120);
                current_level = level as i64;
            } else {
                current_body.push_str(line);
                current_body.push('\n');
            }
        }
        push(
            current_heading,
            current_level,
            current_body,
            knowledge_id.clone(),
            &mut sections,
        );
    }
    sections.retain(|section| !section.body.trim().is_empty());
    sections
}

/// Split reconstructed markdown on headings for documents without breadcrumbs.
fn split_sections(
    full_text: &str,
    chunk_offsets: &[(usize, Option<String>)],
) -> Vec<StructuralSection> {
    let body_start = frontmatter_end(full_text);
    let text = &full_text[body_start..];
    let mut sections: Vec<StructuralSection> = Vec::new();
    let mut current_heading: Option<String> = None;
    let mut current_level = 1_i64;
    let mut current_body = String::new();
    let mut current_offset = body_start;
    let mut consumed = 0usize;

    for line in text.lines() {
        let line_start = body_start + consumed;
        consumed += line.len() + 1;
        if let Some((level, heading)) = markdown_heading(line.trim_start()) {
            let content = current_body.trim();
            if !content.is_empty() || current_heading.is_some() {
                sections.push(StructuralSection {
                    heading: clip(current_heading.as_deref().unwrap_or("开篇"), 120),
                    level: current_level,
                    body: content.to_owned(),
                    knowledge_id: chunk_at(current_offset, chunk_offsets),
                });
            }
            current_heading = Some(heading);
            current_level = level as i64;
            current_body.clear();
            current_offset = line_start;
        } else {
            current_body.push_str(line);
            current_body.push('\n');
        }
    }
    let content = current_body.trim();
    if !content.is_empty() || current_heading.is_some() {
        sections.push(StructuralSection {
            heading: clip(current_heading.as_deref().unwrap_or("开篇"), 120),
            level: current_level,
            body: content.to_owned(),
            knowledge_id: chunk_at(current_offset, chunk_offsets),
        });
    }
    sections.retain(|section| !section.body.trim().is_empty());
    sections
}

fn chunk_at(offset: usize, chunk_offsets: &[(usize, Option<String>)]) -> Option<String> {
    let mut found = None;
    for (start, knowledge_id) in chunk_offsets {
        if *start <= offset {
            found = knowledge_id.clone();
        } else {
            break;
        }
    }
    found
}

fn frontmatter_end(content: &str) -> usize {
    if !content.starts_with("---") {
        return 0;
    }
    let mut offset = 0usize;
    let mut seen_open = false;
    for line in content.split_inclusive('\n') {
        offset += line.len();
        let trimmed = line.trim();
        if trimmed == "---" {
            if seen_open {
                return offset;
            }
            seen_open = true;
        }
    }
    0
}

/// Replace absolute local paths with just their final component.
fn sanitize_local_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for token in text.split_inclusive(char::is_whitespace) {
        let trimmed = token.trim_end();
        let suffix = &token[trimmed.len()..];
        if trimmed.starts_with('/') && trimmed.matches('/').count() >= 2 {
            let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
            out.push_str(name);
            out.push_str(suffix);
        } else {
            out.push_str(token);
        }
    }
    out
}

fn file_stem_title(path: &str) -> String {
    let stem = path
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(path);
    let spaced = stem.replace(['_', '-'], " ");
    let trimmed = spaced.trim();
    if trimmed.is_empty() {
        "未命名文档".to_owned()
    } else {
        let mut chars = trimmed.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => "未命名文档".to_owned(),
        }
    }
}

fn classify_quality(title: &str, summary: &str, char_count: i64) -> String {
    let weak_title = title.trim().is_empty()
        || title.chars().count() < 2
        || title
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_whitespace());
    if weak_title || char_count < 80 {
        "weak".to_owned()
    } else if summary.trim().is_empty() {
        "thin".to_owned()
    } else {
        "ok".to_owned()
    }
}

fn dedupe_display(text: &str) -> String {
    clip(text.trim(), 160)
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    text.chars().take(max_chars).collect::<String>() + "…"
}

/// Stable, collision-resistant document id derived from the source path.
fn stable_document_id(path: &str) -> String {
    let digest = md5_hex(path.as_bytes());
    format!("doc_{}", &digest[..24])
}

fn md5_hex(bytes: &[u8]) -> String {
    // Minimal MD5 kept local so the projection has no extra dependency.
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut message = bytes.to_vec();
    let bit_len = (bytes.len() as u64) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;
    for chunk in message.chunks(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = String::with_capacity(32);
    for word in [a0, b0, c0, d0] {
        for byte in word.to_le_bytes() {
            out.push_str(&format!("{byte:02x}"));
        }
    }
    out
}

/// List documents, newest-updated first.
pub fn list_documents(store: &Store, limit: u32) -> Result<Vec<DocumentSummary>> {
    let limit = i64::from(limit.clamp(1, 500));
    let mut statement = store.connection().prepare(
        "SELECT document_id, source_path, title, summary, tags,
                section_count, char_count, quality, updated_at
         FROM canonical_document
         ORDER BY title LIMIT ?1",
    )?;
    let rows = statement.query_map([limit], |row| {
        Ok(DocumentSummary {
            document_id: row.get(0)?,
            source_path: row.get(1)?,
            title: row.get(2)?,
            summary: row.get(3)?,
            tags: row
                .get::<_, String>(4)?
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            section_count: row.get(5)?,
            char_count: row.get(6)?,
            quality: row.get(7)?,
            updated_at: row.get(8)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Search documents by title over the trigram index, falling back to LIKE.
pub fn search_documents(store: &Store, query: &str, limit: u32) -> Result<Vec<DocumentSummary>> {
    let limit = i64::from(limit.clamp(1, 200));
    let pattern = format!("%{}%", query.trim().replace('%', "\\%").replace('_', "\\_"));
    let mut statement = store.connection().prepare(
        "SELECT document_id, source_path, title, summary, tags,
                section_count, char_count, quality, updated_at
         FROM canonical_document
         WHERE title LIKE ?1 ESCAPE '\\' OR summary LIKE ?1 ESCAPE '\\' OR tags LIKE ?1 ESCAPE '\\'
         ORDER BY LENGTH(title), title LIMIT ?2",
    )?;
    let rows = statement.query_map(params![pattern, limit], |row| {
        Ok(DocumentSummary {
            document_id: row.get(0)?,
            source_path: row.get(1)?,
            title: row.get(2)?,
            summary: row.get(3)?,
            tags: row
                .get::<_, String>(4)?
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            section_count: row.get(5)?,
            char_count: row.get(6)?,
            quality: row.get(7)?,
            updated_at: row.get(8)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Load one document with its ordered sections.
pub fn load_document(store: &Store, document_id: &str) -> Result<DocumentDetail> {
    let document = store
        .connection()
        .query_row(
            "SELECT document_id, source_path, title, summary, tags,
                    section_count, char_count, quality, updated_at
             FROM canonical_document WHERE document_id = ?1",
            [document_id],
            |row| {
                Ok(DocumentSummary {
                    document_id: row.get(0)?,
                    source_path: row.get(1)?,
                    title: row.get(2)?,
                    summary: row.get(3)?,
                    tags: row
                        .get::<_, String>(4)?
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect(),
                    section_count: row.get(5)?,
                    char_count: row.get(6)?,
                    quality: row.get(7)?,
                    updated_at: row.get(8)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| EngineError::NotFound(format!("document {document_id}")))?;

    let mut statement = store.connection().prepare(
        "SELECT section_index, heading, heading_level, content, knowledge_id
         FROM canonical_document_section
         WHERE document_id = ?1 ORDER BY section_index",
    )?;
    let rows = statement.query_map([document_id], |row| {
        Ok(DocumentSection {
            section_index: row.get(0)?,
            heading: row.get(1)?,
            level: row.get(2)?,
            content: row.get(3)?,
            knowledge_id: row.get(4)?,
        })
    })?;
    Ok(DocumentDetail {
        document,
        sections: rows.collect::<std::result::Result<Vec<_>, _>>()?,
    })
}

/// Reverse lookup: which document section carries this knowledge object.
pub fn locate_knowledge(store: &Store, knowledge_id: &str) -> Result<Option<(String, i64)>> {
    Ok(store
        .connection()
        .query_row(
            "SELECT document_id, section_index FROM canonical_document_section
             WHERE knowledge_id = ?1 LIMIT 1",
            [knowledge_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?)
}

/// Aggregate quality counts for the self-management panel.
pub fn quality_report(store: &Store) -> Result<serde_json::Value> {
    let mut statement = store
        .connection()
        .prepare("SELECT quality, COUNT(*) FROM canonical_document GROUP BY quality")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut by_quality = serde_json::Map::new();
    let mut total = 0_i64;
    for row in rows {
        let (quality, count) = row?;
        total += count;
        by_quality.insert(quality, serde_json::json!(count));
    }
    Ok(serde_json::json!({
        "documents": total,
        "by_quality": by_quality,
    }))
}
