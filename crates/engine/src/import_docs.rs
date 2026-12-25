//! Import markdown source documents as searchable sections.
//!
//! The corpus had 18,576 concepts and only 9,576 claims: the concepts were minted from
//! headings but the text under those headings never entered the store, so 89.5% of
//! concepts rendered with no body. The stored text came from one legacy database
//! import path; the source files were still on disk.
//!
//! This importer reads a directory of markdown files, splits each on its heading
//! structure, and publishes one claim per section. The section body is recorded in
//! `canonical_imported_section` so the search projection can give both the claim and
//! the concept minted from the same heading a readable summary.
//!
//! Two boundaries:
//!
//! 1. **Restricted paths are never read.** `~/.trae-cn/` is Tier-2 and excluded here
//!    by name, not by accident.
//! 2. **Re-import is idempotent.** Identity is (source path, heading, content hash), so
//!    re-running after an edit updates the section instead of duplicating it.

use crate::{CanonicalEngine, CommandControl, EngineError, Result, Store};
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ValidInterval,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Directories never read by the importer.
///
/// The first entry is a security boundary (`~/.trae-cn/` is Tier-2 restricted), not a
/// performance choice; anything added here is a promise that its content is not
/// knowledge the wiki may serve.
const DENIED_PREFIXES: &[&str] = &[
    ".trae-cn",
    ".ssh",
    ".gnupg",
    "Library/Keychains",
    ".dsh/.credentials.yaml",
];

const MAX_FILES: usize = 5_000;
const MAX_SECTION_CHARS: usize = 20_000;
const MIN_SECTION_CHARS: usize = 40;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportDocsReport {
    pub files_seen: u64,
    pub files_imported: u64,
    pub sections_inserted: u64,
    /// Sections whose body changed and whose existing object was updated in place.
    pub sections_updated: u64,
    pub sections_skipped: u64,
    pub claims_published: u64,
    pub failed: Vec<String>,
}

/// One heading-delimited section of a markdown file.
#[derive(Debug, Clone, PartialEq)]
pub struct MarkdownSection {
    pub heading: String,
    pub level: u32,
    pub body: String,
}

/// Split markdown into sections at heading lines, ignoring fenced code blocks.
///
/// Headings inside fences are code, not structure; treating them as sections produced
/// empty or nonsensical sections in the legacy projection.
pub fn split_sections(text: &str) -> Vec<MarkdownSection> {
    let mut sections: Vec<MarkdownSection> = Vec::new();
    let mut heading = String::new();
    let mut level = 0_u32;
    let mut body = String::new();
    let mut in_fence = false;

    let flush = |heading: &mut String,
                 level: &mut u32,
                 body: &mut String,
                 sections: &mut Vec<MarkdownSection>| {
        let trimmed = body.trim();
        // Text before the first heading is the document's preamble; it belongs to
        // the file, so it is kept under an empty heading rather than discarded.
        if !trimmed.is_empty() && trimmed.chars().count() >= MIN_SECTION_CHARS {
            let content: String = trimmed.chars().take(MAX_SECTION_CHARS).collect();
            sections.push(MarkdownSection {
                heading: heading.clone(),
                level: *level,
                body: content,
            });
        }
        body.clear();
    };

    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            body.push_str(line);
            body.push('\n');
            continue;
        }
        if !in_fence {
            if let Some((hashes, rest)) = split_heading(trimmed) {
                flush(&mut heading, &mut level, &mut body, &mut sections);
                heading = rest.to_owned();
                level = hashes;
                continue;
            }
        }
        body.push_str(line);
        body.push('\n');
    }
    flush(&mut heading, &mut level, &mut body, &mut sections);
    sections
}

fn split_heading(line: &str) -> Option<(u32, &str)> {
    if !line.starts_with('#') {
        return None;
    }
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = line[hashes..].trim();
    if rest.is_empty() {
        return None;
    }
    Some((hashes as u32, rest))
}

fn content_hash(value: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(value.as_bytes())))
}

fn denied(path: &Path) -> bool {
    let text = path.to_string_lossy();
    DENIED_PREFIXES.iter().any(|prefix| text.contains(prefix))
}

/// Collect markdown files under a root, skipping denied paths and build output.
fn collect_markdown(root: &Path) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if denied(&path) {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') && name != ".dsh" {
                continue;
            }
            if path.is_dir() {
                if matches!(name.as_ref(), "node_modules" | "target" | "dist" | ".git") {
                    continue;
                }
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "md") {
                files.push(path);
                if files.len() >= MAX_FILES {
                    return (files, true);
                }
            }
        }
    }
    files.sort();
    (files, false)
}

/// Import every markdown file under `root`.
pub fn import_docs(store: &mut Store, root: &Path, dry_run: bool) -> Result<ImportDocsReport> {
    if !root.is_dir() {
        return Err(EngineError::InvalidData(format!(
            "{} is not a directory",
            root.display()
        )));
    }
    let (files, truncated) = collect_markdown(root);
    let mut report = ImportDocsReport {
        files_seen: files.len() as u64,
        ..Default::default()
    };
    if truncated {
        report.failed.push(format!(
            "file limit {MAX_FILES} reached; remaining files were not scanned"
        ));
    }
    let now = chrono::Utc::now().to_rfc3339();

    for path in files {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                report.failed.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let relative = path
            .strip_prefix(root)
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|_| path.to_string_lossy().to_string());
        let sections = split_sections(&text);
        if sections.is_empty() {
            report.files_imported += 1;
            continue;
        }
        if dry_run {
            report.files_imported += 1;
            report.sections_inserted += sections.len() as u64;
            continue;
        }
        for section in &sections {
            let hash = content_hash(&section.body);
            // The claim text carries the same breadcrumb shape the projection already
            // understands, so the section title and body land where they belong.
            let label = if section.heading.is_empty() {
                // A preamble has no heading; the file itself is its title.
                relative
                    .rsplit('/')
                    .next()
                    .unwrap_or(&relative)
                    .trim_end_matches(".md")
                    .to_owned()
            } else {
                section.heading.clone()
            };
            let claim_text = format!("[{relative} > {label}]\n{}", section.body);
            let payload = CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some(claim_text.clone()),
                relation: None,
                valid: ValidInterval::unknown(),
            });

            // A section is identified by (source path, heading). An edit must update the
            // object that section already owns, not mint a second claim: the old content
            // hash used to be part of the identity, so every edit left the previous object
            // active forever (audit M2).
            let current: Option<(String, String)> = store
                .connection()
                .query_row(
                    "SELECT knowledge_id, content_hash FROM canonical_imported_section
                     WHERE source_path = ?1 AND heading = ?2
                     ORDER BY imported_at DESC LIMIT 1",
                    params![relative, section.heading],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .ok();

            if let Some((existing_id, existing_hash)) = current {
                if existing_hash == hash {
                    report.sections_skipped += 1;
                    continue;
                }
                let knowledge_id = KnowledgeId::from_value(existing_id.clone())
                    .map_err(EngineError::InvalidData)?;
                // Crash recovery: if the publish committed but the section row was not
                // updated, the object already carries the new text. Only update the row.
                let head = CanonicalEngine::new(store).load(&knowledge_id).ok();
                let already_current = head.as_ref().map(|object| {
                    matches!(
                        &object.payload,
                        CanonicalPayload::Assertion(assertion)
                            if assertion.claim_text.as_deref() == Some(claim_text.as_str())
                    )
                });
                if already_current != Some(true) {
                    let expected = head
                        .as_ref()
                        .and_then(|object| object.head_revision.clone());
                    let update_key = content_hash(&format!(
                        "{relative}|{}|{existing_hash}->{hash}",
                        section.heading
                    ));
                    let control = CommandControl::new("import-docs", "update", &update_key);
                    match CanonicalEngine::new(store).publish(
                        knowledge_id.clone(),
                        payload,
                        expected,
                        control,
                    ) {
                        Ok(_) => report.claims_published += 1,
                        Err(error) => {
                            report.failed.push(format!("{}: {error}", relative));
                            continue;
                        }
                    }
                }
                store.connection().execute(
                    "UPDATE canonical_imported_section
                     SET content=?2, content_hash=?3, imported_at=?4
                     WHERE knowledge_id=?1",
                    params![knowledge_id.as_str(), section.body, hash, now],
                )?;
                report.sections_updated += 1;
                continue;
            }

            // New section: the id is derived from the section identity, not random, so a
            // retry after a partial failure reproduces the same request hash and is
            // absorbed by the Canonical idempotency receipt.
            let section_key = content_hash(&format!("{relative}|{}|{hash}", section.heading));
            let derived = hex::encode(sha2::Sha256::digest(section_key.as_bytes()));
            let knowledge_id = KnowledgeId::from_value(format!("kno_{}", &derived[..24]))
                .map_err(EngineError::InvalidData)?;
            let control = CommandControl::new("import-docs", "publish", &section_key);
            match CanonicalEngine::new(store).publish(knowledge_id.clone(), payload, None, control)
            {
                Ok(_) => report.claims_published += 1,
                Err(error) => {
                    report.failed.push(format!("{}: {error}", relative));
                    continue;
                }
            }
            store.connection().execute(
                "INSERT OR REPLACE INTO canonical_imported_section(
                    knowledge_id, source_path, heading, content, content_hash, imported_at
                 ) VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    knowledge_id.as_str(),
                    relative,
                    section.heading,
                    section.body,
                    hash,
                    now
                ],
            )?;
            report.sections_inserted += 1;
        }
        report.files_imported += 1;
    }
    Ok(report)
}

/// One (source path, heading) that currently has more than one imported-section row.
///
/// This is a read-only report: the new import path updates a section in place, but
/// historical imports (before that fix) can still leave several rows/objects for the
/// same section. Cleaning them up is a data decision, so the command only counts and
/// lists; it never mutates.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DuplicateSectionGroup {
    pub source_path: String,
    pub heading: String,
    pub rows: u64,
    pub active_objects: u64,
    pub knowledge_ids: Vec<String>,
    pub content_hashes: Vec<String>,
    pub imported_at: Vec<String>,
}

pub fn duplicate_sections(store: &Store) -> Result<Vec<DuplicateSectionGroup>> {
    let groups: Vec<(String, String)> = {
        let mut statement = store.connection().prepare(
            "SELECT source_path, heading
             FROM canonical_imported_section
             GROUP BY source_path, heading
             HAVING COUNT(*) > 1
             ORDER BY COUNT(*) DESC, source_path, heading",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut report = Vec::with_capacity(groups.len());
    for (source_path, heading) in groups {
        let mut statement = store.connection().prepare(
            "SELECT s.knowledge_id, s.content_hash, s.imported_at,
                    EXISTS(SELECT 1 FROM knowledge_object ko
                           WHERE ko.knowledge_id = s.knowledge_id AND ko.state='active')
             FROM canonical_imported_section s
             WHERE s.source_path = ?1 AND s.heading = ?2
             ORDER BY s.imported_at DESC",
        )?;
        let rows = statement.query_map(rusqlite::params![&source_path, &heading], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut ids = Vec::new();
        let mut hashes = Vec::new();
        let mut times = Vec::new();
        let mut active = 0_u64;
        for row in rows {
            let (id, hash, imported_at, is_active) = row?;
            ids.push(id);
            hashes.push(hash);
            times.push(imported_at);
            if is_active != 0 {
                active += 1;
            }
        }
        report.push(DuplicateSectionGroup {
            source_path,
            heading,
            rows: ids.len() as u64,
            active_objects: active,
            knowledge_ids: ids,
            content_hashes: hashes,
            imported_at: times,
        });
    }
    Ok(report)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DedupeRetire {
    pub knowledge_id: String,
    pub imported_at: String,
    pub content_hash: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DedupeGroup {
    pub source_path: String,
    pub heading: String,
    pub keep: String,
    pub retire: Vec<DedupeRetire>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DedupeReport {
    pub dry_run: bool,
    pub groups: Vec<DedupeGroup>,
    pub retired_objects: u64,
    pub removed_rows: u64,
    pub failed: Vec<String>,
}

/// Collapse historical duplicate imported sections onto the newest object.
///
/// The import path now updates a section in place, but imports written before that fix
/// can leave several active objects for one `(source path, heading)`. The cleanup keeps
/// the most recently imported *active* object and retires the others through the audited
/// Canonical prune path (state becomes `retracted`, revisions are preserved); their
/// `canonical_imported_section` rows are then removed so the section has one owner.
///
/// Retiring is reversible in the only sense that matters here: nothing is deleted from
/// Canonical history, and a future import can publish a new revision on the survivor.
pub fn dedupe_sections(store: &mut Store, dry_run: bool) -> Result<DedupeReport> {
    let duplicates = duplicate_sections(store)?;
    let mut report = DedupeReport {
        dry_run,
        groups: Vec::new(),
        retired_objects: 0,
        removed_rows: 0,
        failed: Vec::new(),
    };
    for group in duplicates {
        let mut rows: Vec<(String, String, String, bool)> = {
            let mut statement = store.connection().prepare(
                "SELECT s.knowledge_id, s.content_hash, s.imported_at,
                        EXISTS(SELECT 1 FROM knowledge_object ko
                               WHERE ko.knowledge_id = s.knowledge_id AND ko.state='active')
                 FROM canonical_imported_section s
                 WHERE s.source_path = ?1 AND s.heading = ?2
                 ORDER BY s.imported_at DESC, s.knowledge_id DESC",
            )?;
            let rows = statement.query_map(
                rusqlite::params![&group.source_path, &group.heading],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)? != 0,
                    ))
                },
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        if rows.len() < 2 {
            continue;
        }
        // Keeper: newest active object; if none is active, keep the newest row and only
        // clean up the stale bookkeeping below it.
        let keep_index = rows.iter().position(|row| row.3).unwrap_or(0);
        let keep = rows[keep_index].0.clone();
        let mut dedupe_group = DedupeGroup {
            source_path: group.source_path.clone(),
            heading: group.heading.clone(),
            keep: keep.clone(),
            retire: Vec::new(),
        };
        rows.remove(keep_index);
        for (knowledge_id, content_hash, imported_at, is_active) in rows {
            dedupe_group.retire.push(DedupeRetire {
                knowledge_id: knowledge_id.clone(),
                imported_at,
                content_hash: content_hash.clone(),
            });
            if dry_run {
                if is_active {
                    report.retired_objects += 1;
                }
                report.removed_rows += 1;
                continue;
            }
            if is_active {
                let id = match KnowledgeId::from_value(knowledge_id.clone()) {
                    Ok(id) => id,
                    Err(error) => {
                        report
                            .failed
                            .push(format!("{knowledge_id}: invalid id: {error}"));
                        continue;
                    }
                };
                let object = match CanonicalEngine::new(store).load(&id) {
                    Ok(object) => object,
                    Err(error) => {
                        report.failed.push(format!("{knowledge_id}: {error}"));
                        continue;
                    }
                };
                let Some(head) = object.head_revision.clone() else {
                    report
                        .failed
                        .push(format!("{knowledge_id}: no head revision"));
                    continue;
                };
                let control = CommandControl::new(
                    "import-dedupe",
                    "retire superseded imported section",
                    &format!("import-dedupe:{knowledge_id}:{content_hash}"),
                );
                if let Err(error) = CanonicalEngine::new(store).prune(
                    id,
                    head,
                    crate::PruneMode::Retracted,
                    control,
                ) {
                    report.failed.push(format!("{knowledge_id}: {error}"));
                    continue;
                }
                report.retired_objects += 1;
            }
            if let Err(error) = store.connection().execute(
                "DELETE FROM canonical_imported_section WHERE knowledge_id = ?1",
                [&knowledge_id],
            ) {
                report
                    .failed
                    .push(format!("{knowledge_id}: row delete: {error}"));
                continue;
            }
            report.removed_rows += 1;
        }
        report.groups.push(dedupe_group);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_after_a_partial_import_recovers_instead_of_failing() {
        let directory = tempfile::tempdir().unwrap();
        let docs = tempfile::tempdir().unwrap();
        std::fs::write(
            docs.path().join("note.md"),
            "# Note\n\nThis section body is deliberately long enough to survive the importer's minimum-length filter.\n\n## Detail\n\nAnother body that is also long enough for the importer to keep it.\n",
        )
        .unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let first = import_docs(&mut store, docs.path(), false).unwrap();
        assert!(
            first.claims_published > 0,
            "fixture must publish at least one claim"
        );
        let published: Vec<String> = {
            let mut statement = store
                .connection()
                .prepare("SELECT knowledge_id FROM canonical_imported_section")
                .unwrap();
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap();
            rows.collect::<std::result::Result<Vec<_>, _>>().unwrap()
        };
        assert!(!published.is_empty());
        // Simulate the crash window: Canonical publish committed, section row did not.
        store
            .connection()
            .execute("DELETE FROM canonical_imported_section", [])
            .unwrap();
        let retried = import_docs(&mut store, docs.path(), false).unwrap();
        assert!(
            retried.failed.is_empty(),
            "retry must not fail: {:?}",
            retried.failed
        );
        let restored: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_imported_section",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(restored as usize, published.len());
        // No duplicate objects were minted by the retry.
        let objects: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id LIKE 'kno_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(objects as usize, published.len());
    }

    #[test]
    fn editing_a_section_updates_its_object_instead_of_duplicating_it() {
        let directory = tempfile::tempdir().unwrap();
        let docs = tempfile::tempdir().unwrap();
        let path = docs.path().join("note.md");
        let first_body = "This first body is long enough to survive the importer and to be the claim text for the section. It describes the original state of the corpus.";
        let second_body = "This edited body replaces the original and must update the same object, preserving revision history instead of creating a second active claim.";
        std::fs::write(&path, format!("# Note\n\n## Detail\n\n{first_body}\n")).unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let first = import_docs(&mut store, docs.path(), false).unwrap();
        assert_eq!(first.sections_inserted, 1, "{first:?}");
        let (knowledge_id, first_hash): (String, String) = store
            .connection()
            .query_row(
                "SELECT knowledge_id, content_hash FROM canonical_imported_section",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let objects_before: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM knowledge_object", [], |row| {
                row.get(0)
            })
            .unwrap();

        std::fs::write(&path, format!("# Note\n\n## Detail\n\n{second_body}\n")).unwrap();
        let second = import_docs(&mut store, docs.path(), false).unwrap();
        assert!(second.failed.is_empty(), "{second:?}");
        assert_eq!(second.sections_updated, 1, "{second:?}");
        assert_eq!(second.sections_inserted, 0, "{second:?}");
        // No second object, no second imported-section row: the edit updated in place.
        let objects_after: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM knowledge_object", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(objects_before, objects_after);
        let sections: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_imported_section",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sections, 1);
        let (row_id, new_hash): (String, String) = store
            .connection()
            .query_row(
                "SELECT knowledge_id, content_hash FROM canonical_imported_section",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(row_id, knowledge_id, "the section keeps its object id");
        assert_ne!(new_hash, first_hash);
        // Revision history is preserved on the same object.
        let revisions: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_revision WHERE knowledge_id=?1",
                [&knowledge_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revisions, 2);
    }

    #[test]
    fn splits_on_headings_and_keeps_bodies() {
        let text = "# Top\ntitle body that is long enough to keep here and then some\n## Sub\nanother body long enough to be kept in the output as well\n";
        let sections = split_sections(text);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].heading, "Top");
        assert_eq!(sections[1].heading, "Sub");
        assert_eq!(sections[1].level, 2);
    }

    #[test]
    fn ignores_headings_inside_code_fences() {
        let text =
            "## Real\nbody long enough to be kept in the output\n```\n# not a heading\n```\n";
        let sections = split_sections(text);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].heading, "Real");
    }

    #[test]
    fn keeps_the_preamble_before_the_first_heading() {
        let text = "intro paragraph long enough to be worth keeping as its own section\n# Top\nbody long enough to be kept in the output\n";
        let sections = split_sections(text);
        assert_eq!(sections.len(), 2);
        assert!(sections[0].heading.is_empty());
        assert!(sections[0].body.starts_with("intro paragraph"));
    }

    #[test]
    fn drops_sections_below_the_minimum_size() {
        let text = "## Tiny\nx\n";
        assert!(split_sections(text).is_empty());
    }

    #[test]
    fn denied_paths_are_excluded() {
        assert!(denied(Path::new(
            "/home/example-user/.trae-cn/hooks.json.md"
        )));
        assert!(!denied(Path::new("/home/example-user/knowledge/a.md")));
    }

    #[test]
    fn duplicate_report_lists_historical_duplicate_sections_read_only() {
        let directory = tempfile::tempdir().unwrap();
        let docs = tempfile::tempdir().unwrap();
        std::fs::write(
            docs.path().join("note.md"),
            "# Note\n\n## Detail\n\nA long enough body for the importer to keep this section in the corpus.\n",
        )
        .unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        import_docs(&mut store, docs.path(), false).unwrap();
        let first_id: String = store
            .connection()
            .query_row(
                "SELECT knowledge_id FROM canonical_imported_section",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // Simulate a pre-fix historical row for the same section.
        store
            .connection()
            .execute(
                "INSERT INTO canonical_imported_section(
                    knowledge_id, source_path, heading, content, content_hash, imported_at
                 ) VALUES ('kno_historical_duplicate', 'note.md', 'Detail', 'old body', 'oldhash', '2020-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        let groups = duplicate_sections(&store).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].source_path, "note.md");
        assert_eq!(groups[0].rows, 2);
        assert_eq!(
            groups[0].active_objects, 1,
            "only the imported object is active"
        );
        assert!(groups[0].knowledge_ids.contains(&first_id));
        // The report is read-only.
        let count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_imported_section",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn dedupe_retires_older_duplicates_and_keeps_the_newest_active_object() {
        let directory = tempfile::tempdir().unwrap();
        let docs = tempfile::tempdir().unwrap();
        std::fs::write(
            docs.path().join("note.md"),
            "# Note\n\n## Detail\n\nA long enough body for the importer to keep this section in the corpus.\n",
        )
        .unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        import_docs(&mut store, docs.path(), false).unwrap();
        let keep_id: String = store
            .connection()
            .query_row(
                "SELECT knowledge_id FROM canonical_imported_section",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // Fabricate a pre-fix historical duplicate: an older imported_section row that
        // points at a second active claim object.
        let stale = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                stale.clone(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some("[note.md > Detail]\nold body text".into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish stale", "dedupe-stale"),
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_imported_section(
                    knowledge_id, source_path, heading, content, content_hash, imported_at
                 ) VALUES (?1, 'note.md', 'Detail', 'old body text', 'oldhash', '2020-01-01T00:00:00Z')",
                [stale.as_str()],
            )
            .unwrap();
        assert_eq!(duplicate_sections(&store).unwrap().len(), 1);

        let dry = dedupe_sections(&mut store, true).unwrap();
        assert_eq!(dry.groups.len(), 1);
        assert_eq!(dry.retired_objects, 1);
        assert_eq!(dry.removed_rows, 1);
        // Dry run changed nothing.
        assert_eq!(duplicate_sections(&store).unwrap()[0].rows, 2);

        let report = dedupe_sections(&mut store, false).unwrap();
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(report.retired_objects, 1);
        assert_eq!(duplicate_sections(&store).unwrap().len(), 0);
        let survivors: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_imported_section",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(survivors, 1);
        let survivor: String = store
            .connection()
            .query_row(
                "SELECT knowledge_id FROM canonical_imported_section",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(survivor, keep_id);
        // The stale object is retracted, not deleted: its history remains.
        let view = crate::canonical::load_object_view(&store, &stale).unwrap();
        assert_eq!(view.state, gswiki_domain::ObjectLifecycle::Retracted);
    }
}
